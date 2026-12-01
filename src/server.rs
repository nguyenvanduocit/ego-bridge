//! `ego-bridge serve`: an MCP server over Streamable HTTP that runs the host's
//! ego-browser on behalf of authenticated clients.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::Json;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::tool::Extension;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig};
use rmcp::service::RequestContext;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{ErrorData, RoleServer, ServerHandler, tool, tool_handler, tool_router};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use crate::audit::{AuditLog, AuditRecord, now_rfc3339};
use crate::config;
use crate::mirror::{Mirror, MirrorError};
use crate::preamble;
use crate::protocol::{FilePayload, HelpArgs, NodejsArgs, RunResult, ServerArgs};
use crate::runner::{self, EgoBrowser, Invocation};
use crate::tokens::TokenStore;

const INSTRUCTIONS: &str = "\
This server drives the ego lite browser on a remote host, exactly like the local `ego-browser` command.
1. Call `skill` once and follow the guide it returns. Wherever the guide says to run
   `ego-browser nodejs`, call the `nodejs` tool with the same script instead.
2. Absolute file paths in a script refer to your own machine. Send files the script reads or
   uploads in `files` (base64), and list output directories in `dirs`. Files the script writes
   come back in the result; images are also returned as image content.
3. `help` and `version` mirror `ego-browser help [topic]` and `ego-browser --version`.";

/// Tunables for `ego-bridge serve`.
#[derive(Debug, Clone)]
pub struct ServeOptions {
    pub listen: SocketAddr,
    pub home: PathBuf,
    pub ego_browser: PathBuf,
    /// Extra `Host` header values to accept (for example the tailnet name).
    pub allowed_hosts: Vec<String>,
    /// Accept a query-string token when no Authorization header is present.
    /// Disabled by default because URLs leak into logs and history.
    pub allow_query_token: bool,
    pub max_concurrent_runs: usize,
    pub default_timeout: Duration,
    pub max_timeout: Duration,
    pub max_request_bytes: usize,
    pub max_output_file_bytes: u64,
    pub max_stream_bytes: usize,
}

/// The authenticated client, placed in request extensions by the auth layer.
#[derive(Debug, Clone)]
pub struct ClientIdentity(pub String);

#[derive(Debug, Clone)]
struct AuthState {
    tokens: TokenStore,
    allow_query_token: bool,
    home: PathBuf,
}

#[derive(Debug)]
struct Shared {
    ego: EgoBrowser,
    audit: AuditLog,
    runs_dir: PathBuf,
    runs: Semaphore,
    default_timeout: Duration,
    max_timeout: Duration,
    max_output_file_bytes: u64,
}

#[derive(Debug, Clone)]
pub struct Bridge {
    shared: Arc<Shared>,
    tool_router: ToolRouter<Self>,
}

fn client_name(parts: &http::request::Parts) -> String {
    parts
        .extensions
        .get::<ClientIdentity>()
        .map_or_else(|| "unknown".to_owned(), |identity| identity.0.clone())
}

fn invalid(err: impl std::fmt::Display) -> ErrorData {
    ErrorData::invalid_params(err.to_string(), None)
}

fn internal(err: impl std::fmt::Display) -> ErrorData {
    ErrorData::internal_error(err.to_string(), None)
}

fn image_mime(path: &str) -> Option<&'static str> {
    let lower = path.to_ascii_lowercase();
    let ext = lower.rsplit_once('.').map(|(_, ext)| ext)?;
    match ext {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "webp" => Some("image/webp"),
        "gif" => Some("image/gif"),
        _ => None,
    }
}

