//! Local-only browser workbench combining:
//! 1. The existing PTY-backed terminal (`/{token}/ws`, untouched);
//! 2. A Jupyter-compatible C Notebook mode (`/{token}/api/*`) with workspace
//!    file tree, atomic saves, `.ipynb_checkpoints`, and import/export.

use crate::i18n::{self, Language};
use crate::notebook::{
    format::{Notebook, export_c_from_notebook},
    fs::{FsError, WorkspaceFs},
    kernel::{KernelConfig, KernelManager},
};
use crate::proc;
use anyhow::{Context, Result, anyhow};
use axum::{
    Json, Router,
    body::Body,
    extract::{
        DefaultBodyLimit, Query, State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    http::{
        HeaderMap, HeaderValue, Response, StatusCode,
        header::{self, HeaderName},
    },
    response::IntoResponse,
    routing::{get, post},
};
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use serde::Deserialize;
use serde_json::json;
use std::{
    collections::BTreeMap,
    ffi::OsString,
    io::{Read, Write},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::{mpsc, watch};

const INDEX_HTML: &str = include_str!("../web/index.html");
const FAVICON_SVG: &[u8] = include_bytes!("../web/favicon.svg");
const APP_CSS: &[u8] = include_bytes!("../web/app.css");
const APP_JS: &[u8] = include_bytes!("../web/app.js");
const NOTEBOOK_JS: &[u8] = include_bytes!("../web/notebook.js");
const XTERM_CSS: &[u8] = include_bytes!("../web/vendor/xterm.css");
const XTERM_JS: &[u8] = include_bytes!("../web/vendor/xterm.js");
const FIT_ADDON_JS: &[u8] = include_bytes!("../web/vendor/addon-fit.js");
const CODEMIRROR_JS: &[u8] = include_bytes!("../web/vendor/codemirror.js");

const MAX_API_BODY_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone)]
pub struct Config {
    pub child_args: Vec<OsString>,
    pub cc: Option<String>,
    pub std: Option<String>,
    pub timeout_secs: u64,
    pub resident: bool,
    pub fallback_hint: Option<String>,
    pub language: Language,
    pub open_browser: bool,
    pub workspace_root: PathBuf,
}

#[derive(Clone)]
struct AppState {
    config: Config,
    expected_host: Arc<str>,
    expected_origin: Arc<str>,
    content_security_policy: Arc<str>,
    index_html: Arc<str>,
    fs: WorkspaceFs,
    kernels: KernelManager,
    shutdown: watch::Receiver<bool>,
}

struct PtySession {
    master: Arc<Mutex<Box<dyn MasterPty + Send>>>,
    input: mpsc::Sender<Vec<u8>>,
    output: mpsc::Receiver<Vec<u8>>,
    child: Box<dyn Child + Send + Sync>,
    terminated: bool,
}

fn pty_command(executable: &std::path::Path, config: &Config) -> CommandBuilder {
    let mut command = CommandBuilder::new(executable);
    #[cfg(windows)]
    {
        // portable-pty 0.9 overlays the process environment with registry
        // values on Windows, replacing the PATH that points at the configured
        // MinGW-w64 toolchain. Preserve the caller's complete environment,
        // including compiler paths and dynamically configured tools.
        command.env_clear();
        for (key, value) in std::env::vars_os() {
            command.env(key, value);
        }
    }
    command.args(config.child_args.iter());
    command.env("TERM", "xterm-256color");
    command.env("COLORTERM", "truecolor");
    command.env("C_SHELL_WEB", "1");
    if config.fallback_hint.is_some() {
        command.env("C_SHELL_WEB_RECOMMEND_CLANG_REPL", "1");
    }
    command
}

