//! The MCP server: Streamable HTTP on loopback, so Claude can use the mail cache while Shift runs. Off unless
//! `mcp.enabled` is on; every request needs the bearer token.

use crate::{State, db, settings};
use anyhow::Context;
use axum::extract::Request;
use axum::http::{StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock};
use rmcp::schemars::{self, JsonSchema};
use rmcp::transport::streamable_http_server::session::never::NeverSessionManager;
use rmcp::transport::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{ErrorData, ServerHandler, tool, tool_handler, tool_router};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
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

const DEFAULT_ROWS: u32 = 25;
const MAX_ROWS: u32 = 100;
const MAX_TEXT: usize = 20_000;

#[derive(Serialize)]
struct LabelOut {
    account: String,
    id: String,
    name: String,
    kind: String,
    unread: i64,
}

#[derive(Serialize)]
struct ThreadOut {
    account: String,
    id: String,
    subject: String,
    sender: String,
    snippet: String,
    date: String,
    count: i64,
    unread: bool,
    starred: bool,
    labels: Vec<String>,
}

#[derive(Serialize)]
struct MessageOut {
    id: String,
    from: String,
    to: String,
    cc: String,
    date: String,
    subject: String,
    message_id: String,
    text: String,
    attachments: Vec<String>,
    draft: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    draft_id: Option<String>,
}

#[derive(Deserialize, JsonSchema, Default)]
struct ListLabels {
    /// Email addresses of the accounts to read; all accounts in the unified view when left out.
    accounts: Option<Vec<String>>,
}

#[derive(Deserialize, JsonSchema, Default)]
struct ListThreads {
    /// A label id such as INBOX, STARRED or SENT, or a label's name. Defaults to INBOX.
    label: Option<String>,
    /// Email addresses of the accounts to read; all accounts in the unified view when left out.
    accounts: Option<Vec<String>>,
    /// How many rows to return: 25 by default, 100 at most.
    limit: Option<u32>,
    /// Only unread conversations.
    unread_only: Option<bool>,
}

#[derive(Deserialize, JsonSchema, Default)]
struct Search {
    /// Search text; with `remote` it is Gmail's search syntax.
    query: String,
    /// Email addresses of the accounts to search; all accounts in the unified view when left out.
    accounts: Option<Vec<String>>,
    /// How many rows to return: 25 by default, 100 at most.
    limit: Option<u32>,
    /// Ask Gmail instead of searching the local cache. IMAP accounts are always searched locally.
    remote: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
struct ReadThread {
    /// Email address of the account the thread belongs to.
    account: String,
    thread_id: String,
}

#[derive(Deserialize, JsonSchema)]
struct ThreadRef {
    /// Email address of the account the thread belongs to.
    account: String,
    thread_id: String,
}

#[derive(Deserialize, JsonSchema, Default)]
struct ModifyRequest {
    threads: Vec<ThreadRef>,
    /// Label ids or names to add.
    add_labels: Option<Vec<String>>,
    /// Label ids or names to remove.
    remove_labels: Option<Vec<String>>,
    /// Remove from the Inbox.
    archive: Option<bool>,
    /// `true` marks read, `false` marks unread.
    mark_read: Option<bool>,
    /// `true` stars, `false` unstars.
    star: Option<bool>,
    /// Move to Trash.
    trash: Option<bool>,
}

#[derive(Serialize)]
struct ModifyOut {
    account: String,
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

const SYSTEM_LABELS: [&str; 6] = ["INBOX", "UNREAD", "STARRED", "TRASH", "SPAM", "IMPORTANT"];

/// An id first, then a name ignoring case.
fn find_label<'a>(labels: &'a [db::LabelRow], wanted: &str) -> Option<&'a db::LabelRow> {
    labels
        .iter()
        .find(|l| l.id == wanted)
        .or_else(|| labels.iter().find(|l| l.name.eq_ignore_ascii_case(wanted)))
}