/// Text for MCP clients plus the full result as structured content, which
/// the `ego-browser` client reads.
fn to_tool_result(result: &RunResult) -> Result<CallToolResult, ErrorData> {
    let mut text = result.stdout.clone();
    if !result.stderr.is_empty() {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str("[stderr]\n");
        text.push_str(&result.stderr);
    }
    if result.exit_code != 0 {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&format!("[exit code {}]", result.exit_code));
    }
    let mut content = vec![ContentBlock::text(text)];
    for file in &result.files {
        let size = file.content_base64.len() / 4 * 3;
        content.push(ContentBlock::text(format!(
            "[file written] {} (~{size} bytes, see structuredContent.files)",
            file.path
        )));
        if let Some(mime) = image_mime(&file.path) {
            content.push(ContentBlock::image(file.content_base64.clone(), mime));
        }
    }
    let mut tool_result = if result.exit_code == 0 {
        CallToolResult::success(content)
    } else {
        CallToolResult::error(content)
    };
    tool_result.structured_content = Some(serde_json::to_value(result).map_err(internal)?);
    Ok(tool_result)
}

impl Bridge {
    fn new(shared: Arc<Shared>) -> Self {
        Self {
            shared,
            tool_router: Self::tool_router(),
        }
    }

    /// Run a command that needs no files, under the concurrency limit.
    async fn run_simple(
        &self,
        tool: &str,
        client: &str,
        server_name: Option<&str>,
        invocation: Result<Invocation, runner::RunError>,
        cancel: &CancellationToken,
    ) -> Result<CallToolResult, ErrorData> {
        let started = Instant::now();
        let outcome = async {
            let invocation = invocation.map_err(invalid)?;
            let _permit = self.shared.runs.acquire().await.map_err(internal)?;
            let output = self
                .shared
                .ego
                .run(&invocation, self.shared.default_timeout, cancel)
                .await
                .map_err(internal)?;
            Ok::<_, ErrorData>(RunResult {
                exit_code: output.exit_code,
                stdout: output.stdout,
                stderr: output.stderr,
                files: Vec::new(),
            })
        }
        .await;
        let error = outcome.as_ref().err().map(|err| err.message.to_string());
        self.audit(AuditRecord {
            time: now_rfc3339(),
            client,
            tool,
            server_name,
            script: None,
            files_in: Vec::new(),
            files_out: Vec::new(),
            exit_code: outcome.as_ref().ok().map(|result| result.exit_code),
            duration_ms: started.elapsed().as_millis(),
            error: error.as_deref(),
        })
        .await;
        to_tool_result(&outcome?)
    }

    async fn audit(&self, record: AuditRecord<'_>) {
        if let Err(err) = self.shared.audit.append(&record).await {
            tracing::error!(%err, "write audit log");
        }
    }

    async fn run_script(
        &self,
        args: &NodejsArgs,
        cancel: &CancellationToken,
    ) -> Result<RunResult, ErrorData> {
        if args.timeout_ms == Some(0) {
            return Err(invalid("timeout_ms must be at least 1"));
        }
        // Take a run slot before writing anything, so queued requests do not
        // fill the disk with mirrors.
        let _permit = self.shared.runs.acquire().await.map_err(internal)?;
        let run_dir = self.shared.runs_dir.join(run_id());
        let result = self.run_in(&run_dir, args, cancel).await;
        match tokio::fs::remove_dir_all(&run_dir).await {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => tracing::warn!(%err, run_dir = %run_dir.display(), "remove run folder"),
        }
        result
    }