impl PtySession {
    fn spawn(config: &Config) -> Result<Self> {
        let executable =
            std::env::current_exe().context("cannot determine the current c-shell executable")?;
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .context("cannot create a pseudo-terminal")?;

        let command = pty_command(&executable, config);
        let child = pair
            .slave
            .spawn_command(command)
            .context("cannot start c-shell in the pseudo-terminal")?;
        drop(pair.slave);

        let mut reader = pair
            .master
            .try_clone_reader()
            .context("cannot open pseudo-terminal output")?;
        let mut writer = pair
            .master
            .take_writer()
            .context("cannot open pseudo-terminal input")?;
        let master = Arc::new(Mutex::new(pair.master));

        let (output_tx, output) = mpsc::channel::<Vec<u8>>(32);
        std::thread::Builder::new()
            .name("c-shell-web-pty-reader".into())
            .spawn(move || {
                let mut buffer = [0_u8; 8192];
                loop {
                    match reader.read(&mut buffer) {
                        Ok(0) | Err(_) => break,
                        Ok(length) => {
                            if output_tx.blocking_send(buffer[..length].to_vec()).is_err() {
                                break;
                            }
                        }
                    }
                }
            })
            .context("cannot start pseudo-terminal reader")?;

        let (input, mut input_rx) = mpsc::channel::<Vec<u8>>(32);
        std::thread::Builder::new()
            .name("c-shell-web-pty-writer".into())
            .spawn(move || {
                while let Some(bytes) = input_rx.blocking_recv() {
                    if writer.write_all(&bytes).is_err() || writer.flush().is_err() {
                        break;
                    }
                }
            })
            .context("cannot start pseudo-terminal writer")?;

        Ok(Self {
            master,
            input,
            output,
            child,
            terminated: false,
        })
    }

    fn resize(&self, cols: u16, rows: u16) {
        let Ok(master) = self.master.lock() else {
            return;
        };
        let _ = master.resize(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        });
    }

    fn terminate(&mut self) {
        if self.terminated {
            return;
        }
        self.terminated = true;
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
        }
        let _ = self.child.wait();
    }
}

impl Drop for PtySession {
    fn drop(&mut self) {
        self.terminate();
    }
}

pub fn serve(config: Config) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("cannot start the browser terminal runtime")?;
    let result = runtime.block_on(serve_async(config));
    runtime.shutdown_timeout(Duration::from_secs(1));
    result
}

async fn wait_for_shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sigterm) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sigterm.recv().await;
        } else {
            std::future::pending::<()>().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {}
        () = terminate => {}
    }
}