/// The label ids to add and to remove on one account.
fn label_changes(
    req: &ModifyRequest,
    user_labels: &[db::LabelRow],
) -> anyhow::Result<(Vec<String>, Vec<String>)> {
    if req.trash == Some(true) {
        if req.add_labels.is_some()
            || req.remove_labels.is_some()
            || req.archive.is_some()
            || req.mark_read.is_some()
            || req.star.is_some()
        {
            anyhow::bail!("trash can't be combined with other label changes or flags");
        }
        return Ok((vec!["TRASH".into()], vec!["INBOX".into(), "SPAM".into()]));
    }
    let resolve = |names: &Option<Vec<String>>| -> anyhow::Result<Vec<String>> {
        names
            .iter()
            .flatten()
            .map(|n| match find_label(user_labels, n) {
                Some(l) => Ok(l.id.clone()),
                None if SYSTEM_LABELS.contains(&n.as_str()) => Ok(n.clone()),
                None => anyhow::bail!("No label \"{n}\" on this account"),
            })
            .collect()
    };
    let mut add = resolve(&req.add_labels)?;
    let mut remove = resolve(&req.remove_labels)?;
    if req.archive == Some(true) {
        remove.push("INBOX".into());
    }
    match req.mark_read {
        Some(true) => remove.push("UNREAD".into()),
        Some(false) => add.push("UNREAD".into()),
        None => {}
    }
    match req.star {
        Some(true) => add.push("STARRED".into()),
        Some(false) => remove.push("STARRED".into()),
        None => {}
    }
    Ok((add, remove))
}

fn rfc3339(ms: i64) -> String {
    jiff::Timestamp::from_millisecond(ms).map_or_else(|_| ms.to_string(), |t| t.to_string())
}