    /// Build the mirror, run the script against it, and collect what the
    /// script wrote.
    async fn run_in(
        &self,
        run_dir: &Path,
        args: &NodejsArgs,
        cancel: &CancellationToken,
    ) -> Result<RunResult, ErrorData> {
        let mirror_root = run_dir.join("fs");
        let (files, dirs) = (args.files.clone(), args.dirs.clone());
        let mirror =
            tokio::task::spawn_blocking(move || Mirror::create(mirror_root, &files, &dirs))
                .await
                .map_err(internal)?
                .map_err(mirror_error)?;

        // Static imports are linked before any statement runs, so such a
        // script is written to a module file and imported after the preamble.
        let as_module = runner::has_static_imports(&args.script)
            && !args.print
            && args.input_type.as_deref() != Some("commonjs");
        let module_file = as_module.then(|| {
            run_dir.join(if args.strip_types {
                "script.mts"
            } else {
                "script.mjs"
            })
        });
        if let Some(file) = &module_file {
            tokio::fs::write(file, &args.script)
                .await
                .map_err(internal)?;
        }
        let module_url = module_file.as_deref().map(runner::file_url);
        let source = preamble::render(mirror.root(), module_url.as_deref()).map_err(internal)?;
        let preamble_path = run_dir.join("preamble.mjs");
        tokio::fs::write(&preamble_path, source)
            .await
            .map_err(internal)?;
        let invocation =
            runner::nodejs(args, &preamble_path, module_file.as_deref()).map_err(invalid)?;
        let timeout = args
            .timeout_ms
            .map(Duration::from_millis)
            .unwrap_or(self.shared.default_timeout)
            .min(self.shared.max_timeout);

        let output = self
            .shared
            .ego
            .run(&invocation, timeout, cancel)
            .await
            .map_err(internal)?;

        let cap = self.shared.max_output_file_bytes;
        let changes = tokio::task::spawn_blocking(move || mirror.changes(cap))
            .await
            .map_err(internal)?
            .map_err(mirror_error)?;
        let mut stderr = output.stderr;
        if !changes.skipped.is_empty() {
            stderr.push_str(&format!(
                "ego-bridge: files not returned, over the {cap}-byte output limit: {}\n",
                changes.skipped.join(", ")
            ));
        }
        Ok(RunResult {
            exit_code: output.exit_code,
            stdout: output.stdout,
            stderr,
            files: changes.files,
        })
    }
}

/// Bad caller input is the caller's error; disk trouble is ours.
fn mirror_error(err: MirrorError) -> ErrorData {
    match err {
        MirrorError::Io { .. } => internal(err),
        MirrorError::NotAbsolute(_)
        | MirrorError::NoFileName(_)
        | MirrorError::BadBase64 { .. } => invalid(err),
    }
}

fn run_id() -> String {
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis());
    let suffix: u32 = rand::random();
    format!("{millis}-{suffix:08x}")
}

#[tool_router]
impl Bridge {
    #[tool(
        description = "Same as `ego-browser skill`: print the ego-browser usage guide for the host's ego lite version. Read it before your first `nodejs` call."
    )]
    async fn skill(
        &self,
        Parameters(args): Parameters<ServerArgs>,
        Extension(parts): Extension<http::request::Parts>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let client = client_name(&parts);
        let server_name = args.server_name.as_deref();
        self.run_simple(
            "skill",
            &client,
            server_name,
            runner::skill(server_name),
            &context.ct,
        )
        .await
    }

    #[tool(description = "Same as `ego-browser help [topic]`.")]
    async fn help(
        &self,
        Parameters(args): Parameters<HelpArgs>,
        Extension(parts): Extension<http::request::Parts>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let client = client_name(&parts);
        self.run_simple(
            "help",
            &client,
            args.server_name.as_deref(),
            runner::help(&args),
            &context.ct,
        )
        .await
    }

    #[tool(
        description = "Same as `ego-browser --version`: ego lite, Chromium and Node versions on the host."
    )]
    async fn version(
        &self,
        Parameters(args): Parameters<ServerArgs>,
        Extension(parts): Extension<http::request::Parts>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let client = client_name(&parts);
        let server_name = args.server_name.as_deref();
        self.run_simple(
            "version",
            &client,
            server_name,
            runner::version(server_name),
            &context.ct,
        )
        .await
    }

    #[tool(
        description = "Same as `ego-browser nodejs`: run a browser script with the ego-browser API on the host. Absolute paths in the script mean paths on your machine: pass input files in `files`, output directories in `dirs`; written files come back in the result."
    )]
    async fn nodejs(
        &self,
        Parameters(args): Parameters<NodejsArgs>,
        Extension(parts): Extension<http::request::Parts>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let client = client_name(&parts);
        let started = Instant::now();
        let outcome = self.run_script(&args, &context.ct).await;
        let error = outcome.as_ref().err().map(|err| err.message.to_string());
        let files_out: Vec<&str> = outcome
            .as_ref()
            .map(|result| result.files.iter().map(|file| file.path.as_str()).collect())
            .unwrap_or_default();
        self.audit(AuditRecord {
            time: now_rfc3339(),
            client: &client,
            tool: "nodejs",
            server_name: args.server_name.as_deref(),
            script: Some(&args.script),
            files_in: args
                .files
                .iter()
                .map(|file: &FilePayload| file.path.as_str())
                .collect(),
            files_out,
            exit_code: outcome.as_ref().ok().map(|result| result.exit_code),
            duration_ms: started.elapsed().as_millis(),
            error: error.as_deref(),
        })
        .await;
        to_tool_result(&outcome?)
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for Bridge {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("ego-bridge", env!("CARGO_PKG_VERSION")))
            .with_instructions(INSTRUCTIONS)
    }
}