async fn serve_async(config: Config) -> Result<()> {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .context("cannot bind the local browser terminal")?;
    let address = listener.local_addr()?;
    let token = random_token()?;
    let root = format!("/{token}");
    let url = format!("http://{address}{root}/");
    let expected_host: Arc<str> = address.to_string().into();
    let expected_origin: Arc<str> = format!("http://{address}").into();
    let content_security_policy: Arc<str> = format!(
        // xterm.js and CodeMirror 6 inject element/style-mod CSS dynamically,
        // so inline styles are required. Scripts remain restricted to bundled
        // same-origin files.
        "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; \
         connect-src 'self' ws://{address}; img-src 'self' data:; object-src 'none'; \
         base-uri 'none'; frame-ancestors 'none'; form-action 'none'"
    )
    .into();
    let fs = WorkspaceFs::new(config.workspace_root.clone())
        .context("cannot open workspace directory")?;
    let kernels = KernelManager::new(KernelConfig {
        cc: config.cc.clone(),
        std: config.std.clone(),
        timeout: Duration::from_secs(config.timeout_secs),
        resident: config.resident,
        fallback_hint: config.fallback_hint.clone(),
        language: config.language,
    });
    let index_html: Arc<str> = render_index(config.language).into();
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let kernels_for_shutdown = kernels.clone();
    let state = AppState {
        config: config.clone(),
        expected_host,
        expected_origin,
        content_security_policy,
        index_html,
        fs,
        kernels,
        shutdown: shutdown_rx,
    };

    // Register the tokenized paths explicitly. Axum intentionally distinguishes
    // a nested router's empty remainder from `/`, which would otherwise make
    // the printed trailing-slash URL return 404.
    let app = Router::new()
        .route(&format!("{root}/"), get(index))
        .route(&format!("{root}/favicon.svg"), get(favicon_svg))
        .route(&format!("{root}/app.css"), get(app_css))
        .route(&format!("{root}/app.js"), get(app_js))
        .route(&format!("{root}/notebook.js"), get(notebook_js))
        .route(&format!("{root}/xterm.css"), get(xterm_css))
        .route(&format!("{root}/xterm.js"), get(xterm_js))
        .route(&format!("{root}/addon-fit.js"), get(fit_addon_js))
        .route(&format!("{root}/codemirror.js"), get(codemirror_js))
        .route(&format!("{root}/ws"), get(upgrade))
        .route(&format!("{root}/api/tree"), get(api_tree))
        .route(
            &format!("{root}/api/file"),
            get(api_get_file)
                .post(api_create_file)
                .put(api_save_file)
                .patch(api_rename_file)
                .delete(api_delete_file),
        )
        .route(
            &format!("{root}/api/checkpoint/revert"),
            post(api_revert_checkpoint),
        )
        .route(&format!("{root}/api/import"), post(api_import))
        .route(&format!("{root}/api/export"), get(api_export))
        .route(&format!("{root}/api/export-c"), post(api_export_c))
        .route(&format!("{root}/api/kernel/status"), get(api_kernel_status))
        .route(
            &format!("{root}/api/kernel/execute"),
            post(api_kernel_execute),
        )
        .route(
            &format!("{root}/api/kernel/interrupt"),
            post(api_kernel_interrupt),
        )
        .route(
            &format!("{root}/api/kernel/restart"),
            post(api_kernel_restart),
        )
        .route(
            &format!("{root}/api/kernel/complete"),
            post(api_kernel_complete),
        )
        .route(&format!("{root}/api/kernel/source"), get(api_kernel_source))
        .layer(DefaultBodyLimit::max(MAX_API_BODY_BYTES))
        .with_state(state);

    println!(
        "{}",
        i18n::text_with_for(config.language, "web-listening", &[("url", url.clone())])
    );
    println!("{}", i18n::text_for(config.language, "web-stop-hint"));
    if let Some(hint) = &config.fallback_hint {
        println!("{hint}");
    }
    std::io::stdout().flush()?;

    if config.open_browser && webbrowser::open(&url).is_err() {
        eprintln!("{}", i18n::text_for(config.language, "web-open-failed"));
    }

    let (signal_tx, mut signal_rx) = tokio::sync::oneshot::channel::<()>();
    let shutdown = async move {
        wait_for_shutdown_signal().await;
        proc::request_interrupt();
        let _ = shutdown_tx.send(true);
        let _ = signal_tx.send(());
    };
    let mut server = Box::pin(std::future::IntoFuture::into_future(
        axum::serve(listener, app).with_graceful_shutdown(shutdown),
    ));
    let server_result = tokio::select! {
        res = &mut server => res,
        _ = &mut signal_rx => {
            // Give active WebSockets and in-flight requests a short window to
            // close cleanly, or exit immediately on a second Ctrl-C / SIGTERM.
            tokio::select! {
                res = &mut server => res,
                () = tokio::time::sleep(Duration::from_secs(2)) => Ok(()),
                () = wait_for_shutdown_signal() => Ok(()),
            }
        }
    };
    kernels_for_shutdown.shutdown_all();
    server_result.context("browser terminal server failed")
}

// ---------------------------------------------------------------------------
// Static assets
// ---------------------------------------------------------------------------

async fn index(State(state): State<AppState>) -> Response<Body> {
    asset_response(
        &state,
        "text/html; charset=utf-8",
        Body::from(state.index_html.to_string()),
        false,
    )
}

async fn favicon_svg(State(state): State<AppState>) -> Response<Body> {
    asset_response(
        &state,
        "image/svg+xml; charset=utf-8",
        Body::from(FAVICON_SVG),
        false,
    )
}

async fn app_css(State(state): State<AppState>) -> Response<Body> {
    asset_response(
        &state,
        "text/css; charset=utf-8",
        Body::from(APP_CSS),
        false,
    )
}

async fn app_js(State(state): State<AppState>) -> Response<Body> {
    asset_response(
        &state,
        "text/javascript; charset=utf-8",
        Body::from(APP_JS),
        false,
    )
}

async fn notebook_js(State(state): State<AppState>) -> Response<Body> {
    asset_response(
        &state,
        "text/javascript; charset=utf-8",
        Body::from(NOTEBOOK_JS),
        false,
    )
}

async fn xterm_css(State(state): State<AppState>) -> Response<Body> {
    asset_response(
        &state,
        "text/css; charset=utf-8",
        Body::from(XTERM_CSS),
        true,
    )
}

