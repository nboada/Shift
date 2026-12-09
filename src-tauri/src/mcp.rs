//! The MCP server: Streamable HTTP on loopback, so Claude can use the mail cache while Shift runs. Off unless
//! `mcp.enabled` is on; every request needs the bearer token.

use crate::{State, settings};
use anyhow::Context;
use axum::extract::Request;
use axum::http::{StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use rmcp::model::{CallToolResult, ContentBlock};
use rmcp::transport::streamable_http_server::session::never::NeverSessionManager;
use rmcp::transport::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{ErrorData, ServerHandler, tool, tool_handler, tool_router};
use serde::Serialize;
use std::sync::{Arc, Mutex, RwLock};
use tauri::{AppHandle, Manager, Runtime};

pub(crate) const PORT: u16 = 7431;
pub(crate) const DEMO_PORT: u16 = 7432;
const KEYCHAIN_USER: &str = "mcp-token";

#[derive(Default)]
pub(crate) struct Server {
    running: tokio::sync::Mutex<Option<Running>>,
    token: Arc<RwLock<String>>,
    last_error: Mutex<Option<String>>,
}

struct Running {
    port: u16,
    stop: tokio::sync::oneshot::Sender<()>,
    task: tauri::async_runtime::JoinHandle<()>,
}

impl Server {
    pub(crate) fn current_token(&self) -> String {
        self.token
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn set_token(&self, token: String) {
        *self
            .token
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = token;
    }

    fn set_error(&self, error: Option<String>) {
        *self
            .last_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = error;
    }

    /// The saved token, or a new one the first time. The demo keeps its token in memory only.
    fn token(&self, demo: bool) -> anyhow::Result<String> {
        let current = self.current_token();
        if !current.is_empty() {
            return Ok(current);
        }
        let token = if demo {
            new_token()?
        } else {
            match crate::cloud::get_secret(crate::auth::KEYCHAIN_SERVICE, KEYCHAIN_USER) {
                Ok(saved) => saved,
                // Only a missing item gets a new token: replacing one that's merely unreadable (a locked Keychain)
                // would break the client config that holds it.
                Err(e) if matches!(e.downcast_ref(), Some(keyring_core::Error::NoEntry)) => {
                    let token = new_token()?;
                    crate::cloud::set_secret(crate::auth::KEYCHAIN_SERVICE, KEYCHAIN_USER, &token)?;
                    token
                }
                Err(e) => return Err(e.context("Couldn't read the MCP token from the Keychain")),
            }
        };
        self.set_token(token.clone());
        Ok(token)
    }
}

fn new_token() -> anyhow::Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|e| anyhow::anyhow!("no randomness for the token: {e}"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn port(demo: bool) -> u16 {
    if demo { DEMO_PORT } else { PORT }
}

fn enabled(s: &State) -> bool {
    settings::load(&s.dir)["mcp"]["enabled"].as_bool() == Some(true)
}

/// Starts or stops the server to match `mcp.enabled`.
pub(crate) fn apply<R: Runtime>(app: &AppHandle<R>) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let port = port(app.state::<State>().demo);
        if let Err(e) = reconcile(&app, port).await {
            eprintln!("MCP server: {e:#}");
        }
    });
}

/// The setting is read under the lock, so of several quick saves the last one decides.
async fn reconcile<R: Runtime>(app: &AppHandle<R>, port: u16) -> anyhow::Result<()> {
    let server = app.state::<Server>();
    let mut running = server.running.lock().await;
    if enabled(&app.state::<State>()) {
        start_locked(app, &server, &mut running, port)?;
    } else {
        stop_locked(&server, &mut running).await;
    }
    Ok(())
}

/// Binds `127.0.0.1:port` (0 picks a free one) and serves in the background; returns the bound port. Already running
/// is a no-op.
#[cfg(test)]
pub(crate) async fn start_on<R: Runtime>(app: &AppHandle<R>, port: u16) -> anyhow::Result<u16> {
    let server = app.state::<Server>();
    let mut running = server.running.lock().await;
    start_locked(app, &server, &mut running, port)
}

fn start_locked<R: Runtime>(
    app: &AppHandle<R>,
    server: &Server,
    running: &mut Option<Running>,
    port: u16,
) -> anyhow::Result<u16> {
    if let Some(run) = running.as_ref() {
        return Ok(run.port);
    }
    let started = serve(app, server, app.state::<State>().demo, port);
    server.set_error(started.as_ref().err().map(ToString::to_string));
    let run = started?;
    let bound = run.port;
    *running = Some(run);
    Ok(bound)
}