async fn require_token(
    State(auth): State<AuthState>,
    mut request: Request,
    next: Next,
) -> Response {
    let Some(token) = presented_token(request.headers(), request.uri(), auth.allow_query_token)
    else {
        return unauthorized();
    };
    let tokens = auth.tokens;
    let lookup = tokio::task::spawn_blocking(move || tokens.authenticate(&token)).await;
    match lookup {
        Ok(Ok(Some(name))) => {
            request.extensions_mut().insert(ClientIdentity(name));
            next.run(request).await
        }
        Ok(Ok(None)) => unauthorized(),
        Ok(Err(err)) => {
            tracing::error!(%err, "read token store");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
        Err(err) => {
            tracing::error!(%err, "token lookup task");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, "Bearer realm=\"ego-bridge\"")],
        "missing or invalid bearer token\n",
    )
        .into_response()
}

fn bearer_token(headers: &HeaderMap) -> Option<String> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .map(str::to_owned)
}

/// One unambiguous `token` query parameter. Duplicate or empty values fail
/// closed rather than guessing which one the caller meant.
fn query_token(uri: &Uri) -> Option<String> {
    let values: Vec<String> = url::form_urlencoded::parse(uri.query()?.as_bytes())
        .filter(|(key, _)| key == "token")
        .map(|(_, value)| value.into_owned())
        .collect();
    let [token] = values.as_slice() else {
        return None;
    };
    (!token.is_empty()).then(|| token.clone())
}

/// An Authorization header, even an invalid one, suppresses query fallback so
/// a bad header cannot silently become a valid URL credential.
fn presented_token(headers: &HeaderMap, uri: &Uri, allow_query_token: bool) -> Option<String> {
    if headers.contains_key(header::AUTHORIZATION) {
        return bearer_token(headers);
    }
    if allow_query_token {
        return query_token(uri);
    }
    None
}

async fn token_is_valid(auth: &AuthState, token: &str) -> bool {
    let tokens = auth.tokens.clone();
    let token = token.to_owned();
    match tokio::task::spawn_blocking(move || tokens.authenticate(&token)).await {
        Ok(Ok(Some(_))) => true,
        Ok(Ok(None)) => false,
        Ok(Err(err)) => {
            tracing::error!(%err, "read token store");
            false
        }
        Err(err) => {
            tracing::error!(%err, "token lookup task");
            false
        }
    }
}

fn html_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn request_origin(headers: &HeaderMap) -> String {
    let scheme = headers
        .get("x-forwarded-proto")
        .and_then(|value| value.to_str().ok())
        .filter(|value| matches!(*value, "http" | "https"))
        .unwrap_or("http");
    let host = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty())
        .unwrap_or("localhost");
    format!("{scheme}://{host}")
}