async fn xterm_js(State(state): State<AppState>) -> Response<Body> {
    asset_response(
        &state,
        "text/javascript; charset=utf-8",
        Body::from(XTERM_JS),
        true,
    )
}

async fn fit_addon_js(State(state): State<AppState>) -> Response<Body> {
    asset_response(
        &state,
        "text/javascript; charset=utf-8",
        Body::from(FIT_ADDON_JS),
        true,
    )
}

async fn codemirror_js(State(state): State<AppState>) -> Response<Body> {
    asset_response(
        &state,
        "text/javascript; charset=utf-8",
        Body::from(CODEMIRROR_JS),
        true,
    )
}

fn asset_response(
    state: &AppState,
    content_type: &'static str,
    body: Body,
    immutable: bool,
) -> Response<Body> {
    let cache_control = if immutable {
        "private, max-age=31536000, immutable"
    } else {
        "no-store"
    };
    Response::builder()
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, cache_control)
        .header(
            header::CONTENT_SECURITY_POLICY,
            &*state.content_security_policy,
        )
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(header::REFERRER_POLICY, "no-referrer")
        .header(
            HeaderName::from_static("cross-origin-resource-policy"),
            "same-origin",
        )
        .body(body)
        .expect("valid static response")
}

// ---------------------------------------------------------------------------
// Terminal WebSocket (untouched protocol)
// ---------------------------------------------------------------------------

async fn upgrade(
    State(state): State<AppState>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> impl IntoResponse {
    if !request_is_local(&headers, &state) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let socket_state = state.clone();
    ws.max_message_size(1024 * 1024)
        .max_frame_size(1024 * 1024)
        .on_upgrade(move |socket| handle_socket(socket, socket_state))
        .into_response()
}

async fn handle_socket(mut socket: WebSocket, state: AppState) {
    let config = state.config.clone();
    let session = match tokio::task::spawn_blocking(move || PtySession::spawn(&config)).await {
        Ok(Ok(session)) => session,
        Ok(Err(error)) => {
            let message = i18n::text_with_for(
                state.config.language,
                "web-session-failed",
                &[("error", error.to_string())],
            );
            let _ = socket
                .send(Message::Binary(format!("\r\n{message}\r\n").into()))
                .await;
            return;
        }
        Err(error) => {
            let message = i18n::text_with_for(
                state.config.language,
                "web-session-failed",
                &[("error", error.to_string())],
            );
            let _ = socket
                .send(Message::Binary(format!("\r\n{message}\r\n").into()))
                .await;
            return;
        }
    };

    let mut shutdown = state.shutdown.clone();
    let mut session = session;
    loop {
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            output = session.output.recv() => {
                let Some(output) = output else {
                    break;
                };
                if socket.send(Message::Binary(output.into())).await.is_err() {
                    break;
                }
            }
            incoming = socket.recv() => {
                match incoming {
                    Some(Ok(Message::Binary(bytes))) => {
                        if session.input.send(bytes.to_vec()).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Text(text))) => {
                        if let Some((cols, rows)) = parse_resize(&text) {
                            session.resize(cols, rows);
                        }
                    }
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                }
            }
        }
    }

    let _ = tokio::task::spawn_blocking(move || session.terminate()).await;
}

// ---------------------------------------------------------------------------
// Notebook & Workspace HTTP API
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct PathQuery {
    #[serde(default)]
    path: String,
}

#[derive(Deserialize)]
struct ExportQuery {
    path: String,
    #[serde(default = "default_export_format")]
    format: String,
}

fn default_export_format() -> String {
    "ipynb".to_string()
}

#[derive(Deserialize)]
struct CreateFileRequest {
    #[serde(default)]
    dir: String,
    #[serde(default = "default_create_kind")]
    kind: String,
    name: Option<String>,
    notebook: Option<Notebook>,
    #[serde(default)]
    auto_rename: bool,
}

fn default_create_kind() -> String {
    "notebook".to_string()
}

#[derive(Deserialize)]
struct SaveFileRequest {
    path: String,
    notebook: Notebook,
    expected_mtime_ms: Option<u64>,
    #[serde(default)]
    force: bool,
    #[serde(default = "default_true")]
    create_checkpoint: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Deserialize)]