fn serve<R: Runtime>(
    app: &AppHandle<R>,
    server: &Server,
    demo: bool,
    port: u16,
) -> anyhow::Result<Running> {
    server.token(demo)?;
    let listener = std::net::TcpListener::bind(("127.0.0.1", port))
        .with_context(|| format!("Port {port} is in use by another app"))?;
    listener.set_nonblocking(true)?;
    let bound = listener.local_addr()?.port();
    let config = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(false)
        .with_json_response(true);
    let sessions_end = config.cancellation_token.clone();
    let handler = app.clone();
    let mcp = StreamableHttpService::new(
        move || {
            Ok(Shift {
                app: handler.clone(),
            })
        },
        Arc::new(NeverSessionManager::default()),
        config,
    );
    let token = server.token.clone();
    let router = axum::Router::new()
        .route_service("/mcp", mcp)
        .layer(axum::middleware::from_fn(
            move |req: Request, next: Next| {
                let token = token.clone();
                async move { guard(&token, bound, req, next).await }
            },
        ));
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let task = tauri::async_runtime::spawn(async move {
        let served = match tokio::net::TcpListener::from_std(listener) {
            Ok(listener) => axum::serve(listener, router)
                .with_graceful_shutdown(async move {
                    let _ = stopped.await;
                    sessions_end.cancel();
                })
                .await
                .map_err(anyhow::Error::from),
            Err(e) => Err(e.into()),
        };
        if let Err(e) = served {
            eprintln!("MCP server stopped: {e:#}");
        }
    });
    Ok(Running {
        port: bound,
        stop,
        task,
    })
}

/// Refuses anything but a local client with the token: a page in a browser sends `Origin`, and a DNS-rebinding
/// page reaches loopback under a foreign `Host`.
async fn guard(token: &RwLock<String>, port: u16, req: Request, next: Next) -> Response {
    let headers = req.headers();
    let host_ok = headers
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .is_some_and(|h| h == format!("127.0.0.1:{port}") || h == format!("localhost:{port}"));
    if !host_ok || headers.contains_key(header::ORIGIN) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let given = headers
        .get(header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok())
        .and_then(|h| h.strip_prefix("Bearer "))
        .unwrap_or_default();
    let expected = token
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    if expected.is_empty() || !same(given.as_bytes(), expected.as_bytes()) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    next.run(req).await
}

/// Constant-time comparison, so response timing doesn't reveal how much of a guessed token matched.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Stops the server and waits for the port to close. A no-op when it isn't running.
#[cfg(test)]
pub(crate) async fn stop<R: Runtime>(app: &AppHandle<R>) {
    let server = app.state::<Server>();
    let mut running = server.running.lock().await;
    stop_locked(&server, &mut running).await;
}

async fn stop_locked(server: &Server, running: &mut Option<Running>) {
    server.set_error(None);
    if let Some(run) = running.take() {
        let _ = run.stop.send(());
        let _ = run.task.await;
    }
}

/// A new token, which replaces the old one at once, for a running server too.
pub(crate) fn regenerate_token<R: Runtime>(app: &AppHandle<R>) -> anyhow::Result<String> {
    let token = new_token()?;
    if !app.state::<State>().demo {
        crate::cloud::set_secret(crate::auth::KEYCHAIN_SERVICE, KEYCHAIN_USER, &token)?;
    }
    app.state::<Server>().set_token(token.clone());
    Ok(token)
}

#[derive(Serialize)]
pub(crate) struct McpStatus {
    enabled: bool,
    port: u16,
    token: String,
    error: Option<String>,
}

#[tauri::command(async)]
pub(crate) fn mcp_status(
    s: tauri::State<State>,
    server: tauri::State<Server>,
) -> crate::R<McpStatus> {
    let enabled = enabled(&s);
    Ok(McpStatus {
        enabled,
        port: port(s.demo),
        token: if enabled {
            server.token(s.demo)?
        } else {
            server.current_token()
        },
        error: server
            .last_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone(),
    })
}

#[tauri::command]
pub(crate) fn mcp_regenerate_token(app: AppHandle) -> crate::R<String> {
    Ok(regenerate_token(&app)?)
}

/// Every tool failure goes back to the client as an error carrying the message.
fn tool_err(e: impl std::fmt::Display) -> ErrorData {
    ErrorData::invalid_params(e.to_string(), None)
}

fn json(value: &impl Serialize) -> Result<CallToolResult, ErrorData> {
    let text = serde_json::to_string(value).map_err(tool_err)?;
    Ok(CallToolResult::success(vec![ContentBlock::text(text)]))
}

#[derive(Clone)]
pub(crate) struct Shift<R: Runtime> {
    app: AppHandle<R>,
}

#[derive(Serialize)]
struct AccountRow {
    email: String,
    kind: &'static str,
    unified: bool,
}

#[tool_router]
impl<R: Runtime> Shift<R> {
    #[tool(
        description = "The accounts in Shift: each email address, whether it's Gmail or IMAP, and whether it's in the unified view (what a tool reads when its `accounts` is left out)."
    )]
    async fn list_accounts(&self) -> Result<CallToolResult, ErrorData> {
        let s = self.app.state::<State>();
        let prefs = settings::load(&s.dir);
        let status = crate::status(s);
        let rows: Vec<AccountRow> = status
            .accounts
            .into_iter()
            .map(|email| AccountRow {
                kind: if status.imap.contains(&email) {
                    "imap"
                } else {
                    "gmail"
                },
                unified: prefs["accounts"][&email]["unified"].as_bool() != Some(false),
                email,
            })
            .collect();
        json(&rows)
    }
}