fn setup_json(endpoint: &str, token: Option<&str>, query_token: bool) -> (String, Option<String>) {
    let token = token.unwrap_or("<TOKEN>");
    let header_json = serde_json::json!({
        "mcpServers": {
            "ego-bridge": {
                "url": endpoint,
                "headers": { "Authorization": format!("Bearer {token}") },
                "deferred": true
            }
        }
    });
    let query_json = query_token.then(|| {
        let encoded = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("token", token)
            .finish();
        serde_json::to_string_pretty(&serde_json::json!({
            "mcpServers": {
                "ego-bridge": {
                    "url": format!("{endpoint}?{encoded}"),
                    "deferred": true
                }
            }
        }))
        .unwrap_or_default()
    });
    (
        serde_json::to_string_pretty(&header_json).unwrap_or_default(),
        query_json,
    )
}

const SETUP_TEMPLATE: &str = r#"<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>ego-bridge MCP setup</title>
  <style>
    :root { color-scheme: light dark; font-family: ui-sans-serif, system-ui, sans-serif; }
    body { max-width: 960px; margin: 2rem auto; padding: 0 1.25rem; line-height: 1.5; }
    h1, h2 { line-height: 1.2; }
    code, pre { font-family: ui-monospace, SFMono-Regular, Consolas, monospace; }
    code { overflow-wrap: anywhere; }
    .card { border: 1px solid #8886; border-radius: 10px; padding: 1rem; margin: 1rem 0; }
    .row { display: flex; gap: .75rem; align-items: center; flex-wrap: wrap; }
    pre { overflow-x: auto; padding: .75rem; border-radius: 8px; background: #8881; }
    button { cursor: pointer; border: 1px solid #8888; border-radius: 6px; padding: .35rem .65rem; background: transparent; color: inherit; }
    input { min-width: 14rem; padding: .35rem .5rem; border: 1px solid #8888; border-radius: 6px; background: transparent; color: inherit; }
    .warn { border-color: #d97706; }
    .muted { opacity: .75; }
  </style>
</head>
<body>
  <h1>ego-bridge MCP setup</h1>
  <p>Add this endpoint to a Streamable HTTP MCP client. The endpoint is shown without a token; use one of the snippets below.</p>

  <section class="card">
    <h2>MCP endpoint</h2>
    <div class="row"><code id="endpoint">__ENDPOINT__</code><button data-copy="endpoint">Copy URL</button></div>
    <p class="muted">__TOKEN_STATUS__</p>
  </section>

  <section class="card">
    <h2>Host settings</h2>
    <p>Listen address for the next server start. A CLI <code>--listen</code> value still overrides this file.</p>
    <div class="row">
      <label for="listen">Listen</label>
      <input id="listen" value="__CONFIGURED_LISTEN__" spellcheck="false">
      <button id="save-listen" type="button">Save</button>
      <span id="settings-status" class="muted"></span>
    </div>
    <p class="muted">Restart the bridge after saving. Binding 0.0.0.0 exposes every interface; use a firewall, private network, or tunnel.</p>
  </section>

  __QUERY_SECTION__

  <section class="card">
    <h2>Kimi / generic JSON</h2>
    <p>Kimi: run <code>/mcp-config</code>, choose HTTP, and use the endpoint and Authorization header above. Or merge this entry into the client's <code>mcpServers</code>. Kimi accepts the optional <code>deferred</code> field.</p>
    <button data-copy="header-json">Copy JSON</button>
    <pre id="header-json">__HEADER_JSON__</pre>
  </section>

  <script>
    const authToken = __TOKEN_LITERAL__;
    async function copyText(text) {
      if (navigator.clipboard && window.isSecureContext) return navigator.clipboard.writeText(text);
      const area = document.createElement('textarea');
      area.value = text;
      document.body.appendChild(area);
      area.select();
      document.execCommand('copy');
      area.remove();
    }
    for (const button of document.querySelectorAll('button[data-copy]')) {
      button.addEventListener('click', async () => {
        const target = document.getElementById(button.dataset.copy);
        if (!target) return;
        await copyText(target.textContent);
        const old = button.textContent;
        button.textContent = 'Copied';
        setTimeout(() => { button.textContent = old; }, 1200);
      });
    }

    const saveListen = document.getElementById('save-listen');
    const listenInput = document.getElementById('listen');
    const settingsStatus = document.getElementById('settings-status');
    if (!authToken) {
      saveListen.disabled = true;
      settingsStatus.textContent = 'Authenticate this page to edit settings.';
    }
    saveListen.addEventListener('click', async () => {
      settingsStatus.textContent = 'Saving…';
      try {
        const response = await fetch('/setup/settings', {
          method: 'POST',
          headers: {
            'content-type': 'application/json',
            'authorization': `Bearer ${authToken}`,
          },
          body: JSON.stringify({ listen: listenInput.value.trim() }),
        });
        const result = await response.json().catch(() => ({}));
        if (!response.ok) throw new Error(result.error || `HTTP ${response.status}`);
        settingsStatus.textContent = `Saved ${result.listen}; restart the bridge to apply.`;
      } catch (error) {
        settingsStatus.textContent = `Save failed: ${error.message}`;
      }
    });
  </script>
</body>
</html>
"#;

async fn save_settings(
    State(auth): State<AuthState>,
    headers: HeaderMap,
    uri: Uri,
    Json(settings): Json<config::HostSettings>,
) -> Response {
    let Some(token) = presented_token(&headers, &uri, auth.allow_query_token) else {
        return unauthorized();
    };
    if !token_is_valid(&auth, &token).await {
        return unauthorized();
    }
    if settings.listen.port() == 0 {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "listen port must not be 0" })),
        )
            .into_response();
    }
    if let Err(err) = config::save_settings(&auth.home, &settings) {
        tracing::error!(%err, "save host settings");
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": "failed to save settings" })),
        )
            .into_response();
    }
    Json(serde_json::json!({
        "saved": true,
        "listen": settings.listen,
        "restart_required": true
    }))
    .into_response()
}