struct RenameFileRequest {
    from: String,
    to: String,
}

#[derive(Deserialize)]
struct RevertCheckpointRequest {
    path: String,
}

#[derive(Deserialize)]
struct ImportRequest {
    #[serde(default)]
    dir: String,
    filename: String,
    content: String,
}

#[derive(Deserialize)]
struct ExportCRequest {
    notebook: Notebook,
}

#[derive(Deserialize)]
struct KernelIdQuery {
    id: Option<String>,
}

#[derive(Deserialize)]
struct ExecuteRequest {
    id: Option<String>,
    code: String,
}

#[derive(Deserialize)]
struct RestartRequest {
    id: Option<String>,
}

#[derive(Deserialize)]
struct CompleteRequest {
    id: Option<String>,
    line: String,
    pos: usize,
}

fn api_error(status: StatusCode, message: impl Into<String>) -> Response<Body> {
    (status, Json(json!({ "error": message.into() }))).into_response()
}

fn fs_error_response(error: FsError) -> Response<Body> {
    match error {
        FsError::BadPath(m) | FsError::InvalidContent(m) => api_error(StatusCode::BAD_REQUEST, m),
        FsError::NotFound(m) => api_error(StatusCode::NOT_FOUND, m),
        FsError::AlreadyExists(m) => api_error(StatusCode::CONFLICT, m),
        FsError::Conflict { current_mtime_ms } => (
            StatusCode::CONFLICT,
            Json(json!({
                "error": "file has been modified on disk since it was loaded",
                "conflict": true,
                "current_mtime_ms": current_mtime_ms,
            })),
        )
            .into_response(),
        FsError::Io(m) => api_error(StatusCode::INTERNAL_SERVER_ERROR, m),
    }
}