/// The message as text, cut at `MAX_TEXT` characters.
fn message_text(m: &db::MessageRow) -> String {
    let mut text = match m.text.as_deref().filter(|t| !t.trim().is_empty()) {
        Some(t) => t.to_owned(),
        None => m
            .html
            .as_deref()
            .map(crate::otp::html_text)
            .unwrap_or_default(),
    };
    if let Some((cut, _)) = text.char_indices().nth(MAX_TEXT) {
        text.truncate(cut);
        text.push_str("\n[truncated]");
    }
    text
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

    #[tool(
        description = "Labels (mailboxes and the user's own labels) per account, with their unread counts. A label's `id` or `name` goes into `list_threads`."
    )]
    async fn list_labels(
        &self,
        Parameters(p): Parameters<ListLabels>,
    ) -> Result<CallToolResult, ErrorData> {
        let s = self.app.state::<State>();
        let mut out = Vec::new();
        for a in s.scope(p.accounts.as_deref()).map_err(tool_err)? {
            let labels = db::labels(&a.db()).map_err(tool_err)?;
            out.extend(labels.into_iter().map(|l| LabelOut {
                account: a.email.clone(),
                id: l.id,
                name: l.name,
                kind: l.kind,
                unread: l.unread,
            }));
        }
        json(&out)
    }

    #[tool(
        description = "Conversations in a mailbox or label, newest first, from the local cache. 25 rows by default, 100 at most."
    )]
    async fn list_threads(
        &self,
        Parameters(p): Parameters<ListThreads>,
    ) -> Result<CallToolResult, ErrorData> {
        let label = p.label.as_deref().unwrap_or("INBOX");
        let limit = p.limit.unwrap_or(DEFAULT_ROWS).min(MAX_ROWS);
        let unread_only = p.unread_only == Some(true);
        // Filtering unread happens after the fetch, so it has to look past the first `limit` rows.
        let fetch = if unread_only { 1000 } else { limit };
        let s = self.app.state::<State>();
        let known = std::cell::Cell::new(false);
        let rows = crate::merged_threads(&s, p.accounts.as_deref(), fetch, |c| {
            let labels = db::labels(c)?;
            let Some(found) = find_label(&labels, label) else {
                return Ok(Vec::new());
            };
            known.set(true);
            db::threads_up_to(c, Some(&found.id), fetch)
        })
        .map_err(tool_err)?;
        if !known.get() {
            return Err(tool_err(format!("No label \"{label}\" in these accounts")));
        }
        let rows = rows.into_iter().filter(|t| !unread_only || t.unread);
        json(&self.thread_rows(rows.take(limit as usize))?)
    }

    #[tool(
        description = "Search conversations. Searches the local cache by default; with `remote` Gmail accounts are searched by Gmail itself (its search syntax). 25 rows by default, 100 at most."
    )]
    async fn search(&self, Parameters(p): Parameters<Search>) -> Result<CallToolResult, ErrorData> {
        let s = self.app.state::<State>();
        let limit = p.limit.unwrap_or(DEFAULT_ROWS).min(MAX_ROWS) as usize;
        let scope = s.scope(p.accounts.as_deref()).map_err(tool_err)?;
        let (local, remote): (Vec<_>, Vec<_>) = if p.remote == Some(true) {
            scope
                .iter()
                .map(|a| a.email.clone())
                .partition(|e| s.account(e).is_ok_and(|a| a.imap.is_some()))
        } else {
            (scope.iter().map(|a| a.email.clone()).collect(), Vec::new())
        };
        let mut rows = Vec::new();
        if !local.is_empty() {
            rows.extend(
                crate::search_local(s.clone(), p.query.clone(), Some(local.clone()))
                    .map_err(|e| tool_err(e.0))?,
            );
        }
        if !remote.is_empty() {
            rows.extend(
                crate::search(s.clone(), self.app.clone(), p.query, Some(remote))
                    .await
                    .map_err(|e| tool_err(e.0))?,
            );
        }
        rows.sort_by_key(|t| std::cmp::Reverse(t.date));
        let mut result = json(&self.thread_rows(rows.into_iter().take(limit))?)?;
        if p.remote == Some(true) && !local.is_empty() {
            result
                .content
                .push(ContentBlock::text("IMAP accounts searched locally"));
        }
        Ok(result)
    }

    #[tool(
        description = "Change conversations: archive, add or remove labels (by id or name), mark read or unread, star, or move to Trash. Returns one result per account."
    )]
    async fn modify_threads(
        &self,
        Parameters(p): Parameters<ModifyRequest>,
    ) -> Result<CallToolResult, ErrorData> {
        let trash = p.trash == Some(true);
        let mut by_account: Vec<(&str, Vec<String>)> = Vec::new();
        for t in &p.threads {
            match by_account.iter_mut().find(|(a, _)| *a == t.account) {
                Some((_, ids)) => ids.push(t.thread_id.clone()),
                None => by_account.push((&t.account, vec![t.thread_id.clone()])),
            }
        }
        let mut out = Vec::new();
        for (account, ids) in by_account {
            let done = self.modify_account(&p, account, ids, trash).await;
            out.push(ModifyOut {
                account: account.to_string(),
                ok: done.is_ok(),
                error: done.err().map(|e| e.to_string()),
            });
        }
        json(&out)
    }

    #[tool(
        description = "A conversation's messages as plain text (each cut at 20,000 characters), with attachment names and whether a message is a draft (`draft_id` then identifies it)."
    )]
    async fn read_thread(
        &self,
        Parameters(p): Parameters<ReadThread>,
    ) -> Result<CallToolResult, ErrorData> {
        let messages = crate::thread(
            self.app.state::<State>(),
            p.account.clone(),
            p.thread_id.clone(),
        )
        .await
        .map_err(|e| tool_err(e.0))?;
        let draft = if messages.iter().any(|m| m.draft) {
            crate::find_draft(
                self.app.state::<State>(),
                p.account.clone(),
                p.thread_id.clone(),
            )
            .await
            .map_err(|e| tool_err(e.0))?
        } else {
            None
        };
        let messages: Vec<MessageOut> = messages
            .iter()
            .map(|m| MessageOut {
                id: m.id.clone(),
                from: m.sender.clone(),
                to: m.recipients.clone(),
                cc: m.cc.clone(),
                date: rfc3339(m.date),
                subject: m.subject.clone(),
                message_id: m.message_id.clone(),
                text: message_text(m),
                attachments: m.attachments.iter().map(|a| a.filename.clone()).collect(),
                draft: m.draft,
                draft_id: draft
                    .as_ref()
                    .filter(|d| m.draft && d.1 == m.id)
                    .map(|d| d.0.clone()),
            })
            .collect();
        json(&serde_json::json!({
            "account": p.account,
            "thread_id": p.thread_id,
            "messages": messages,
        }))
    }
}

impl<R: Runtime> Shift<R> {
    async fn modify_account(
        &self,
        p: &ModifyRequest,
        account: &str,
        ids: Vec<String>,
        trash: bool,
    ) -> anyhow::Result<()> {
        let s = self.app.state::<State>();
        let labels = db::labels(&s.account(account)?.db())?;
        let (add, remove) = label_changes(p, &labels)?;
        if add.is_empty() && remove.is_empty() && !trash {
            anyhow::bail!("Nothing to change");
        }
        crate::modify_many(
            self.app.clone(),
            s,
            account.to_string(),
            ids,
            add,
            remove,
            trash,
        )
        .await
        .map_err(|e| anyhow::anyhow!(e.0))
    }