async fn setup_page(State(auth): State<AuthState>, request: Request) -> Response {
    let mut authenticated_token = None;
    if let Some(token) = presented_token(request.headers(), request.uri(), auth.allow_query_token)
        && token_is_valid(&auth, &token).await
    {
        authenticated_token = Some(token);
    }

    let endpoint = format!("{}/mcp", request_origin(request.headers()));
    let configured_listen = config::load_settings(&auth.home)
        .unwrap_or_default()
        .listen;
    let actual_token = authenticated_token.as_deref();
    let (header_json, query_json) = setup_json(&endpoint, actual_token, auth.allow_query_token);
    let token_status = if actual_token.is_some() {
        "This request is authenticated, so the snippets include the presented token."
    } else if auth.allow_query_token {
        "Open this page as /setup?token=... to fill the token automatically."
    } else {
        "Create a token with `ego-bridge token add <name>` and replace <TOKEN> in the snippet."
    };
    let query_section = query_json.map_or_else(String::new, |json| {
        let encoded = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("token", actual_token.unwrap_or("<TOKEN>"))
            .finish();
        format!(
            r#"<section class="card warn">
    <h2>Query-token URL (opt-in)</h2>
    <p>Query-string tokens are enabled on this server. They can leak through proxy logs, shell history, and browser history.</p>
    <div class="row"><code id="query-endpoint">{}?{}</code><button data-copy="query-endpoint">Copy URL</button></div>
    <button data-copy="query-json">Copy JSON</button>
    <pre id="query-json">{}</pre>
  </section>"#,
            html_escape(&endpoint),
            html_escape(&encoded),
            html_escape(&json),
        )
    });

    let token_literal = serde_json::to_string(actual_token.unwrap_or(""))
        .unwrap_or_else(|_| "\"\"".to_owned())
        .replace('<', "\\u003c");
    let html = SETUP_TEMPLATE
        .replace("__ENDPOINT__", &html_escape(&endpoint))
        .replace("__TOKEN_STATUS__", &html_escape(token_status))
        .replace("__CONFIGURED_LISTEN__", &html_escape(&configured_listen.to_string()))
        .replace("__TOKEN_LITERAL__", &token_literal)
        .replace("__QUERY_SECTION__", &query_section)
        .replace("__HEADER_JSON__", &html_escape(&header_json));
    let mut response = Html(html).into_response();
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; base-uri 'none'; frame-ancestors 'none'",
        ),
    );
    response
}