#[tool_handler(
    name = "shift",
    instructions = "Shift's mail across every account it manages, read from its local cache. Rows carry their `account`: pass that `account` back on every write. A send doesn't go out at once: it is scheduled a few seconds ahead, and until then it can be cancelled in Shift's Scheduled list."
)]
impl<R: Runtime> ServerHandler for Shift<R> {}

/// A mock app on the demo accounts, for driving the server and its tools in tests.
#[cfg(test)]
pub(crate) fn test_app() -> tauri::App<tauri::test::MockRuntime> {
    use std::sync::atomic::{AtomicU32, Ordering};
    static N: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "shift-mcp-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let app = tauri::test::mock_builder()
        .build(tauri::test::mock_context(tauri::test::noop_assets()))
        .unwrap();
    app.manage(State {
        accounts: Mutex::new(crate::demo_accounts().unwrap()),
        http: reqwest::Client::new(),
        ai_http: reqwest::Client::new(),
        demo: true,
        dir,
        broken: Vec::new(),
        opened: Mutex::default(),
    });
    app.manage(Server::default());
    app
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::demo;

    const INITIALIZE: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}"#;

    async fn post(
        port: u16,
        token: Option<&str>,
        extra: &[(&str, &str)],
        body: &str,
    ) -> reqwest::Response {
        let mut req = reqwest::Client::new()
            .post(format!("http://127.0.0.1:{port}/mcp"))
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .body(body.to_owned());
        if let Some(token) = token {
            req = req.bearer_auth(token);
        }
        for (k, v) in extra {
            req = req.header(*k, *v);
        }
        req.send().await.unwrap()
    }

    async fn running() -> (tauri::App<tauri::test::MockRuntime>, u16, String) {
        let app = test_app();
        let port = start_on(app.handle(), 0).await.unwrap();
        let token = app.state::<Server>().current_token();
        (app, port, token)
    }

    #[tokio::test]
    async fn refuses_requests_without_the_token() {
        let (_app, port, _) = running().await;
        assert_eq!(post(port, None, &[], INITIALIZE).await.status(), 401);
        assert_eq!(
            post(port, Some("wrong"), &[], INITIALIZE).await.status(),
            401
        );
    }

    #[tokio::test]
    async fn refuses_browser_origins_and_foreign_hosts() {
        let (_app, port, token) = running().await;
        let origin = post(
            port,
            Some(&token),
            &[("origin", "http://evil.test")],
            INITIALIZE,
        )
        .await;
        assert_eq!(origin.status(), 403);
        let host = post(port, Some(&token), &[("host", "evil.test")], INITIALIZE).await;
        assert_eq!(host.status(), 403);
    }

    #[tokio::test]
    async fn lists_the_demo_accounts() {
        let (_app, port, token) = running().await;
        assert_eq!(
            post(port, Some(&token), &[], INITIALIZE).await.status(),
            200
        );
        let call = r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"list_accounts","arguments":{}}}"#;
        let reply: serde_json::Value = post(port, Some(&token), &[], call)
            .await
            .json()
            .await
            .unwrap();
        let text = reply["result"]["content"][0]["text"].as_str().unwrap();
        let accounts: Vec<serde_json::Value> = serde_json::from_str(text).unwrap();
        for email in [demo::EMAIL, demo::WORK_EMAIL] {
            let a = accounts.iter().find(|a| a["email"] == email).unwrap();
            assert_eq!(a["kind"], "gmail");
            assert_eq!(a["unified"], true);
        }
    }

    #[tokio::test]
    async fn regenerated_token_replaces_the_old_one() {
        let (app, port, old) = running().await;
        let new = regenerate_token(app.handle()).unwrap();
        assert_eq!(post(port, Some(&old), &[], INITIALIZE).await.status(), 401);
        assert_eq!(post(port, Some(&new), &[], INITIALIZE).await.status(), 200);
    }

    #[tokio::test]
    async fn turning_it_off_after_on_closes_the_port() {
        let app = test_app();
        let dir = app.state::<State>().dir.clone();
        settings::save(&dir, &serde_json::json!({ "mcp": { "enabled": true } })).unwrap();
        reconcile(app.handle(), 0).await.unwrap();
        let port = start_on(app.handle(), 0).await.unwrap();
        settings::save(&dir, &serde_json::json!({ "mcp": { "enabled": false } })).unwrap();
        reconcile(app.handle(), 0).await.unwrap();
        assert!(app.state::<Server>().running.lock().await.is_none());
        assert!(
            tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn stopping_closes_the_port() {
        let (app, port, _) = running().await;
        stop(app.handle()).await;
        assert!(
            tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .is_err()
        );
    }
}