    /// Rows for the client, with each thread's label ids turned into that account's label names.
    fn thread_rows(
        &self,
        rows: impl Iterator<Item = db::ThreadRow>,
    ) -> Result<Vec<ThreadOut>, ErrorData> {
        let s = self.app.state::<State>();
        let mut names: HashMap<String, HashMap<String, String>> = HashMap::new();
        let mut out = Vec::new();
        for t in rows {
            if !names.contains_key(&t.account) {
                let labels =
                    db::labels(&s.account(&t.account).map_err(tool_err)?.db()).map_err(tool_err)?;
                names.insert(
                    t.account.clone(),
                    labels.into_iter().map(|l| (l.id, l.name)).collect(),
                );
            }
            let known = &names[&t.account];
            out.push(ThreadOut {
                labels: t
                    .labels
                    .split_whitespace()
                    .map(|id| known.get(id).map_or(id, String::as_str).to_owned())
                    .collect(),
                account: t.account,
                id: t.id,
                subject: t.subject,
                sender: t.sender,
                snippet: t.snippet,
                date: rfc3339(t.date),
                count: t.count,
                unread: t.unread,
                starred: t.starred,
            });
        }
        Ok(out)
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
    use crate::{db, demo};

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

    fn shift() -> (
        tauri::App<tauri::test::MockRuntime>,
        Shift<tauri::test::MockRuntime>,
    ) {
        let app = test_app();
        let shift = Shift {
            app: app.handle().clone(),
        };
        (app, shift)
    }

    fn rows(r: Result<CallToolResult, ErrorData>) -> Vec<serde_json::Value> {
        let reply = serde_json::to_value(r.unwrap()).unwrap();
        serde_json::from_str(reply["content"][0]["text"].as_str().unwrap()).unwrap()
    }

    #[tokio::test]
    async fn lists_inbox_newest_first_with_a_default_cap() {
        let (_app, shift) = shift();
        let all = rows(shift.list_threads(Parameters(ListThreads::default())).await);
        assert_eq!(all.len(), 21);
        assert!(all.len() <= 25);
        let dates: Vec<&str> = all.iter().map(|t| t["date"].as_str().unwrap()).collect();
        assert!(dates.windows(2).all(|w| w[0] >= w[1]));
        let capped = rows(
            shift
                .list_threads(Parameters(ListThreads {
                    limit: Some(500),
                    ..Default::default()
                }))
                .await,
        );
        assert!(capped.len() <= 100);
    }

    #[tokio::test]
    async fn search_finds_local_mail() {
        let (_app, shift) = shift();
        let found = rows(
            shift
                .search(Parameters(Search {
                    query: "wireframes".into(),
                    ..Default::default()
                }))
                .await,
        );
        assert_eq!(found.len(), 1);
        assert_eq!(found[0]["account"], demo::EMAIL);
    }

    #[tokio::test]
    async fn reads_a_thread_as_text() {
        let (_app, shift) = shift();
        let thread = read(&shift, "t06").await;
        let text = thread["messages"][0]["text"].as_str().unwrap();
        assert!(text.contains("Weekly Render"));
        assert!(!text.contains('<'));
    }

    async fn read(shift: &Shift<tauri::test::MockRuntime>, id: &str) -> serde_json::Value {
        let reply = shift
            .read_thread(Parameters(ReadThread {
                account: demo::EMAIL.into(),
                thread_id: id.into(),
            }))
            .await
            .unwrap();
        let reply = serde_json::to_value(reply).unwrap();
        serde_json::from_str(reply["content"][0]["text"].as_str().unwrap()).unwrap()
    }

    #[test]
    fn long_text_is_truncated() {
        let app = test_app();
        let account = app.state::<State>().account(demo::EMAIL).unwrap();
        let mut m = db::messages(&account.db(), "t06").unwrap().remove(0);
        m.text = Some("a".repeat(30_000));
        let out = message_text(&m);
        assert_eq!(out.chars().count(), 20_000 + "\n[truncated]".len());
        assert!(out.ends_with("\n[truncated]"));
    }

    #[tokio::test]
    async fn drafts_carry_their_id() {
        let (_app, shift) = shift();
        let thread = read(&shift, "t17").await;
        let m = &thread["messages"][0];
        assert_eq!(m["draft"], true);
        assert_eq!(m["draft_id"], "t17");
    }

    #[tokio::test]
    async fn unknown_account_is_a_clear_error() {
        let (_app, shift) = shift();
        let err = shift
            .read_thread(Parameters(ReadThread {
                account: "nobody@x.test".into(),
                thread_id: "t06".into(),
            }))
            .await
            .unwrap_err();
        assert!(err.message.contains("nobody@x.test"));
    }

    async fn inbox_with(
        shift: &Shift<tauri::test::MockRuntime>,
        label: &str,
    ) -> Vec<serde_json::Value> {
        rows(
            shift
                .list_threads(Parameters(ListThreads {
                    label: Some(label.into()),
                    ..Default::default()
                }))
                .await,
        )
    }

    #[tokio::test]
    async fn a_user_label_works_by_id_and_by_name() {
        let (_app, shift) = shift();
        let by_id = inbox_with(&shift, "Label_clients").await;
        assert!(!by_id.is_empty());
        assert_eq!(inbox_with(&shift, "clients").await.len(), by_id.len());
    }

    #[tokio::test]
    async fn an_all_caps_label_name_is_found() {
        let (app, shift) = shift();
        let account = app.state::<State>().account(demo::EMAIL).unwrap();
        {
            let c = account.db();
            c.execute(
                "INSERT INTO labels (id, name, kind) VALUES ('Label_vip', 'VIP', 'user')",
                [],
            )
            .unwrap();
            c.execute(
                "INSERT INTO thread_labels (thread_id, label_id) VALUES ('t06', 'Label_vip')",
                [],
            )
            .unwrap();
        }
        let found = inbox_with(&shift, "VIP").await;
        assert_eq!(found.len(), 1);
        assert_eq!(found[0]["id"], "t06");
    }

    #[tokio::test]
    async fn an_unknown_label_is_an_error() {
        let (_app, shift) = shift();
        let err = shift
            .list_threads(Parameters(ListThreads {
                label: Some("Nonesuch".into()),
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert!(err.message.contains("Nonesuch"));
    }

    fn flags(archive: bool, mark_read: bool, star: bool) -> ModifyRequest {
        ModifyRequest {
            archive: Some(archive),
            mark_read: Some(mark_read),
            star: Some(star),
            ..Default::default()
        }
    }

    #[test]
    fn label_changes_map_the_flags() {
        let (add, remove) = label_changes(&flags(true, true, true), &[]).unwrap();
        assert_eq!(add, ["STARRED"]);
        assert_eq!(remove, ["INBOX", "UNREAD"]);
    }

    #[test]
    fn unknown_label_name_is_refused() {
        let req = ModifyRequest {
            add_labels: Some(vec!["Nope".into()]),
            ..Default::default()
        };
        let err = label_changes(&req, &[]).unwrap_err();
        assert!(err.to_string().contains("Nope"));
    }

    #[tokio::test]
    async fn archives_on_each_account() {
        let (app, shift) = shift();
        let s = app.state::<State>();
        let mut refs = Vec::new();
        for email in [demo::EMAIL, demo::WORK_EMAIL] {
            let a = s.account(email).unwrap();
            let t = db::threads(&a.db(), Some("INBOX")).unwrap();
            refs.push(ThreadRef {
                account: email.into(),
                thread_id: t[0].id.clone(),
            });
        }
        let ids: Vec<_> = refs.iter().map(|r| r.thread_id.clone()).collect();
        let out = rows(
            shift
                .modify_threads(Parameters(ModifyRequest {
                    threads: refs,
                    archive: Some(true),
                    ..Default::default()
                }))
                .await,
        );
        assert!(out.iter().all(|r| r["ok"] == true), "{out:?}");
        for (r, id) in out.iter().zip(&ids) {
            let a = s.account(r["account"].as_str().unwrap()).unwrap();
            assert!(
                !db::threads(&a.db(), Some("INBOX"))
                    .unwrap()
                    .iter()
                    .any(|t| &t.id == id)
            );
        }
    }

    #[tokio::test]
    async fn trash_moves_the_thread_to_trash() {
        let (app, shift) = shift();
        let a = app.state::<State>().account(demo::EMAIL).unwrap();
        let id = db::threads(&a.db(), Some("INBOX")).unwrap()[0].id.clone();
        let out = rows(
            shift
                .modify_threads(Parameters(ModifyRequest {
                    threads: vec![ThreadRef {
                        account: demo::EMAIL.into(),
                        thread_id: id.clone(),
                    }],
                    trash: Some(true),
                    ..Default::default()
                }))
                .await,
        );
        assert_eq!(out[0]["ok"], true, "{out:?}");
        let c = a.db();
        let has = |l: &str| db::threads(&c, Some(l)).unwrap().iter().any(|t| t.id == id);
        assert!(has("TRASH") && !has("INBOX"));
    }

    #[test]
    fn trash_with_other_changes_is_refused() {
        let req = ModifyRequest {
            trash: Some(true),
            add_labels: Some(vec!["STARRED".into()]),
            ..Default::default()
        };
        assert!(label_changes(&req, &[]).is_err());
    }
}