/// Build the HTTP app: `/mcp` behind bearer auth, `/healthz` open.
pub fn app(options: &ServeOptions, cancel: CancellationToken) -> std::io::Result<axum::Router> {
    std::fs::create_dir_all(&options.home)?;
    config::restrict_dir(&options.home)?;
    let runs_dir = config::runs_dir(&options.home);
    // Leftovers from a crash are never needed again.
    match std::fs::remove_dir_all(&runs_dir) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    std::fs::create_dir_all(&runs_dir)?;
    // Canonical so `realpath` inside scripts maps back to caller paths.
    let runs_dir = std::fs::canonicalize(&runs_dir)?;

    let shared = Arc::new(Shared {
        ego: EgoBrowser::new(options.ego_browser.clone(), options.max_stream_bytes),
        audit: AuditLog::new(config::audit_path(&options.home)),
        runs_dir,
        runs: Semaphore::new(options.max_concurrent_runs.max(1)),
        default_timeout: options.default_timeout,
        max_timeout: options.max_timeout,
        max_output_file_bytes: options.max_output_file_bytes,
    });

    let mut hosts = vec![
        "localhost".to_owned(),
        "127.0.0.1".to_owned(),
        "::1".to_owned(),
    ];
    hosts.extend(options.allowed_hosts.iter().cloned());
    let mcp_config = StreamableHttpServerConfig::default()
        .with_allowed_hosts(hosts)
        .with_sse_keep_alive(Some(Duration::from_secs(15)))
        // Stateless: every call stands alone, and a client that disconnects
        // cancels its run (rmcp only cancels on disconnect without sessions).
        .with_legacy_session_mode(false)
        .with_cancellation_token(cancel.child_token());
    let mut mcp_config = mcp_config;
    mcp_config.max_request_body_bytes = options.max_request_bytes;

    let factory_shared = Arc::clone(&shared);
    let mcp = StreamableHttpService::new(
        move || Ok(Bridge::new(Arc::clone(&factory_shared))),
        Arc::new(LocalSessionManager::default()),
        mcp_config,
    );
    if options.allow_query_token {
        tracing::warn!(
            "query-string bearer tokens are enabled; URLs containing them may leak through logs and history"
        );
    }
    let auth = AuthState {
        tokens: TokenStore::new(config::tokens_path(&options.home)),
        allow_query_token: options.allow_query_token,
        home: options.home.clone(),
    };
    let protected = axum::Router::new()
        .nest_service("/mcp", mcp)
        .layer(middleware::from_fn_with_state(auth.clone(), require_token));
    let setup = axum::Router::new()
        .route("/setup", get(setup_page))
        .route("/setup/settings", post(save_settings))
        .with_state(auth);
    Ok(axum::Router::new()
        .route("/healthz", get(|| async { "ok\n" }))
        .merge(setup)
        .merge(protected))
}

/// Serve until Ctrl-C or SIGTERM.
pub async fn serve(options: ServeOptions) -> anyhow::Result<()> {
    let cancel = CancellationToken::new();
    let router = app(&options, cancel.clone())?;
    let listener = tokio::net::TcpListener::bind(options.listen).await?;
    tracing::info!(
        listen = %listener.local_addr()?,
        ego_browser = %options.ego_browser.display(),
        home = %options.home.display(),
        "ego-bridge serving MCP at /mcp"
    );
    let shutdown = cancel.clone();
    tokio::spawn(async move {
        wait_for_signal().await;
        shutdown.cancel();
    });
    axum::serve(listener, router)
        .with_graceful_shutdown(async move { cancel.cancelled_owned().await })
        .await?;
    Ok(())
}

async fn wait_for_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
            }
            Err(err) => {
                tracing::warn!(%err, "install SIGTERM handler");
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