async fn api_tree(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<PathQuery>,
) -> Response<Body> {
    if !request_is_local_api(&headers, &state, false) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let fs = state.fs.clone();
    match tokio::task::spawn_blocking(move || fs.list_dir(&query.path)).await {
        Ok(Ok(listing)) => Json(listing).into_response(),
        Ok(Err(err)) => fs_error_response(err),
        Err(err) => api_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

async fn api_get_file(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<PathQuery>,
) -> Response<Body> {
    if !request_is_local_api(&headers, &state, false) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let fs = state.fs.clone();
    match tokio::task::spawn_blocking(move || fs.load_notebook(&query.path)).await {
        Ok(Ok(loaded)) => Json(loaded).into_response(),
        Ok(Err(err)) => fs_error_response(err),
        Err(err) => api_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

async fn api_create_file(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<CreateFileRequest>,
) -> Response<Body> {
    if !request_is_local_api(&headers, &state, true) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let fs = state.fs.clone();
    match req.kind.as_str() {
        "dir" => {
            let Some(name) = req.name else {
                return api_error(StatusCode::BAD_REQUEST, "folder name is required");
            };
            match tokio::task::spawn_blocking(move || fs.create_dir(&req.dir, &name)).await {
                Ok(Ok(entry)) => (StatusCode::CREATED, Json(entry)).into_response(),
                Ok(Err(err)) => fs_error_response(err),
                Err(err) => api_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
            }
        }
        "notebook" => {
            match tokio::task::spawn_blocking(move || {
                fs.create_notebook(&req.dir, req.name.as_deref(), req.notebook, req.auto_rename)
            })
            .await
            {
                Ok(Ok(loaded)) => (StatusCode::CREATED, Json(loaded)).into_response(),
                Ok(Err(err)) => fs_error_response(err),
                Err(err) => api_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
            }
        }
        _ => api_error(StatusCode::BAD_REQUEST, "unsupported kind"),
    }
}

async fn api_save_file(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<SaveFileRequest>,
) -> Response<Body> {
    if !request_is_local_api(&headers, &state, true) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let fs = state.fs.clone();
    match tokio::task::spawn_blocking(move || {
        fs.save_notebook(
            &req.path,
            &req.notebook,
            req.expected_mtime_ms,
            req.force,
            req.create_checkpoint,
        )
    })
    .await
    {
        Ok(Ok(receipt)) => Json(receipt).into_response(),
        Ok(Err(err)) => fs_error_response(err),
        Err(err) => api_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

async fn api_rename_file(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<RenameFileRequest>,
) -> Response<Body> {
    if !request_is_local_api(&headers, &state, true) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let fs = state.fs.clone();
    match tokio::task::spawn_blocking(move || fs.rename(&req.from, &req.to)).await {
        Ok(Ok(path)) => Json(json!({ "path": path })).into_response(),
        Ok(Err(err)) => fs_error_response(err),
        Err(err) => api_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

async fn api_delete_file(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<PathQuery>,
) -> Response<Body> {
    if !request_is_local_api(&headers, &state, true) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let fs = state.fs.clone();
    match tokio::task::spawn_blocking(move || fs.delete(&query.path)).await {
        Ok(Ok(())) => Json(json!({ "ok": true })).into_response(),
        Ok(Err(err)) => fs_error_response(err),
        Err(err) => api_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

async fn api_revert_checkpoint(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<RevertCheckpointRequest>,
) -> Response<Body> {
    if !request_is_local_api(&headers, &state, true) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let fs = state.fs.clone();
    match tokio::task::spawn_blocking(move || fs.revert_checkpoint(&req.path)).await {
        Ok(Ok(loaded)) => Json(loaded).into_response(),
        Ok(Err(err)) => fs_error_response(err),
        Err(err) => api_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

async fn api_import(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<ImportRequest>,
) -> Response<Body> {
    if !request_is_local_api(&headers, &state, true) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let fs = state.fs.clone();
    match tokio::task::spawn_blocking(move || fs.import_file(&req.dir, &req.filename, &req.content))
        .await
    {
        Ok(Ok(loaded)) => (StatusCode::CREATED, Json(loaded)).into_response(),
        Ok(Err(err)) => fs_error_response(err),
        Err(err) => api_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

async fn api_export(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<ExportQuery>,
) -> Response<Body> {
    if !request_is_local_api(&headers, &state, false) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let fs = state.fs.clone();
    match tokio::task::spawn_blocking(move || fs.export_file(&query.path, &query.format)).await {
        Ok(Ok((filename, content_type, body))) => {
            let safe_name: String = filename
                .chars()
                .filter(|c| !matches!(c, '"' | '\r' | '\n' | '/' | '\\'))
                .collect();
            Response::builder()
                .header(header::CONTENT_TYPE, content_type)
                .header(header::CACHE_CONTROL, "no-store")
                .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
                .header(
                    header::CONTENT_DISPOSITION,
                    format!("attachment; filename=\"{safe_name}\""),
                )
                .body(Body::from(body))
                .expect("valid export response")
        }
        Ok(Err(err)) => fs_error_response(err),
        Err(err) => api_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

async fn api_export_c(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<ExportCRequest>,
) -> Response<Body> {
    if !request_is_local_api(&headers, &state, true) {
        return StatusCode::FORBIDDEN.into_response();
    }
    match tokio::task::spawn_blocking(move || export_c_from_notebook(&req.notebook)).await {
        Ok(code) => Json(json!({ "code": code })).into_response(),
        Err(err) => api_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

async fn api_kernel_status(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<KernelIdQuery>,
) -> Response<Body> {
    if !request_is_local_api(&headers, &state, false) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let kernels = state.kernels.clone();
    match tokio::task::spawn_blocking(move || kernels.status(query.id.as_deref())).await {
        Ok(status) => Json(status).into_response(),
        Err(err) => api_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

async fn api_kernel_execute(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<ExecuteRequest>,
) -> Response<Body> {
    if !request_is_local_api(&headers, &state, true) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let kernels = state.kernels.clone();
    match tokio::task::spawn_blocking(move || kernels.execute(req.id.as_deref(), &req.code)).await {
        Ok(Ok(res)) => Json(res).into_response(),
        Ok(Err(err)) => api_error(StatusCode::INTERNAL_SERVER_ERROR, format!("{err:#}")),
        Err(err) => api_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

async fn api_kernel_interrupt(State(state): State<AppState>, headers: HeaderMap) -> Response<Body> {
    if !request_is_local_api(&headers, &state, true) {
        return StatusCode::FORBIDDEN.into_response();
    }
    state.kernels.interrupt();
    Json(json!({ "ok": true })).into_response()
}

async fn api_kernel_restart(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<RestartRequest>,
) -> Response<Body> {
    if !request_is_local_api(&headers, &state, true) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let kernels = state.kernels.clone();
    match tokio::task::spawn_blocking(move || kernels.restart(req.id.as_deref())).await {
        Ok(Ok(status)) => Json(status).into_response(),
        Ok(Err(err)) => api_error(StatusCode::INTERNAL_SERVER_ERROR, format!("{err:#}")),
        Err(err) => api_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

async fn api_kernel_complete(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<CompleteRequest>,
) -> Response<Body> {
    if !request_is_local_api(&headers, &state, true) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let kernels = state.kernels.clone();
    match tokio::task::spawn_blocking(move || {
        kernels.complete(req.id.as_deref(), &req.line, req.pos)
    })
    .await
    {
        Ok(Ok(res)) => Json(res).into_response(),
        Ok(Err(err)) => api_error(StatusCode::INTERNAL_SERVER_ERROR, format!("{err:#}")),
        Err(err) => api_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

async fn api_kernel_source(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<KernelIdQuery>,
) -> Response<Body> {
    if !request_is_local_api(&headers, &state, false) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let kernels = state.kernels.clone();
    match tokio::task::spawn_blocking(move || kernels.export_session_c(query.id.as_deref())).await {
        Ok(Ok(code)) => Json(json!({ "code": code })).into_response(),
        Ok(Err(err)) => api_error(StatusCode::INTERNAL_SERVER_ERROR, format!("{err:#}")),
        Err(err) => api_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn request_is_local(headers: &HeaderMap, state: &AppState) -> bool {
    let header = |name| {
        headers
            .get(name)
            .and_then(|value: &HeaderValue| value.to_str().ok())
    };
    header(header::HOST) == Some(&state.expected_host)
        && header(header::ORIGIN) == Some(&state.expected_origin)
}

fn request_is_local_api(headers: &HeaderMap, state: &AppState, require_origin: bool) -> bool {
    let get_str = |name: HeaderName| {
        headers
            .get(name)
            .and_then(|value: &HeaderValue| value.to_str().ok())
    };
    if get_str(header::HOST) != Some(&state.expected_host) {
        return false;
    }
    let origin = get_str(header::ORIGIN);
    if require_origin {
        if origin != Some(&state.expected_origin) {
            return false;
        }
    } else if let Some(origin) = origin
        && origin != &*state.expected_origin
    {
        return false;
    }
    if let Some(fetch_site) = get_str(HeaderName::from_static("sec-fetch-site"))
        && fetch_site != "same-origin"
        && fetch_site != "none"
    {
        return false;
    }
    true
}

fn parse_resize(message: &str) -> Option<(u16, u16)> {
    let mut parts = message.split(':');
    if parts.next()? != "resize" {
        return None;
    }
    let cols = parts.next()?.parse::<u16>().ok()?;
    let rows = parts.next()?.parse::<u16>().ok()?;
    if parts.next().is_some() || !(2..=1000).contains(&cols) || !(1..=1000).contains(&rows) {
        return None;
    }
    Some((cols, rows))
}

fn random_token() -> Result<String> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes).map_err(|error| anyhow!("cannot create access token: {error}"))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn web_i18n_json(language: Language) -> String {
    let keys = [
        "web-tab-terminal",
        "web-tab-notebook",
        "web-files-title",
        "web-new-notebook",
        "web-new-folder",
        "web-import",
        "web-refresh",
        "web-save",
        "web-revert",
        "web-add-code",
        "web-add-markdown",
        "web-run",
        "web-run-all",
        "web-stop",
        "web-restart",
        "web-restart-run-all",
        "web-clear-outputs",
        "web-export-ipynb",
        "web-export-c",
        "web-rename",
        "web-delete",
        "web-download",
        "web-unsaved",
        "web-saved",
        "web-autosaved",
        "web-checkpoint",
        "web-no-notebook-title",
        "web-no-notebook-hint",
        "web-kernel-idle",
        "web-kernel-busy",
        "web-kernel-error",
        "web-mode-resident",
        "web-mode-replay",
        "web-conflict-title",
        "web-conflict-body",
        "web-conflict-reload",
        "web-conflict-overwrite",
        "web-cancel",
        "web-confirm-delete",
        "web-confirm-revert",
        "web-prompt-folder",
        "web-prompt-rename",
        "web-markdown-placeholder",
        "web-code-placeholder",
        "web-empty-dir",
        "web-open-as-notebook",
        "web-unsaved-leave",
        "web-theme-label",
        "web-theme-system",
        "web-theme-light",
        "web-theme-dark",
        "web-theme-system-tip",
        "web-theme-light-tip",
        "web-theme-dark-tip",
        "web-move-up",
        "web-move-down",
        "web-toggle-cell-type",
    ];
    let mut map = BTreeMap::new();
    for key in keys {
        map.insert(key, i18n::text_for(language, key));
    }
    serde_json::to_string(&map).unwrap_or_else(|_| "{}".to_string())
}

fn render_index(language: Language) -> String {
    INDEX_HTML
        .replace("{{lang}}", language.code())
        .replace(
            "{{connecting}}",
            &html_escape(&i18n::text_for(language, "web-connecting")),
        )
        .replace(
            "{{disconnected}}",
            &html_escape(&i18n::text_for(language, "web-disconnected")),
        )
        .replace(
            "{{tab_terminal}}",
            &html_escape(&i18n::text_for(language, "web-tab-terminal")),
        )
        .replace(
            "{{tab_notebook}}",
            &html_escape(&i18n::text_for(language, "web-tab-notebook")),
        )
        .replace(
            "{{theme_label}}",
            &html_escape(&i18n::text_for(language, "web-theme-label")),
        )
        .replace(
            "{{theme_system}}",
            &html_escape(&i18n::text_for(language, "web-theme-system")),
        )
        .replace(
            "{{theme_light}}",
            &html_escape(&i18n::text_for(language, "web-theme-light")),
        )
        .replace(
            "{{theme_dark}}",
            &html_escape(&i18n::text_for(language, "web-theme-dark")),
        )
        .replace(
            "{{theme_system_tip}}",
            &html_escape(&i18n::text_for(language, "web-theme-system-tip")),
        )
        .replace(
            "{{theme_light_tip}}",
            &html_escape(&i18n::text_for(language, "web-theme-light-tip")),
        )
        .replace(
            "{{theme_dark_tip}}",
            &html_escape(&i18n::text_for(language, "web-theme-dark-tip")),
        )
        .replace("{{i18n}}", &html_escape(&web_i18n_json(language)))
}

fn html_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn pty_command_preserves_the_developer_environment() {
        let config = Config {
            child_args: vec!["--lang".into(), "en".into()],
            cc: None,
            std: None,
            timeout_secs: 10,
            resident: false,
            fallback_hint: None,
            language: Language::English,
            open_browser: false,
            workspace_root: std::env::temp_dir(),
        };
        let command = pty_command(std::path::Path::new("c-shell.exe"), &config);
        for name in [
            "PATH",
            "INCLUDE",
            "LIB",
            "LIBPATH",
            "ComSpec",
            "SystemRoot",
            "TEMP",
            "TMP",
        ] {
            assert_eq!(
                command.get_env(name),
                std::env::var_os(name).as_deref(),
                "{name} was changed before spawning the PTY child"
            );
        }
        assert_eq!(
            command.get_env("TERM"),
            Some(std::ffi::OsStr::new("xterm-256color"))
        );
    }

    #[test]
    fn generated_token_is_128_bit_lowercase_hex() {
        let token = random_token().unwrap();
        assert_eq!(token.len(), 32);
        assert!(
            token
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        );
    }

    #[test]
    fn accepts_only_bounded_resize_messages() {
        assert_eq!(parse_resize("resize:80:24"), Some((80, 24)));
        assert_eq!(parse_resize("resize:2:1"), Some((2, 1)));
        assert_eq!(parse_resize("resize:1:24"), None);
        assert_eq!(parse_resize("resize:80:0"), None);
        assert_eq!(parse_resize("resize:80:24:1"), None);
        assert_eq!(parse_resize("hello"), None);
    }
}
