mod ai;
mod auth;
mod cloud;
mod db;
mod demo;
#[cfg(test)]
mod fake_gmail;
mod gmail;
mod imap;
mod invite;
mod mcp;
mod otp;
mod sender;
mod settings;
mod unsubscribe;
mod updates;

use base64::{Engine, engine::general_purpose::STANDARD};
use futures::StreamExt;
use gmail::Gmail;
use mail_builder::{
    MessageBuilder, headers::address::Address, headers::content_type::ContentType,
    headers::message_id::MessageId, mime::MimePart,
};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::{AppHandle, Emitter, Listener, Manager};

/// One signed-in account: its own local mail database, access token and sync lock.
struct Account {
    email: String,
    /// Server settings for an IMAP account; `None` for Google accounts.
    imap: Option<imap::Config>,
    db: Mutex<Connection>,
    token: tokio::sync::Mutex<Option<auth::Token>>,
    syncing: tokio::sync::Mutex<()>,
    paging: tokio::sync::Mutex<()>,
    /// Held while due scheduled emails go out, so overlapping syncs can't send the same one twice.
    sending: tokio::sync::Mutex<()>,
    /// Serializes draft changes and local claims with schedule changes across the Worker round trip.
    drafts: tokio::sync::Mutex<()>,
    /// Held while auto-label runs, which happens beside the sync rather than inside it.
    labeling: tokio::sync::Mutex<()>,
    /// Label changes reach Gmail one at a time, in the order they were made (tokio's lock is first come, first
    /// served), so an Undo can't overtake the delete it undoes.
    changes: tokio::sync::Mutex<()>,
}

impl Account {
    fn new(email: String, conn: Connection) -> Arc<Self> {
        let imap = db::get_meta(&conn, "imap")
            .ok()
            .flatten()
            .and_then(|j| serde_json::from_str(&j).ok());
        Arc::new(Self {
            email,
            imap,
            db: Mutex::new(conn),
            token: Default::default(),
            syncing: Default::default(),
            paging: Default::default(),
            sending: Default::default(),
            drafts: Default::default(),
            labeling: Default::default(),
            changes: Default::default(),
        })
    }

    fn cache_path(&self) -> anyhow::Result<PathBuf> {
        self.db()
            .path()
            .filter(|p| !p.is_empty())
            .map(PathBuf::from)
            .ok_or_else(|| anyhow::anyhow!("This account has no on-disk cache"))
    }

    fn db(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.db
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    async fn access_token(&self, http: &reqwest::Client) -> anyhow::Result<String> {
        if self.imap.is_some() {
            anyhow::bail!("This isn't available for {} yet", self.email);
        }
        let mut t = self.token.lock().await;
        if let Some(fresh) = t
            .as_ref()
            .filter(|t| t.expires > std::time::SystemTime::now())
        {
            return Ok(fresh.access.clone());
        }
        Ok(t.insert(auth::refresh(http, &self.email).await?)
            .access
            .clone())
    }

    /// Drops the cached access token, so the next call refreshes it (after Gmail answered 401).
    async fn forget_token(&self) {
        *self.token.lock().await = None;
    }
}

struct State {
    /// In the order they were added; the first is the default for new emails.
    accounts: Mutex<Vec<Arc<Account>>>,
    http: reqwest::Client,
    /// For AI providers: a model can think for a while before the first byte of its answer arrives.
    ai_http: reqwest::Client,
    /// Offline demo mailbox: no network, actions only touch the local cache.
    demo: bool,
    /// App data directory (accounts/, settings.json).
    dir: PathBuf,
    /// Account databases that couldn't be opened at launch (see `load_accounts`).
    broken: Vec<String>,
    /// Attachments saved to Downloads this session, by (account, message, index), with their quarantine flag, so
    /// opening one again reuses the file instead of saving another copy.
    opened: Mutex<std::collections::HashMap<AttachmentKey, (PathBuf, bool)>>,
}

/// (account, message id, attachment index).
type AttachmentKey = (String, String, i64);

impl State {
    fn all(&self) -> Vec<Arc<Account>> {
        self.accounts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn account(&self, email: &str) -> anyhow::Result<Arc<Account>> {
        self.all()
            .into_iter()
            .find(|a| a.email.eq_ignore_ascii_case(email))
            .ok_or_else(|| anyhow::anyhow!("{email} isn't signed in"))
    }
    /// The chosen accounts, or the unified view when none are given: every account except those switched off
    /// under Settings → Accounts → "Show in unified inbox".
    fn scope(&self, emails: Option<&[String]>) -> anyhow::Result<Vec<Arc<Account>>> {
        match emails {
            Some(list) if !list.is_empty() => list.iter().map(|e| self.account(e)).collect(),
            _ => {
                let prefs = settings::load(&self.dir);
                Ok(self
                    .all()
                    .into_iter()
                    .filter(|a| prefs["accounts"][&a.email]["unified"].as_bool() != Some(false))
                    .collect())
            }
        }
    }
}

#[derive(Debug)]
struct Error(anyhow::Error);
impl<E: Into<anyhow::Error>> From<E> for Error {
    fn from(e: E) -> Self {
        Self(e.into())
    }
}
impl Serialize for Error {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&format!("{:#}", self.0))
    }
}
type R<T> = Result<T, Error>;

const CHANGED: &str = "mail-changed";
/// Asks for a sync from code generic over the runtime, which can't call `sync` itself.
const SYNC_REQUESTED: &str = "sync-requested";

/// The prefix keeps new cache names separate from the legacy address-based names.
fn db_path(dir: &Path, email: &str) -> PathBuf {
    use sha2::{Digest, Sha256};
    let email = email.to_lowercase();
    let digest = Sha256::digest(email.as_bytes());
    let key: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    // The readable part names the account when its file is damaged; the hash keeps similar addresses apart.
    let safe: String = email
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "@.-".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect();
    dir.join("accounts").join(format!("{safe}~{key}.sqlite3"))
}

/// Where an account that isn't loaded gets its cache. An older address-named file that didn't open at launch (busy or
/// unreadable, not damaged) is reused rather than shadowed by a new file, which would load as a second copy next time.
fn new_account_path(dir: &Path, email: &str) -> anyhow::Result<PathBuf> {
    use anyhow::Context;
    let legacy_name: String = email
        .to_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "@._-".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect();
    let legacy = dir.join("accounts").join(format!("{legacy_name}.sqlite3"));
    if !legacy.exists() {
        return Ok(db_path(dir, email));
    }
    let owner = db::open(&legacy)
        .and_then(|c| db::get_meta(&c, "email"))
        .with_context(|| format!("Shift couldn't open the mail it already keeps for {email}. Quit Shift and try again"))?;
    Ok(match owner {
        Some(owner) if !owner.eq_ignore_ascii_case(email) => db_path(dir, email),
        _ => legacy,
    })
}

fn storage_dir(dir: PathBuf, demo: bool) -> anyhow::Result<PathBuf> {
    let dir = if demo {
        dir.with_added_extension("demo")
    } else {
        let old = dir.with_file_name("com.nicboada.mail");
        if !dir.exists() && old.is_dir() {
            std::fs::rename(old, &dir)?;
        }
        dir
    };
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// Opens every account database in accounts/, oldest first. Files without an account email are skipped. One that
/// can't be opened is renamed `.broken` (kept, not deleted) and named in the second list, so the other accounts
/// still open; signing in again downloads that account's mail afresh.
fn load_accounts(dir: &Path) -> anyhow::Result<(Vec<Arc<Account>>, Vec<String>)> {
    let mut found = Vec::new();
    let mut broken = Vec::new();
    for entry in std::fs::read_dir(dir.join("accounts"))? {
        let path = entry?.path();
        if path.extension().is_some_and(|e| e == "sqlite3") {
            let added = std::fs::metadata(&path).and_then(|m| m.created()).ok();
            let opened = db::open(&path).and_then(|conn| Ok((db::get_meta(&conn, "email")?, conn)));
            match opened {
                Ok((Some(email), conn)) => found.push((added, Account::new(email, conn))),
                Ok((None, _)) => {}
                Err(e) => {
                    eprintln!("Couldn't open {}: {e:#}", path.display());
                    // Only a damaged file is moved aside (a busy or unreadable one may open next time), under a
                    // name of its own so an earlier one isn't replaced.
                    if db::is_corrupt(&e) {
                        let secs = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map_or(0, |d| d.as_secs());
                        for suffix in ["", "-wal", "-shm"] {
                            let from = format!("{}{suffix}", path.display());
                            if Path::new(&from).exists()
                                && let Err(e) =
                                    std::fs::rename(&from, format!("{from}.broken-{secs}"))
                            {
                                eprintln!("Couldn't set {from} aside: {e}");
                            }
                        }
                    }
                    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
                    broken.push(stem.split('~').next().unwrap_or_default().to_owned());
                }
            }
        }
    }
    found.sort_by_key(|(added, _)| *added);
    Ok((found.into_iter().map(|(_, a)| a).collect(), broken))
}

/// The single-account version kept one mail.sqlite3 and one Keychain token; move both to the per-account layout.
fn migrate_single_account(dir: &Path) -> anyhow::Result<()> {
    let old = dir.join("mail.sqlite3");
    if !old.exists() {
        return Ok(());
    }
    let email = db::get_meta(&db::open(&old)?, "email")?;
    match email {
        Some(email) => {
            let new = db_path(dir, &email);
            if new.exists() {
                anyhow::bail!("An account cache already exists for {email}");
            }
            for suffix in ["", "-wal", "-shm"] {
                let from = PathBuf::from(format!("{}{suffix}", old.display()));
                if from.exists() {
                    std::fs::rename(&from, format!("{}{suffix}", new.display()))?;
                }
            }
            auth::migrate_legacy(&email);
        }
        None => std::fs::remove_file(&old)?,
    }
    Ok(())
}

/// Fetches every thread, then reports the first failure so the caller doesn't advance the history cursor past it.
async fn fetch_threads<R: tauri::Runtime>(
    app: &AppHandle<R>,
    a: &Account,
    g: &Gmail<'_>,
    ids: Vec<String>,
) -> anyhow::Result<()> {
    // Threads whose bodies are already cached stay full, so an opened message never drops back to a snippet.
    let jobs: Vec<(String, bool)> = ids
        .into_iter()
        .map(|id| {
            let full = db::is_full(&a.db(), &id);
            (id, full)
        })
        .collect();
    fetch(app, a, g, jobs, false)
        .await
        .into_iter()
        .next()
        .map_or(Ok(()), |(_, e)| Err(e))
}

/// Fetches bodies for the newest inbox threads so opening them doesn't wait on the network, within `budget` units.
async fn prefetch_bodies(
    app: &AppHandle,
    a: &Account,
    g: &Gmail<'_>,
    budget: i64,
) -> anyhow::Result<()> {
    let ids = db::missing_bodies(&a.db(), "INBOX", (budget / FULL_COST).max(0) as usize)?;
    let jobs = ids.into_iter().map(|id| (id, true)).collect();
    fetch(app, a, g, jobs, false)
        .await
        .into_iter()
        .next()
        .map_or(Ok(()), |(_, e)| Err(e))
}

// Gmail allows each account 6,000 quota units a minute; threads.get costs 40 for metadata and 120 with bodies.
// Background fetching takes at most 60% of that, so history, search, sends and the user's own actions have room.
const METADATA_COST: i64 = 40;
const FULL_COST: i64 = 120;

/// Quota units one sync tick may spend on background fetching, scaled to how often ticks run, but never more than a
/// minute's worth: a tick spends its budget within seconds, and Gmail's limit is per minute.
fn tick_budget(interval_secs: u64) -> i64 {
    6000 * 6 / 10 * interval_secs.min(60) as i64 / 60
}

/// Fetches threads 4 at a time; returns the ones that failed, with why. `current`: the caller holds the sync lock and
/// fetches what history reported, so an arrival its copy lacks was deleted.
async fn fetch<R: tauri::Runtime>(
    app: &AppHandle<R>,
    a: &Account,
    g: &Gmail<'_>,
    jobs: Vec<(String, bool)>,
    current: bool,
) -> Vec<(String, anyhow::Error)> {
    let mut stream = futures::stream::iter(jobs)
        .map(|(id, full)| async move { (g.thread(&id, full).await, id, full) })
        .buffer_unordered(4);
    let (mut done, mut failed) = (0, Vec::new());
    while let Some((res, id, full)) = stream.next().await {
        let r = match res {
            Ok(t) => {
                // One guard, so an older copy can't land between the two writes.
                let mut c = a.db();
                db::upsert_thread(&mut c, &t, full).and_then(|()| {
                    if current {
                        db::drop_missing_arrivals(&c, &id)?;
                    }
                    Ok(())
                })
            }
            Err(e) if gmail::is_not_found(&e) => db::delete_thread(&a.db(), &id),
            Err(e) => Err(e),
        };
        if let Err(e) = r {
            eprintln!("{} thread {id}: {e:#}", a.email);
            failed.push((id, e));
        }
        done += 1;
        if done % 25 == 0 {
            let _ = app.emit(CHANGED, ());
        }
    }
    failed
}

/// Starts a (re)sync from scratch without fetching anything yet: lists the mailbox, queues the threads in the
/// `backfill` meta row and saves the history cursor, which `backfill` and the next ticks then work through.
/// Saving the cursor up front is safe: whatever changes after it comes back through history, and queued threads
/// are fetched in their current state. A failed thread just stays queued instead of restarting everything.
async fn full_sync(a: &Account, g: &Gmail<'_>) -> anyhow::Result<()> {
    let (_, history_id) = g.profile().await?;
    let mut ids = g.thread_ids("", Some("INBOX"), 100).await?;
    for id in g.thread_ids("", None, 500).await? {
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    // Inbox first so the default view fills first; within that, threads not cached yet before refreshing cached ones.
    let c = a.db();
    let (mut queue, cached): (Vec<String>, Vec<String>) = ids
        .into_iter()
        .partition(|id| !db::has_thread(&c, id).unwrap_or(false));
    queue.extend(cached);
    // Cached threads outside the listed window may have changed while history was unavailable (archived or
    // deleted elsewhere); refresh them last. A deleted one comes back 404 and is dropped from the cache.
    let listed: std::collections::HashSet<String> = queue.iter().cloned().collect();
    queue.extend(
        db::all_thread_ids(&c)?
            .into_iter()
            .filter(|id| !listed.contains(id)),
    );
    db::set_meta(&c, "backfill", &serde_json::to_string(&queue)?)?;
    db::set_meta(&c, "history_id", &history_id)?;
    Ok(())
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// iOS shows notifications only after the user allows them; macOS asks on its own at the first one. On the phone the
/// walkthrough asks (`allow_notifications`); this catches a later launch when its user skipped that. iOS remembers
/// the answer and doesn't ask again.
fn ask_to_notify(app: &AppHandle) {
    #[cfg(mobile)]
    {
        use tauri_plugin_notification::NotificationExt;
        let app = app.clone();
        // The request waits for the user's answer, which the main thread has to show.
        std::thread::spawn(move || {
            if let Err(e) = app.notification().request_permission() {
                eprintln!("couldn't ask to send notifications: {e}");
            }
        });
    }
    #[cfg(desktop)]
    let _ = app;
}

fn notify_arrivals(app: &AppHandle, a: &Account) -> anyhow::Result<()> {
    let (done, mail) = {
        let c = a.db();
        let mail = db::ready_mail(&c, db::Delivery::Notify)?;
        (db::fetched_arrivals(&c, db::Delivery::Notify)?, mail)
    };
    show_mail(app, a, mail.into_iter().map(|(_, m)| m).collect())?;
    db::finish_mail(&mut a.db(), db::Delivery::Notify, &done)
}

fn notify_new_mail(app: &AppHandle, a: &Account) -> anyhow::Result<()> {
    let mail = {
        let c = a.db();
        // Accounts synced before notifications existed start their watermark now rather than announcing their backlog.
        let Some(since) = db::get_meta(&c, "notified_at")?.and_then(|v| v.parse().ok()) else {
            db::set_meta(&c, "notified_at", &now_ms().to_string())?;
            return Ok(());
        };
        let mail = db::new_mail(&c, since)?;
        // Advanced past filtered-out mail too, so turning "only people" off later doesn't replay it.
        // Never past now: one email dated in the future would otherwise silence every notification until then.
        if let Some(latest) = mail.iter().map(|m| m.date).max() {
            db::set_meta(&c, "notified_at", &latest.min(now_ms()).to_string())?;
        }
        mail
    };
    show_mail(app, a, mail)
}

fn show_mail(app: &AppHandle, a: &Account, mail: Vec<db::NewMail>) -> anyhow::Result<()> {
    use tauri_plugin_notification::NotificationExt;
    let cfg = settings::notifications(&app.state::<State>().dir);
    let mail: Vec<_> = mail
        .into_iter()
        .filter(|m| m.primary || !cfg.only_people)
        .collect();
    if !cfg.enabled || mail.is_empty() {
        return Ok(());
    }
    let name = |sender: &str| {
        let n = sender
            .split('<')
            .next()
            .unwrap_or(sender)
            .trim()
            .trim_matches('"');
        if n.is_empty() {
            sender.to_string()
        } else {
            n.to_string()
        }
    };
    let (title, body) = match mail.as_slice() {
        [one] => (
            name(&one.sender),
            one.code.as_ref().map_or_else(
                || one.subject.clone(),
                |c| format!("Code {c} · {}", one.subject),
            ),
        ),
        many => {
            let mut senders: Vec<String> = many.iter().map(|m| name(&m.sender)).collect();
            senders.dedup();
            (format!("{} new emails", many.len()), senders.join(", "))
        }
    };
    // Read back by the click handler set up in `run`: one email opens itself, several open the Inbox.
    let mut n = app
        .notification()
        .builder()
        .title(title)
        .body(body)
        .extra("account", &a.email);
    if let [one] = mail.as_slice() {
        n = n.extra("thread", &one.id);
        if let Some(code) = &one.code {
            n = n.extra("code", code).action_type_id(COPY_CODE_TYPE);
        }
    }
    if cfg.sound {
        n = n.sound("default");
    }
    n.show()?;
    Ok(())
}

/// The notification action type with the Copy code button, registered at launch.
const COPY_CODE_TYPE: &str = "code";

/// Copy code on a new-mail notification: puts the code on the clipboard without bringing Shift forward, and tells the
/// window, which confirms it and archives the email when Settings → Inbox says so.
fn copy_code_from_notification(
    app: &AppHandle,
    extra: &std::collections::HashMap<String, serde_json::Value>,
) {
    let Some(code) = extra.get("code").and_then(serde_json::Value::as_str) else {
        return;
    };
    #[cfg(target_os = "macos")]
    if let Err(e) = pbcopy(code) {
        eprintln!("couldn't copy the code: {e:#}");
        return;
    }
    let _ = app.emit(
        "code-copied",
        serde_json::json!({ "account": extra.get("account"), "thread": extra.get("thread"), "code": code }),
    );
}

#[cfg(target_os = "macos")]
fn pbcopy(text: &str) -> anyhow::Result<()> {
    use anyhow::Context;
    use std::io::Write;
    let mut child = std::process::Command::new("/usr/bin/pbcopy")
        .stdin(std::process::Stdio::piped())
        .spawn()
        .context("pbcopy didn't start")?;
    child
        .stdin
        .take()
        .context("pbcopy has no input")?
        .write_all(text.as_bytes())?;
    anyhow::ensure!(child.wait()?.success(), "pbcopy failed");
    Ok(())
}

/// Loads older mail on demand, returning the number added and whether another page is available.
#[tauri::command]
async fn load_more(
    app: AppHandle,
    s: tauri::State<'_, State>,
    accounts: Option<Vec<String>>,
    label: Option<String>,
) -> R<(usize, bool)> {
    if s.demo {
        return Ok((0, false));
    }
    let (mut added, mut more, mut failure) = (0, false, None);
    for a in s.scope(accounts.as_deref())? {
        match load_older(&app, &s, &a, label.as_deref()).await {
            Ok((count, remaining)) => {
                added += count;
                more |= remaining;
            }
            Err(e) => {
                let e = anyhow::anyhow!("{}: {e:#}", a.email);
                let _ = app.emit("sync-error", format!("{e:#}"));
                more = true;
                failure = Some(e);
            }
        }
    }
    let _ = app.emit(CHANGED, ());
    // An error makes the list wait before asking again; not worth it while other accounts are still bringing mail.
    match failure {
        Some(e) if added == 0 => Err(e.into()),
        _ => Ok((added, more)),
    }
}

async fn load_older(
    app: &AppHandle,
    s: &State,
    a: &Account,
    label: Option<&str>,
) -> anyhow::Result<(usize, bool)> {
    // The mailbox as Gmail sees it: Archive is a search, a merged label is this account's label of that name.
    let (q, label) = match label {
        None => ("", None),
        Some("ARCHIVE") => ("-in:inbox -in:drafts -in:spam -in:trash", None),
        Some("SCHEDULED") => return Ok((0, false)),
        Some(l) => match resolve_label(&a.db(), l)? {
            Some(id) => ("", Some(id)),
            None => return Ok((0, false)),
        },
    };
    let _paging = a.paging.lock().await;
    if let Some(cfg) = &a.imap {
        let _sync = a.syncing.lock().await;
        let _order = a.changes.lock().await;
        let mut session = imap_session(a, cfg).await?;
        let result = imap::older(&mut session, a, label.as_deref(), !q.is_empty()).await;
        let _ = session.logout().await;
        let (count, remaining) = result?;
        return Ok((count, remaining));
    }
    let key = format!(
        "more:{}",
        label
            .as_deref()
            .unwrap_or(if q.is_empty() { "ALL" } else { "ARCHIVE" })
    );
    let mut page = match db::get_meta(&a.db(), &key)? {
        Some(t) if t == "done" => return Ok((0, false)),
        Some(t) => t,
        None => String::new(),
    };
    let token = a.access_token(&s.http).await?;
    let g = Gmail {
        http: &s.http,
        token: &token,
    };
    // Pages already cached are skipped (up to 5, at 10 units each) until one brings threads we don't have.
    let mut fresh = Vec::new();
    for _ in 0..5 {
        let (ids, next) = g.thread_page(q, label.as_deref(), &page).await?;
        {
            let c = a.db();
            for id in ids {
                if !db::has_thread(&c, &id)? {
                    fresh.push(id);
                }
            }
        }
        page = next.unwrap_or_default();
        if page.is_empty() || !fresh.is_empty() {
            break;
        }
    }
    let added = fresh.len();
    let failed = fetch(
        app,
        a,
        &g,
        fresh.into_iter().map(|id| (id, false)).collect(),
        false,
    )
    .await;
    finish_older_page(&a.db(), &key, &page, failed)?;
    Ok((added, !page.is_empty()))
}

fn finish_older_page(
    conn: &Connection,
    key: &str,
    next: &str,
    failures: Vec<(String, anyhow::Error)>,
) -> anyhow::Result<()> {
    if let Some((_, error)) = failures.into_iter().next() {
        return Err(error);
    }
    db::set_meta(conn, key, if next.is_empty() { "done" } else { next })
}

fn budgeted_fetches(conn: &Connection, ids: &[String], budget: i64) -> (Vec<(String, bool)>, i64) {
    let mut jobs: Vec<(String, bool)> = Vec::new();
    let mut spent = 0;
    for id in ids {
        let full = db::is_full(conn, id);
        let cost = if full { FULL_COST } else { METADATA_COST };
        if spent + cost > budget {
            break;
        }
        spent += cost;
        jobs.push((id.clone(), full));
    }
    (jobs, spent)
}

/// Returns the number of queued threads attempted and their quota cost.
async fn backfill(
    app: &AppHandle,
    a: &Account,
    g: &Gmail<'_>,
    budget: i64,
) -> anyhow::Result<(usize, i64)> {
    let queue = db::backfill_queue(&a.db())?;
    if queue.is_empty() {
        return Ok((0, 0));
    }
    let (jobs, spent) = budgeted_fetches(&a.db(), &queue, budget);
    let take = jobs.len();
    // shortcut: the whole remaining queue is re-serialised to `meta` every tick, fine for a few hundred thousand ids;
    // move it to its own table if huge mailboxes make the first sync slow.
    let rest = &queue[take..];
    let failed = fetch(app, a, g, jobs, true).await;
    if let Some(i) = failed.iter().position(|(_, e)| gmail::is_unauthorized(e)) {
        let mut failed = failed;
        return Err(failed.swap_remove(i).1);
    }
    let fetched = take - failed.len();
    for (id, error) in &failed {
        if !gmail::is_transient(error) {
            a.db().execute(
                "DELETE FROM arrivals WHERE thread = ?1 AND snippet IS NULL",
                [id],
            )?;
        }
    }
    let mut next: Vec<String> = rest.to_vec();
    // Only what may work later goes back in the queue: a thread Gmail refuses (or that won't parse) would otherwise
    // come round forever, holding body prefetch back.
    next.extend(
        failed
            .into_iter()
            .filter(|(_, e)| gmail::is_transient(e))
            .map(|(id, _)| id),
    );
    let c = a.db();
    if next.is_empty() {
        db::delete_meta(&c, "backfill")?;
    } else {
        db::set_meta(&c, "backfill", &serde_json::to_string(&next)?)?;
    }
    Ok((fetched, spent))
}

async fn sync_account(app: &AppHandle, a: &Account) -> anyhow::Result<()> {
    let s = app.state::<State>();
    let Ok(_running) = a.syncing.try_lock() else {
        return Ok(());
    };
    if let Some(cfg) = &a.imap {
        return sync_imap(app, a, cfg).await;
    }
    let token = a.access_token(&s.http).await?;
    let g = Gmail {
        http: &s.http,
        token: &token,
    };
    replay_pending(app, a, &g).await?;
    let labels = g.labels().await?;
    db::replace_labels(&mut a.db(), &labels)?;
    let history = db::get_meta(&a.db(), "history_id")?;
    let budget = tick_budget(settings::sync_seconds(&s.dir));
    let mut new_mail = Vec::new();
    match history {
        None => full_sync(a, &g).await?,
        Some(h) => match g.history(&h).await {
            Ok(h) => {
                db::record_history(&mut a.db(), &h, settings::ai_label_rules(&s.dir).is_some())?;
                new_mail = h.new_mail;
            }
            Err(e) if gmail::is_not_found(&e) => full_sync(a, &g).await?,
            Err(e) => return Err(e),
        },
    }
    let (filled, spent) = backfill(app, a, &g, budget).await?;
    if !new_mail.is_empty()
        && let Err(e) = move_follow_ups(app, a, &g, &new_mail).await
    {
        eprintln!("{} follow-ups: {e:#}", a.email);
    }
    if let Err(e) = notify_arrivals(app, a) {
        eprintln!("{} notification: {e:#}", a.email);
    }
    spawn_auto_label(app, &a.email);
    // Every tick used to repaint the whole UI; now only when something came in.
    if filled > 0 {
        let _ = app.emit(CHANGED, ());
    }
    // Bodies wait until the mailbox is listed, so the two don't compete for quota.
    if filled == 0 {
        prefetch_bodies(app, a, &g, budget - spent).await?;
    }
    // After this tick's fetches, so new mail isn't counted twice.
    // The cache only holds recent mail: note how many unread Inbox threads Gmail has beyond it (1 quota unit).
    if let Ok(n) = g.unread_threads("INBOX").await {
        let c = a.db();
        // `labels` already adds the last extra; take it off to get what's cached.
        let cached = db::labels(&c)?
            .into_iter()
            .find(|l| l.id == "INBOX")
            .map_or(0, |l| l.unread);
        let extra: i64 = db::get_meta(&c, "inbox_unread_extra")?
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        db::set_meta(
            &c,
            "inbox_unread_extra",
            &(n - (cached - extra)).max(0).to_string(),
        )?;
    }
    Ok(())
}

async fn sync_imap(app: &AppHandle, a: &Account, cfg: &imap::Config) -> anyhow::Result<()> {
    // The first sync lists mail that was already there: only what arrives after it is announced.
    if db::get_meta(&a.db(), "notified_at")?.is_none() {
        db::set_meta(&a.db(), "notified_at", &now_ms().to_string())?;
    }
    let password = auth::password(&a.email)?;
    if imap::sync(a, cfg, &password).await? {
        let _ = app.emit(CHANGED, ());
        if let Err(e) = notify_new_mail(app, a) {
            eprintln!("{} notification: {e:#}", a.email);
        }
        spawn_auto_label(app, &a.email);
    }
    Ok(())
}

/// Brackets a sync with `syncing` events so the UI can show progress.
async fn sync(app: &AppHandle) {
    cloud::sync(app).await;
    let _ = app.emit("syncing", true);
    sync_all(app).await;
    let _ = app.emit("syncing", false);
}

/// Syncs every account; one failing account (e.g. signed out elsewhere) doesn't stop the others.
async fn sync_all(app: &AppHandle) {
    let s = app.state::<State>();
    let accounts = s.all();
    let demo = s.demo;
    futures::future::join_all(accounts.iter().map(|a| async move {
        if let Err(e) = send_due(app, a).await {
            let _ = app.emit(
                "sync-error",
                format!("{}: scheduled send failed: {e:#}", a.email),
            );
        }
        if demo {
            return;
        }
        let mut result = sync_account(app, a).await;
        // Gmail no longer accepts the cached token (revoked, or expired early): refresh it and try once more.
        if result.as_ref().is_err_and(gmail::is_unauthorized) {
            a.forget_token().await;
            result = sync_account(app, a).await;
        }
        if let Err(e) = result {
            eprintln!("{} sync: {e:#}", a.email);
            let _ = app.emit("sync-error", format!("{}: {e:#}", a.email));
        }
    }))
    .await;
}

/// macOS's default menu (About, Edit, Window…) with Check for Updates… under About Shift.
#[cfg(desktop)]
fn build_menu(app: &AppHandle) -> tauri::Result<tauri::menu::Menu<tauri::Wry>> {
    use tauri::menu::{Menu, MenuItem};
    let menu = Menu::default(app)?;
    if let Some(app_menu) = menu.items()?.first().and_then(|m| m.as_submenu()) {
        let check =
            MenuItem::with_id(app, CHECK_UPDATES, "Check for Updates…", true, None::<&str>)?;
        app_menu.insert(&check, 1)?;
        let settings =
            MenuItem::with_id(app, OPEN_SETTINGS, "Settings…", true, Some("CmdOrCtrl+,"))?;
        app_menu.insert(&settings, 2)?;
    }
    // Tauri's default Edit menu has no plain-text paste, so ⌘⇧V did nothing.
    let edit = menu.items()?.into_iter().find_map(|m| {
        m.as_submenu()
            .filter(|s| s.text().is_ok_and(|t| t == "Edit"))
            .cloned()
    });
    if let Some(edit) = edit {
        let items = edit.items()?;
        let paste = items.iter().position(|i| {
            i.as_predefined_menuitem()
                .is_some_and(|p| p.text().is_ok_and(|t| t == "Paste"))
        });
        let plain = MenuItem::with_id(
            app,
            PASTE_PLAIN,
            "Paste and Match Style",
            true,
            Some("CmdOrCtrl+Shift+V"),
        )?;
        edit.insert(&plain, paste.map_or(items.len(), |i| i + 1))?;
    }
    Ok(menu)
}

#[cfg(desktop)]
const PASTE_PLAIN: &str = "paste-plain";

/// Sends AppKit's `pasteAsPlainText:` to the focused view, as Paste and Match Style does in native apps.
#[cfg(target_os = "macos")]
fn paste_plain() {
    use objc2::runtime::{AnyClass, AnyObject, Bool};
    let Some(class) = AnyClass::get(c"NSApplication") else {
        return;
    };
    let none = std::ptr::null_mut::<AnyObject>();
    unsafe {
        let app: *mut AnyObject = objc2::msg_send![class, sharedApplication];
        let _: Bool =
            objc2::msg_send![app, sendAction: objc2::sel!(pasteAsPlainText:), to: none, from: none];
    }
}

#[cfg(desktop)]
const CHECK_UPDATES: &str = "check-updates";
/// Shift → Settings…: the UI opens its settings window (`open-settings`).
#[cfg(desktop)]
const OPEN_SETTINGS: &str = "open-settings";

/// Settings → Notifications → Send a test: shows a notification the way new mail would, sound setting included.
#[tauri::command(async)]
fn test_notification(app: AppHandle) -> R<()> {
    use tauri_plugin_notification::NotificationExt;
    let cfg = settings::notifications(&app.state::<State>().dir);
    let mut n = app
        .notification()
        .builder()
        .title("Shift")
        .body("Notifications are working. New mail will look like this.");
    if cfg.sound {
        n = n.sound("default");
    }
    // The button is clicked with Shift in front, where macOS would hide the banner.
    #[cfg(target_os = "macos")]
    PRESENT_NEXT.store(true, std::sync::atomic::Ordering::SeqCst);
    n.show().map_err(anyhow::Error::from)?;
    Ok(())
}

/// The phone walkthrough's Allow button: shows iOS's prompt (once; later calls return the saved answer). Whether
/// notifications are allowed.
#[tauri::command(async)]
fn allow_notifications(app: AppHandle) -> R<bool> {
    #[cfg(mobile)]
    {
        use tauri_plugin_notification::{NotificationExt, PermissionState};
        Ok(app.notification().request_permission()? == PermissionState::Granted)
    }
    #[cfg(desktop)]
    {
        let _ = app;
        Ok(true)
    }
}

/// A tap of feedback on the iPhone (swipes, pull to refresh); nothing on the Mac.
#[tauri::command(async)]
fn haptic(app: AppHandle, style: String) {
    #[cfg(target_os = "ios")]
    {
        use tauri_plugin_phone::PhoneExt;
        if let Err(e) = app.phone().haptic(&style) {
            eprintln!("haptic: {e}");
        }
    }
    #[cfg(not(target_os = "ios"))]
    let _ = (app, style);
}

/// Set by the test notification: show the next banner even though Shift is the frontmost app.
#[cfg(target_os = "macos")]
static PRESENT_NEXT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// macOS hides an app's notification banners while it is frontmost unless its notification-centre delegate says
/// otherwise. The delegate belongs to mac-notification-sys (under the notification plugin) and doesn't implement
/// `shouldPresentNotification`, so it's added here: yes for the test notification only, so new mail still doesn't
/// pop up over the inbox you're reading.
#[cfg(target_os = "macos")]
fn allow_test_banner() {
    use objc2::runtime::{AnyClass, AnyObject, Bool, Imp, Sel};
    unsafe extern "C-unwind" fn should_present(
        _: *mut AnyObject,
        _: Sel,
        _: *mut AnyObject,
        _: *mut AnyObject,
    ) -> Bool {
        Bool::new(PRESENT_NEXT.swap(false, std::sync::atomic::Ordering::SeqCst))
    }
    let Some(class) = AnyClass::get(c"NotificationCenterDelegate") else {
        return;
    };
    unsafe {
        let imp: Imp =
            std::mem::transmute(should_present as unsafe extern "C-unwind" fn(_, _, _, _) -> Bool);
        objc2::ffi::class_addMethod(
            class as *const AnyClass as *mut AnyClass,
            objc2::sel!(userNotificationCenter:shouldPresentNotification:),
            imp,
            c"B@:@@".as_ptr(),
        );
    }
}

// ---- AI (src/ai.rs): writing help in the composer, auto-labelling new mail, and inbox cleanup suggestions.

/// Rewrites text from the composer by an instruction ("Make it shorter").
#[tauri::command]
async fn ai_rewrite(
    s: tauri::State<'_, State>,
    text: String,
    instruction: String,
    rules: String,
) -> R<String> {
    demo_has_no_ai(&s)?;
    let cfg = ai::config(&s.dir, ai::Task::Writing)?;
    // JSON, so nothing in the text can pass for the end of it and add instructions of its own.
    let user = serde_json::json!({ "instruction": instruction, "text": text }).to_string();
    Ok(ai::complete(
        &s.ai_http,
        &cfg,
        &ai::with_rules(ai::REWRITE, &rules),
        &user,
        None,
        Some(ai::WRITING_EFFORT),
    )
    .await?)
}

/// Drafts the body of a reply. The UI sends the conversation as text (it already turns HTML bodies into text) and
/// whatever the user has typed so far as notes.
#[tauri::command]
async fn ai_draft_reply(
    s: tauri::State<'_, State>,
    conversation: String,
    notes: String,
    me: String,
    rules: String,
) -> R<String> {
    demo_has_no_ai(&s)?;
    let cfg = ai::config(&s.dir, ai::Task::Writing)?;
    let notes = notes.trim();
    let user = serde_json::json!({
        "me": me,
        "conversation": conversation,
        "notes": if notes.is_empty() { "(none: write the natural reply)" } else { notes },
    })
    .to_string();
    Ok(ai::complete(
        &s.ai_http,
        &cfg,
        &ai::with_rules(ai::DRAFT, &rules),
        &user,
        None,
        Some(ai::WRITING_EFFORT),
    )
    .await?)
}

/// Files new Inbox mail into the labels the user described in Settings → AI. Runs after a sync that brought new
/// mail; only mail newer than the `ai_labeled_at` watermark, so turning it on doesn't relabel the backlog.
/// Runs auto-label for `account` in its own task: the AI call can take minutes (300 s timeout), and inside the sync
/// it held up new mail for that account. One run at a time per account; a skipped run is caught by the next one.
fn spawn_auto_label(app: &AppHandle, account: &str) {
    let (app, account) = (app.clone(), account.to_string());
    tauri::async_runtime::spawn(async move {
        let Ok(a) = app.state::<State>().account(&account) else {
            return;
        };
        let Ok(_running) = a.labeling.try_lock() else {
            return;
        };
        if let Err(e) = auto_label(&app, &a).await {
            let _ = app.emit("sync-error", format!("{}: AI labelling: {e:#}", a.email));
        }
    });
}

/// Follow-ups (Settings → Inbox): a conversation with the user's "needs my reply" label moves to their "waiting" label
/// once they reply, and back when the other side writes. Only conversations that got a new message this sync, so a
/// label added by hand stays put.
async fn move_follow_ups(
    app: &AppHandle,
    a: &Account,
    g: &Gmail<'_>,
    ids: &[String],
) -> anyhow::Result<()> {
    let s = app.state::<State>();
    let Some((needs, waiting)) = settings::follow_up_labels(&s.dir) else {
        return Ok(());
    };
    let (Some(needs), Some(waiting)) = ({
        let c = a.db();
        (db::label_id(&c, &needs)?, db::label_id(&c, &waiting)?)
    }) else {
        return Ok(());
    };
    for id in ids {
        let has = db::thread_label_ids(&a.db(), id)?;
        // A conversation with neither label is only picked up once the user has written in it (a reply to them).
        if !has
            .iter()
            .any(|l| *l == needs || *l == waiting || l == "SENT")
            || db::has_pending(&a.db(), id)
        {
            continue;
        }
        // The cache doesn't keep each message's labels, which say whether it's a draft or one the user sent.
        let t = g.thread(id, false).await?;
        let Some((add, remove)) = follow_up_move(&t, &has, &needs, &waiting) else {
            continue;
        };
        let (add, remove) = (vec![add.to_owned()], vec![remove.to_owned()]);
        db::change_labels(&mut a.db(), id, &add, &remove)?;
        push_change(app, &s, a, id, &add, &remove, false).await?;
    }
    Ok(())
}

/// Which follow-up label a conversation moves to, as (add, remove): whoever wrote its latest message (drafts and binned
/// messages aside) decides whose turn it is.
fn follow_up_move<'a>(
    t: &gmail::Thread,
    has: &[String],
    needs: &'a str,
    waiting: &'a str,
) -> Option<(&'a str, &'a str)> {
    let last = t.messages.iter().rev().find(|m| {
        !m.label_ids
            .iter()
            .any(|l| l == "DRAFT" || l == "TRASH" || l == "SPAM")
    })?;
    let sent = |m: &gmail::Message| m.label_ids.iter().any(|l| l == "SENT");
    let mine = sent(last);
    let has = |l: &str| has.iter().any(|x| x == l);
    match (mine, has(needs), has(waiting)) {
        (true, true, _) => Some((waiting, needs)),
        (false, _, true) => Some((needs, waiting)),
        // Someone wrote back in a conversation the user had written in: it starts out as theirs to answer.
        (false, false, false)
            if t.messages
                .iter()
                .any(|m| sent(m) && !m.label_ids.iter().any(|l| l == "DRAFT")) =>
        {
            Some((needs, waiting))
        }
        _ => None,
    }
}

async fn auto_label(app: &AppHandle, a: &Account) -> anyhow::Result<()> {
    if a.imap.is_none() {
        let (done, ready) = {
            let c = a.db();
            let ready = db::ready_mail(&c, db::Delivery::Classify)?;
            (db::fetched_arrivals(&c, db::Delivery::Classify)?, ready)
        };
        let (ids, mail): (Vec<_>, Vec<_>) = ready.into_iter().unzip();
        for (keys, batch) in ids.chunks(40).zip(mail.chunks(40)) {
            apply_label_rules(app, a, batch).await?;
            db::finish_mail(&mut a.db(), db::Delivery::Classify, keys)?;
        }
        db::finish_mail(&mut a.db(), db::Delivery::Classify, &done)?;
        return Ok(());
    }
    let s = app.state::<State>();
    if settings::ai_label_rules(&s.dir).is_none() {
        return Ok(());
    }
    let mail = {
        let c = a.db();
        let Some(since) = db::get_meta(&c, "ai_labeled_at")?.and_then(|v| v.parse().ok()) else {
            db::set_meta(&c, "ai_labeled_at", &now_ms().to_string())?;
            return Ok(());
        };
        // Read or not: opening an email from its notification before this runs shouldn't keep it unlabelled.
        {
            // Like new_mail: the watermark stops at now, so future-dated mail would be sent to the AI on every run.
            let now = now_ms();
            let mut mail = db::inbox_mail(&c, since, false)?;
            mail.retain(|m| m.date <= now);
            mail
        }
    };
    if mail.is_empty() {
        return Ok(());
    }
    // Oldest first, 40 at a time (one AI request each); the watermark moves past a batch only once it's done, so a
    // burst of mail is labelled in full and a failure retries from the batch that failed.
    for batch in mail.chunks(40) {
        apply_label_rules(app, a, batch).await?;
        let done = batch
            .iter()
            .map(|m| m.date)
            .max()
            .unwrap_or_default()
            .min(now_ms());
        db::set_meta(&a.db(), "ai_labeled_at", &done.to_string())?;
    }
    Ok(())
}

/// Asks the AI which of the user's described labels fit `mail` (up to 40 emails) and adds them, locally and in Gmail,
/// recording each in `ai_labels` so the reader can show and undo it. Returns how many emails got a label.
async fn apply_label_rules(
    app: &AppHandle,
    a: &Account,
    mail: &[db::NewMail],
) -> anyhow::Result<usize> {
    let s = app.state::<State>();
    let Some(rules) = settings::ai_label_rules(&s.dir) else {
        return Ok(0);
    };
    // Only labels this account has: Gmail labels belong to one account.
    let ids: std::collections::HashMap<String, String> = {
        let c = a.db();
        rules
            .iter()
            .filter_map(|(name, _)| Some((name.clone(), db::label_id(&c, name).ok()??)))
            .collect()
    };
    let rules: Vec<_> = rules
        .into_iter()
        .filter(|(n, _)| ids.contains_key(n))
        .collect();
    // A conversation that already has one of the user's labels (theirs, a Gmail filter's or an earlier AI pass) is left
    // alone, so the AI never adds a second, conflicting one; it only files unlabelled mail.
    let mail: Vec<&db::NewMail> = {
        let c = a.db();
        mail.iter()
            .filter(|m| !db::has_user_label(&c, &m.id).unwrap_or(true))
            .collect()
    };
    if rules.is_empty() || mail.is_empty() {
        return Ok(0);
    }
    let cfg = ai::config(&s.dir, ai::Task::Sorting)?;
    let names: Vec<&str> = rules.iter().map(|(n, _)| n.as_str()).collect();
    let schema = ai::results_schema(
        "labels",
        serde_json::json!({ "type": "array", "items": { "type": "string", "enum": names } }),
    );
    let labels: Vec<_> = rules
        .iter()
        .map(|(n, d)| serde_json::json!({ "name": n, "description": d }))
        .collect();
    let emails: Vec<_> = mail.iter().take(40).map(|m| serde_json::json!({ "id": m.id, "from": m.sender, "subject": m.subject, "preview": m.snippet })).collect();
    let user = format!(
        "Labels:\n{}\n\nEmails:\n{}",
        serde_json::to_string(&labels)?,
        serde_json::to_string(&emails)?
    );
    let answer = ai::json_in(
        &ai::complete(
            &s.ai_http,
            &cfg,
            ai::LABEL,
            &user,
            Some(&schema),
            Some(ai::SORTING_EFFORT),
        )
        .await?,
    )?;
    let at = now_ms();
    let mut labelled = 0;
    for r in answer["results"].as_array().into_iter().flatten() {
        let Some(thread) = r["id"].as_str().filter(|t| mail.iter().any(|m| m.id == *t)) else {
            continue;
        };
        let add: Vec<String> = r["labels"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|n| ids.get(n.as_str()?).cloned())
            .collect();
        if add.is_empty() {
            continue;
        }
        db::change_labels(&mut a.db(), thread, &add, &[])?;
        for l in &add {
            db::add_ai_label(&a.db(), thread, l, at)?;
        }
        // shortcut: one request per conversation (one IMAP sign-in each), batch them if labelling 40 feels slow.
        push_change(app, &s, a, thread, &add, &[], false).await?;
        labelled += 1;
    }
    if labelled > 0 {
        let _ = app.emit(CHANGED, ());
    }
    Ok(labelled)
}

/// The demo mailbox is fake, so AI features (which call a real provider with the user's key) are off there.
fn demo_has_no_ai(s: &State) -> anyhow::Result<()> {
    if s.demo {
        anyhow::bail!("AI features need a real account, not the demo");
    }
    Ok(())
}

/// Settings → AI → Auto-label → Label my Inbox now: applies the rules to the newest Inbox emails that came in before
/// they existed (auto-label only looks at new mail). Returns how many emails got a label.
#[tauri::command]
async fn ai_label_inbox(
    app: AppHandle,
    s: tauri::State<'_, State>,
    accounts: Option<Vec<String>>,
) -> R<usize> {
    demo_has_no_ai(&s)?;
    let mut labelled = 0;
    for a in s.scope(accounts.as_deref())? {
        let mut mail = db::inbox_mail(&a.db(), 0, false)?;
        // Newest 40: inbox_mail lists oldest first.
        let mail = mail.split_off(mail.len().saturating_sub(40));
        labelled += apply_label_rules(&app, &a, &mail).await?;
    }
    Ok(labelled)
}

/// Labels the AI added to a thread, for the reader's "Labelled by AI" line.
#[tauri::command(async)]
fn ai_labels(s: tauri::State<State>, account: String, id: String) -> R<Vec<String>> {
    Ok(db::ai_labels(&s.account(&account)?.db(), &id)?)
}

/// Takes the AI's labels off a thread, in Gmail too.
#[tauri::command]
async fn ai_undo_labels(
    app: AppHandle,
    s: tauri::State<'_, State>,
    account: String,
    id: String,
) -> R<()> {
    let a = s.account(&account)?;
    let labels = db::ai_labels(&a.db(), &id)?;
    db::change_labels(&mut a.db(), &id, &[], &labels)?;
    db::forget_ai_labels(&a.db(), &id)?;
    let _ = app.emit(CHANGED, ());
    if !s.demo && !labels.is_empty() {
        push_change(&app, &s, &a, &id, &[], &labels, false).await?;
    }
    Ok(())
}

#[derive(Serialize)]
struct CleanupItem {
    account: String,
    id: String,
    group: String,
    sender: String,
    subject: String,
}

/// Sorts the newest Inbox threads into newsletter / notification / done / keep for the user to review. Changes nothing.
#[tauri::command]
async fn ai_cleanup(
    s: tauri::State<'_, State>,
    accounts: Option<Vec<String>>,
) -> R<Vec<CleanupItem>> {
    demo_has_no_ai(&s)?;
    let cfg = ai::config(&s.dir, ai::Task::Sorting)?;
    let schema = ai::results_schema(
        "group",
        serde_json::json!({ "type": "string", "enum": ["newsletter", "notification", "done", "keep"] }),
    );
    let mut out = Vec::new();
    for a in s.scope(accounts.as_deref())? {
        let brief = db::inbox_brief(&a.db(), 150)?;
        // In chunks, so each answer stays short and one failure costs only its chunk.
        for chunk in brief.chunks(50) {
            let emails: Vec<_> = chunk.iter().map(|[id, from, subject, preview]| serde_json::json!({ "id": id, "from": from, "subject": subject, "preview": preview })).collect();
            let answer = ai::json_in(
                &ai::complete(
                    &s.ai_http,
                    &cfg,
                    ai::CLEANUP,
                    &serde_json::to_string(&emails).map_err(anyhow::Error::from)?,
                    Some(&schema),
                    Some(ai::SORTING_EFFORT),
                )
                .await?,
            )?;
            for r in answer["results"].as_array().into_iter().flatten() {
                let (Some(id), Some(group)) = (r["id"].as_str(), r["group"].as_str()) else {
                    continue;
                };
                if let Some([_, sender, subject, _]) = chunk.iter().find(|[t, ..]| t == id) {
                    out.push(CleanupItem {
                        account: a.email.clone(),
                        id: id.into(),
                        group: group.into(),
                        sender: sender.clone(),
                        subject: subject.clone(),
                    });
                }
            }
        }
    }
    Ok(out)
}

/// Passed by the login item, so Shift starts hidden in the Dock and just syncs and notifies.
const LAUNCHED_AT_LOGIN: &str = "--hidden";

/// The login item: a LaunchAgent tied to Shift's bundle id, so macOS names it "Shift" in Login Items and in its
/// "can run in the background" notice, rather than the developer on the signing certificate.
#[cfg(desktop)]
fn login_item(app: &AppHandle) -> anyhow::Result<auto_launch::AutoLaunch> {
    let exe = std::env::current_exe()?;
    Ok(auto_launch::AutoLaunchBuilder::new()
        .set_app_name("Shift")
        .set_app_path(&exe.display().to_string())
        .set_macos_launch_mode(auto_launch::MacOSLaunchMode::LaunchAgent)
        .set_bundle_identifiers(&[&app.config().identifier])
        .set_args(&[LAUNCHED_AT_LOGIN])
        .build()?)
}

#[tauri::command(async)]
fn open_at_login(app: AppHandle) -> R<bool> {
    #[cfg(mobile)]
    {
        let _ = app;
        Ok(false)
    }
    #[cfg(desktop)]
    Ok(login_item(&app)?.is_enabled()?)
}

#[tauri::command(async)]
fn set_open_at_login(app: AppHandle, enabled: bool) -> R<()> {
    // A dev build would register target/debug/app as the login item.
    if cfg!(debug_assertions) || app.state::<State>().demo {
        return Err(anyhow::anyhow!(
            "Open at login works in the installed app, not in a dev build"
        )
        .into());
    }
    #[cfg(mobile)]
    {
        let _ = (app, enabled);
        Err(anyhow::anyhow!("Open at login is for the Mac app").into())
    }
    #[cfg(desktop)]
    {
        let item = login_item(&app)?;
        if enabled {
            item.enable()?
        } else {
            item.disable()?
        }
        Ok(())
    }
}

/// Restarts into the update `updates::install_update` (or the background install) put in place.
#[tauri::command]
fn restart_app(app: AppHandle) {
    // macOS: relaunch through LaunchServices (`open`) once this process has exited. Tauri's restart starts the new
    // binary as a child of this one, which the Dock shows as a second Shift icon next to the pinned one.
    #[cfg(target_os = "macos")]
    if let Some(bundle) = std::env::current_exe().ok().and_then(|exe| {
        exe.ancestors()
            .find(|p| p.extension().is_some_and(|e| e == "app"))
            .map(Path::to_path_buf)
    }) {
        let script = format!(
            "while kill -0 {} 2>/dev/null; do sleep 0.1; done; open \"$0\"",
            std::process::id()
        );
        if std::process::Command::new("/bin/sh")
            .args(["-c", &script])
            .arg(&bundle)
            .spawn()
            .is_ok()
        {
            app.exit(0);
            return;
        }
    }
    app.restart();
}

fn spawn_sync(app: &AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move { sync(&app).await });
}

#[derive(Serialize)]
struct Status {
    accounts: Vec<String>,
    /// The accounts that are IMAP rather than Gmail.
    imap: Vec<String>,
    broken: Vec<String>,
    demo: bool,
}

#[tauri::command]
fn status(s: tauri::State<State>) -> Status {
    Status {
        accounts: s.all().iter().map(|a| a.email.clone()).collect(),
        imap: s
            .all()
            .iter()
            .filter(|a| a.imap.is_some())
            .map(|a| a.email.clone())
            .collect(),
        broken: s.broken.clone(),
        demo: s.demo,
    }
}

fn require_live_account(demo: bool) -> anyhow::Result<()> {
    if demo {
        anyhow::bail!("Account setup is unavailable in the demo");
    }
    Ok(())
}

/// Browser sign-in for a new (or re-authorised) Google account; returns its address.
#[tauri::command]
async fn add_account(app: AppHandle, s: tauri::State<'_, State>) -> R<String> {
    require_live_account(s.demo)?;
    #[cfg(not(target_os = "ios"))]
    let (token, refresh) = auth::sign_in(&s.http, |url| {
        Ok(tauri_plugin_opener::open_url(url, None::<&str>)?)
    })
    .await?;
    #[cfg(target_os = "ios")]
    let (token, refresh) = {
        use tauri_plugin_web_auth::{AuthenticateRequest, WebAuthExt};
        let sheet = app.clone();
        auth::sign_in_with_sheet(&s.http, move |url, callback_scheme| {
            Ok(sheet
                .web_auth()
                .authenticate(AuthenticateRequest {
                    url,
                    callback_scheme,
                })?
                .callback_url)
        })
        .await?
    };
    let (email, _) = Gmail {
        http: &s.http,
        token: &token.access,
    }
    .profile()
    .await?;
    // Its Keychain item holds that account's IMAP password: the Google token would overwrite it and then be sent to
    // the mail server as the password.
    if s.account(&email).is_ok_and(|a| a.imap.is_some()) {
        return Err(anyhow::anyhow!(
            "{email} is already here as an IMAP account. Sign it out in Settings → Accounts first to use it with Google."
        )
        .into());
    }
    cloud::note_signed_in(&s.dir, &email).await;
    auth::store_refresh(&email, &refresh)?;
    let account = match s.account(&email) {
        Ok(existing) => existing, // signing in again to an account that's already here just refreshes its login
        Err(_) => {
            let conn = db::open(&new_account_path(&s.dir, &email)?)?;
            db::set_meta(&conn, "email", &email)?;
            let a = Account::new(email.clone(), conn);
            s.accounts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(a.clone());
            a
        }
    };
    *account.token.lock().await = Some(token);
    cloud::sync(&app).await;
    spawn_sync(&app);
    Ok(email)
}

/// Server settings to prefill the IMAP sign-in form with.
#[tauri::command]
async fn guess_imap(s: tauri::State<'_, State>, email: String) -> R<imap::Config> {
    require_live_account(s.demo)?;
    Ok(imap::guess(email.trim()).await?)
}

/// Signs in to an IMAP + SMTP account with a password; returns its address.
#[tauri::command]
async fn add_imap_account(
    app: AppHandle,
    s: tauri::State<'_, State>,
    email: String,
    password: String,
    config: imap::Config,
) -> R<String> {
    require_live_account(s.demo)?;
    let email = email.trim().to_lowercase();
    imap::check(&config, &password).await?;
    let path = match s.account(&email) {
        Ok(a) if a.imap.is_none() => {
            return Err(anyhow::anyhow!("{email} is already signed in with Google").into());
        }
        Ok(a) => a.cache_path()?,
        Err(_) => new_account_path(&s.dir, &email)?,
    };
    cloud::note_signed_in(&s.dir, &email).await;
    auth::store_refresh(&email, &password)?;
    let conn = db::open(&path)?;
    db::set_meta(&conn, "email", &email)?;
    db::set_meta(&conn, "imap", &serde_json::to_string(&config)?)?;
    let a = Account::new(email.clone(), conn);
    {
        let mut accounts = s
            .accounts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Signing in again (a new password or server) replaces the account's settings.
        accounts.retain(|x| !x.email.eq_ignore_ascii_case(&email));
        accounts.push(a);
    }
    cloud::sync(&app).await;
    spawn_sync(&app);
    Ok(email)
}

/// Removes one account from this Mac: its Keychain login and its local mail. Gmail itself is untouched. `revoke` also
/// ends Shift's Google grant; an account removed because another Mac signed out has been revoked there already.
async fn remove_account(s: &State, account: &str, revoke: bool) -> anyhow::Result<()> {
    let a = s.account(account)?;
    s.accounts
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .retain(|x| !Arc::ptr_eq(x, &a));
    if revoke && !s.demo && a.imap.is_none() {
        auth::revoke(&s.http, &a.email).await;
    }
    if !s.demo {
        auth::forget(&a.email);
    }
    db::wipe(&a.db())?;
    if !s.demo {
        let path = a.cache_path()?;
        drop(a);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }
    Ok(())
}

/// Takes `a` off the Send later server and marks the emails it confirms it dropped as this Mac's alone. The rest stay
/// marked, so cancelling one still asks the server. The caller holds `a.drafts`.
async fn forget_server_jobs(http: &reqwest::Client, a: &Account) -> anyhow::Result<()> {
    let removed = sender::forget(http, &a.email).await?;
    db::unregister_scheduled(&a.db(), &removed)
}

#[tauri::command]
async fn sign_out(app: AppHandle, s: tauri::State<'_, State>, account: String) -> R<()> {
    let a = s.account(&account)?;
    let email = a.email.clone();
    // Held to the end, so nothing can be scheduled on the server after it's told to forget the account.
    let _drafts = a.drafts.lock().await;
    // Best effort: revoking the token ends the server's access anyway.
    if !s.demo
        && a.imap.is_none()
        && sender::enabled(&settings::load(&s.dir))
        && let Err(e) = forget_server_jobs(&s.http, &a).await
    {
        eprintln!("couldn't remove {email} from the Send later server: {e:#}");
    }
    remove_account(&s, &account, true).await?;
    if !s.demo {
        cloud::note_signed_out(&s.dir, &email).await;
        cloud::sync(&app).await;
    }
    Ok(())
}

#[tauri::command]
fn sync_now(app: AppHandle) {
    spawn_sync(&app);
}

/// Labels for one account. Several accounts add up counts per system mailbox, and merge user labels by
/// name under the id `name:<name>` (label ids are per account), which `threads` resolves in each account.
// (async) on the commands below that touch SQLite or the Keychain: a plain command runs on the main thread, so a
// sync holding an account's database lock (or a Keychain prompt) would freeze the UI.
#[tauri::command(async)]
fn labels(s: tauri::State<State>, accounts: Option<Vec<String>>) -> R<Vec<db::LabelRow>> {
    let accounts = s.scope(accounts.as_deref())?;
    if let [one] = accounts.as_slice() {
        return Ok(db::labels(&one.db())?);
    }
    let mut merged: Vec<db::LabelRow> = Vec::new();
    for a in accounts {
        for mut l in db::labels(&a.db())? {
            if l.kind == "user" {
                l.id = format!("name:{}", l.name);
            }
            match merged.iter_mut().find(|m| m.id == l.id) {
                Some(m) => {
                    m.unread += l.unread;
                    m.color = m.color.take().or(l.color);
                }
                None => merged.push(l),
            }
        }
    }
    Ok(merged)
}

/// Runs `query` against each account in scope, tags rows with their account and merges newest first.
fn merged_threads(
    s: &State,
    accounts: Option<&[String]>,
    limit: u32,
    query: impl Fn(&Connection) -> anyhow::Result<Vec<db::ThreadRow>>,
) -> anyhow::Result<Vec<db::ThreadRow>> {
    let mut rows = Vec::new();
    for a in s.scope(accounts)? {
        let mut found = query(&a.db())?;
        found.iter_mut().for_each(|t| t.account = a.email.clone());
        rows.extend(found);
    }
    rows.sort_by_key(|t| std::cmp::Reverse(t.date));
    rows.truncate(limit as usize);
    Ok(rows)
}

#[tauri::command(async)]
fn threads(
    s: tauri::State<State>,
    label: Option<String>,
    limit: Option<u32>,
    accounts: Option<Vec<String>>,
) -> R<Vec<db::ThreadRow>> {
    let limit = limit.unwrap_or(1000);
    Ok(merged_threads(
        &s,
        accounts.as_deref(),
        limit,
        |c| match &label {
            None => db::threads_up_to(c, None, limit),
            Some(l) => match resolve_label(c, l)? {
                Some(id) => db::threads_up_to(c, Some(&id), limit),
                None => Ok(Vec::new()),
            },
        },
    )?)
}

/// This account's id for `label`: a merged `name:<name>` label is its label of that name, `None` when it has none.
fn resolve_label(c: &Connection, label: &str) -> anyhow::Result<Option<String>> {
    match label.strip_prefix("name:") {
        Some(name) => db::label_id(c, name),
        None => Ok(Some(label.into())),
    }
}

async fn mark_gmail_read(g: &Gmail<'_>, label: Option<&str>) -> anyhow::Result<()> {
    let (q, labels) = match label {
        None => ("-in:spam -in:trash", vec!["UNREAD"]),
        Some("ARCHIVE") => ("-in:inbox -in:drafts -in:trash -in:spam", vec!["UNREAD"]),
        Some(l) => ("", vec![l, "UNREAD"]),
    };
    let msgs = g.message_ids(q, &labels).await?;
    g.batch_modify(&msgs, &[], &["UNREAD"]).await
}

async fn mark_account_read(s: &State, a: &Account, label: Option<&str>) -> anyhow::Result<()> {
    let id = match label {
        None => None,
        Some(l) => match resolve_label(&a.db(), l)? {
            Some(id) => Some(id),
            None => return Ok(()),
        },
    };
    let label = id.as_deref();
    if !s.demo {
        if let Some(cfg) = &a.imap {
            let mut session = imap_session(a, cfg).await?;
            imap::mark_read(&mut session, a, label).await?;
        } else {
            let token = a.access_token(&s.http).await?;
            mark_gmail_read(
                &Gmail {
                    http: &s.http,
                    token: &token,
                },
                label,
            )
            .await?;
        }
    }
    db::mark_read(&mut a.db(), label)?;
    Ok(())
}

#[tauri::command]
async fn mark_all_read(
    app: AppHandle,
    s: tauri::State<'_, State>,
    label: Option<String>,
    accounts: Option<Vec<String>>,
) -> R<()> {
    let accounts = s.scope(accounts.as_deref())?;
    let results = futures::future::join_all(accounts.iter().map(|a| async {
        let result = mark_account_read(&s, a, label.as_deref()).await;
        if result.is_ok() {
            let _ = app.emit(CHANGED, ());
        }
        result.map_err(|e| format!("{}: {e:#}", a.email))
    }))
    .await;
    let failures: Vec<_> = results.into_iter().filter_map(Result::err).collect();
    if !failures.is_empty() {
        return Err(anyhow::anyhow!(
            "Mark all read failed for {} of {} accounts. {}",
            failures.len(),
            accounts.len(),
            failures.join("; ")
        )
        .into());
    }
    Ok(())
}

/// Empties Trash or Spam on the server before removing its cached copies.
#[tauri::command]
async fn empty_mailbox(
    app: AppHandle,
    s: tauri::State<'_, State>,
    label: String,
    accounts: Option<Vec<String>>,
) -> R<()> {
    if label != "TRASH" && label != "SPAM" {
        return Err(anyhow::anyhow!("Only Trash and Spam can be emptied").into());
    }
    for a in s.scope(accounts.as_deref())? {
        let ids = db::thread_ids(&a.db(), &label)?;
        if s.demo {
            db::forget_binned(&mut a.db(), &ids, &label, true)?;
            let _ = app.emit(CHANGED, ());
            continue;
        }
        if let Some(cfg) = &a.imap {
            let remote = async {
                let mut session = imap_session(&a, cfg).await?;
                imap::empty(&mut session, &a, &label).await
            }
            .await;
            if let Err(e) = remote {
                refresh_imap(&app, &a, &ids);
                return Err(e.into());
            }
            let _ = app.emit(CHANGED, ());
            continue;
        }
        let token = a.access_token(&s.http).await?;
        let g = Gmail {
            http: &s.http,
            token: &token,
        };
        let remote = async {
            let msgs = g.message_ids("", &[&label]).await?;
            g.batch_delete(&msgs).await
        }
        .await;
        if let Err(e) = remote {
            let _ = fetch_threads(&app, &a, &g, ids).await;
            let _ = app.emit(CHANGED, ());
            if gmail::is_scope_error(&e) {
                return Err(anyhow::anyhow!(
                    "{} needs to sign in again to allow permanent deletion: Settings → Accounts → Add account, then pick {} again.",
                    a.email,
                    a.email
                )
                .into());
            }
            return Err(e.into());
        }
        db::forget_binned(&mut a.db(), &ids, &label, false)?;
        let _ = app.emit(CHANGED, ());
    }
    Ok(())
}

/// Permanently deletes the trashed messages of the selected conversations.
#[tauri::command]
async fn delete_forever(
    app: AppHandle,
    s: tauri::State<'_, State>,
    account: String,
    ids: Vec<String>,
) -> R<()> {
    let a = s.account(&account)?;
    if s.demo {
        db::forget_binned(&mut a.db(), &ids, "TRASH", true)?;
        let _ = app.emit(CHANGED, ());
        return Ok(());
    }
    if let Some(cfg) = &a.imap {
        let remote = async {
            let mut session = imap_session(&a, cfg).await?;
            for id in &ids {
                imap::delete_trashed(&mut session, &a, id).await?;
            }
            anyhow::Ok(())
        }
        .await;
        if let Err(e) = remote {
            refresh_imap(&app, &a, &ids);
            return Err(e.into());
        }
        let _ = app.emit(CHANGED, ());
        return Ok(());
    }
    let token = a.access_token(&s.http).await?;
    let g = Gmail {
        http: &s.http,
        token: &token,
    };
    if let Err(e) = delete_trashed(&g, &ids).await {
        let _ = fetch_threads(&app, &a, &g, ids).await;
        let _ = app.emit(CHANGED, ());
        if gmail::is_scope_error(&e) {
            return Err(anyhow::anyhow!(
                "{} needs to sign in again to allow permanent deletion: Settings → Accounts → Add account, then pick {} again.",
                a.email,
                a.email
            )
            .into());
        }
        return Err(e.into());
    }
    db::forget_binned(&mut a.db(), &ids, "TRASH", false)?;
    let _ = app.emit(CHANGED, ());
    Ok(())
}

/// Gmail's threads.delete would also delete a conversation's messages outside Trash, so only the trashed ones go.
async fn delete_trashed(g: &Gmail<'_>, threads: &[String]) -> anyhow::Result<()> {
    let mut msgs = Vec::new();
    for id in threads {
        // Already gone (purged, or deleted on another device): nothing left to delete there.
        let t = match g.thread(id, false).await {
            Ok(t) => t,
            Err(e) if gmail::is_not_found(&e) => continue,
            Err(e) => return Err(e),
        };
        msgs.extend(
            t.messages
                .into_iter()
                .filter(|m| m.label_ids.iter().any(|l| l == "TRASH"))
                .map(|m| m.id),
        );
    }
    if msgs.is_empty() {
        return Ok(());
    }
    g.batch_delete(&msgs).await
}

enum LabelEdit<'a> {
    Rename(&'a str),
    Color { background: &'a str, text: &'a str },
    Delete,
}

/// Renames, recolours or deletes a user label in Gmail, then in the cache, in every account in scope that has it.
async fn edit_label(
    app: &AppHandle,
    s: &State,
    accounts: Option<&[String]>,
    label: &str,
    edit: LabelEdit<'_>,
) -> anyhow::Result<()> {
    for a in s.scope(accounts)? {
        let Some(id) = resolve_label(&a.db(), label)? else {
            continue;
        };
        if let (false, Some(cfg)) = (s.demo, &a.imap) {
            // Colours stay on this Mac: IMAP folders have none.
            if !matches!(edit, LabelEdit::Color { .. }) {
                let mut session = imap_session(&a, cfg).await?;
                match edit {
                    LabelEdit::Rename(name) => {
                        imap::rename_folder(&mut session, &a, &id, name).await?
                    }
                    LabelEdit::Delete => imap::delete_folder(&mut session, &a, &id).await?,
                    LabelEdit::Color { .. } => {}
                }
                let _ = session.logout().await;
            }
        } else if !s.demo {
            let token = a.access_token(&s.http).await?;
            let g = Gmail {
                http: &s.http,
                token: &token,
            };
            match edit {
                LabelEdit::Rename(name) => {
                    g.patch_label(&id, &serde_json::json!({ "name": name }))
                        .await?
                }
                LabelEdit::Color { background, text } => {
                    let color = serde_json::json!({ "color": { "backgroundColor": background, "textColor": text } });
                    g.patch_label(&id, &color).await?
                }
                LabelEdit::Delete => g.delete_label(&id).await?,
            }
        }
        match edit {
            LabelEdit::Rename(name) => db::rename_label(&a.db(), &id, name)?,
            LabelEdit::Color { background, .. } => db::set_label_color(&a.db(), &id, background)?,
            LabelEdit::Delete => db::delete_label(&a.db(), &id)?,
        }
    }
    let _ = app.emit(CHANGED, ());
    Ok(())
}

/// Creates a label in one account (Gmail first, since it assigns the id) and returns its id.
#[tauri::command]
async fn create_label(
    app: AppHandle,
    s: tauri::State<'_, State>,
    account: String,
    name: String,
) -> R<String> {
    let name = name.trim();
    if name.is_empty() {
        return Err(anyhow::anyhow!("A label needs a name").into());
    }
    let a = s.account(&account)?;
    let mut label = if s.demo {
        gmail::Label {
            id: format!("Label_demo_{}", now_ms()),
            name: name.into(),
            kind: "user".into(),
            color: None,
        }
    } else if let Some(cfg) = &a.imap {
        let mut session = imap_session(&a, cfg).await?;
        let id = imap::create_folder(&mut session, &a, name).await?;
        let _ = session.logout().await;
        gmail::Label {
            id,
            name: name.into(),
            kind: "user".into(),
            color: None,
        }
    } else {
        let token = a.access_token(&s.http).await?;
        Gmail {
            http: &s.http,
            token: &token,
        }
        .create_label(name)
        .await?
    };
    // Gmail's create response can leave out `type`; the sidebar lists only "user" labels, so the new one stayed
    // hidden until the next full label sync.
    if label.kind.is_empty() {
        label.kind = "user".into();
    }
    db::insert_label(&a.db(), &label)?;
    let _ = app.emit(CHANGED, ());
    Ok(label.id)
}

#[tauri::command]
async fn rename_label(
    app: AppHandle,
    s: tauri::State<'_, State>,
    label: String,
    name: String,
    accounts: Option<Vec<String>>,
) -> R<()> {
    let name = name.trim();
    if name.is_empty() {
        return Err(anyhow::anyhow!("A label needs a name").into());
    }
    Ok(edit_label(
        &app,
        &s,
        accounts.as_deref(),
        &label,
        LabelEdit::Rename(name),
    )
    .await?)
}

#[tauri::command]
async fn set_label_color(
    app: AppHandle,
    s: tauri::State<'_, State>,
    label: String,
    background: String,
    text: String,
    accounts: Option<Vec<String>>,
) -> R<()> {
    // Also what the frontend's stylesheet trusts, so nothing but a hex colour reaches it.
    let hex = |c: &str| {
        c.len() == 7 && c.starts_with('#') && c[1..].chars().all(|ch| ch.is_ascii_hexdigit())
    };
    if !hex(&background) || !hex(&text) {
        return Err(anyhow::anyhow!("Not a colour: {background}").into());
    }
    let edit = LabelEdit::Color {
        background: &background,
        text: &text,
    };
    Ok(edit_label(&app, &s, accounts.as_deref(), &label, edit).await?)
}

#[tauri::command]
async fn delete_label(
    app: AppHandle,
    s: tauri::State<'_, State>,
    label: String,
    accounts: Option<Vec<String>>,
) -> R<()> {
    Ok(edit_label(&app, &s, accounts.as_deref(), &label, LabelEdit::Delete).await?)
}

#[tauri::command]
async fn thread(s: tauri::State<'_, State>, account: String, id: String) -> R<Vec<db::MessageRow>> {
    let a = s.account(&account)?;
    if s.demo || db::is_full(&a.db(), &id) {
        return Ok(db::messages(&a.db(), &id)?);
    }
    let token = a.access_token(&s.http).await?;
    let t = Gmail {
        http: &s.http,
        token: &token,
    }
    .thread(&id, true)
    .await?;
    db::upsert_thread(&mut a.db(), &t, true)?;
    Ok(db::messages(&a.db(), &id)?)
}

/// Applied locally first so the UI never waits on the network; a failed remote call re-fetches the thread.
#[tauri::command]
async fn modify(
    app: AppHandle,
    s: tauri::State<'_, State>,
    account: String,
    id: String,
    add: Vec<String>,
    remove: Vec<String>,
    trash: bool,
) -> R<()> {
    modify_many(app, s, account, vec![id], add, remove, trash).await
}

/// Sends one thread's local change to Gmail. Offline (or behind a change still waiting) it waits in `pending_ops`
/// for the sync loop (`replay_pending`); refused, the thread is re-fetched as Gmail has it.
async fn push_change(
    app: &AppHandle,
    s: &State,
    a: &Account,
    id: &str,
    add: &[String],
    remove: &[String],
    trash: bool,
) -> anyhow::Result<()> {
    let Some(seq) = queue_change(a, id, add, remove, trash)? else {
        return Ok(());
    };
    push_queued(app, s, a, id, seq, add, remove, trash).await
}

#[expect(
    clippy::too_many_arguments,
    reason = "the same label operation also needs its durable sequence number"
)]
async fn push_queued<Rt: tauri::Runtime>(
    app: &AppHandle<Rt>,
    s: &State,
    a: &Account,
    id: &str,
    seq: i64,
    add: &[String],
    remove: &[String],
    trash: bool,
) -> anyhow::Result<()> {
    if let Some(cfg) = &a.imap {
        return push_imap(app, a, cfg, &[(seq, id.to_string())], add, remove, trash).await;
    }
    let token = match a.access_token(&s.http).await {
        Ok(t) => t,
        Err(e) if gmail::is_transient(&e) => return Ok(()),
        Err(e) => {
            db::done_pending(&a.db(), seq)?;
            return Err(e);
        }
    };
    let g = Gmail {
        http: &s.http,
        token: &token,
    };
    if let Err(e) = send_queued(a, &g, seq, id, add, remove, trash).await {
        refetch(app, a, &g, id).await;
        return Err(e);
    }
    Ok(())
}

async fn imap_session(a: &Account, cfg: &imap::Config) -> anyhow::Result<imap::Session> {
    imap::connect(cfg, &auth::password(&a.email)?).await
}

/// `push_change` for an IMAP account: queued changes (`seq`, thread) made on one connection. One the server can't
/// be reached for stays queued for the sync; one it refuses is dropped and its conversation shown as the server has it.
async fn push_imap<Rt: tauri::Runtime>(
    app: &AppHandle<Rt>,
    a: &Account,
    cfg: &imap::Config,
    jobs: &[(i64, String)],
    add: &[String],
    remove: &[String],
    trash: bool,
) -> anyhow::Result<()> {
    if jobs.is_empty() {
        return Ok(());
    }
    let mut failed = None;
    match imap_session(a, cfg).await {
        Ok(mut session) => {
            for (seq, id) in jobs {
                match imap::apply(&mut session, a, id, add, remove, trash).await {
                    // The conversation as the server now has it: moved copies, their new folders.
                    Ok(()) => {
                        db::done_pending(&a.db(), *seq)?;
                        imap::refresh_thread(&mut a.db(), id)?;
                    }
                    Err(e) if imap::is_transient(&e) => break,
                    Err(e) => {
                        db::done_pending(&a.db(), *seq)?;
                        imap::refresh_thread(&mut a.db(), id)?;
                        failed.get_or_insert(e);
                    }
                }
            }
            let _ = session.logout().await;
        }
        Err(e) if imap::is_transient(&e) => {}
        Err(e) => {
            for (seq, id) in jobs {
                db::done_pending(&a.db(), *seq)?;
                imap::refresh_thread(&mut a.db(), id)?;
            }
            failed = Some(e);
        }
    }
    if failed.is_some() {
        let _ = app.emit(CHANGED, ());
    }
    failed.map_or(Ok(()), Err)
}

/// Undoes local changes the server refused: each conversation rebuilt as the server last had it.
fn refresh_imap(app: &AppHandle, a: &Account, ids: &[String]) {
    for id in ids {
        let _ = imap::refresh_thread(&mut a.db(), id);
    }
    let _ = app.emit(CHANGED, ());
}

/// Puts a change in `pending_ops` before Gmail is asked, so quitting mid-request leaves it for the next sync instead
/// of losing it. Returns its `seq` to send now, or `None` when an earlier change to the thread is still waiting: it
/// goes out after that one, in order.
fn queue_change(
    a: &Account,
    id: &str,
    add: &[String],
    remove: &[String],
    trash: bool,
) -> anyhow::Result<Option<i64>> {
    let c = a.db();
    let behind = db::has_pending(&c, id);
    let seq = db::add_pending(&c, id, add, remove, trash)?;
    Ok((!behind).then_some(seq))
}

/// Sends a queued change. It leaves the queue once Gmail takes it or refuses it (the error), and stays for the sync
/// loop when Gmail can't be reached.
async fn send_queued(
    a: &Account,
    g: &Gmail<'_>,
    seq: i64,
    id: &str,
    add: &[String],
    remove: &[String],
    trash: bool,
) -> anyhow::Result<()> {
    match apply_remote(g, id, add, remove, trash).await {
        Ok(()) => db::done_pending(&a.db(), seq),
        Err(e) if gmail::is_transient(&e) => Ok(()),
        Err(e) => {
            db::done_pending(&a.db(), seq)?;
            Err(e)
        }
    }
}

/// `modify` for several threads of one account (bulk actions, Clean up). Label changes reach Gmail in one
/// `messages.batchModify` per 1000 messages instead of a call per thread; Trash has no batch form, so moving in or
/// out of it goes thread by thread.
// shortcut: the batch covers the messages in the cache, so a reply that arrived since the last sync keeps its labels
// (an archived conversation comes back with that unseen reply), and one failed batch counts the whole account as
// failed; switch to threads.modify per thread if that shows up.
#[tauri::command]
async fn modify_many<Rt: tauri::Runtime>(
    app: AppHandle<Rt>,
    s: tauri::State<'_, State>,
    account: String,
    ids: Vec<String>,
    add: Vec<String>,
    remove: Vec<String>,
    trash: bool,
) -> R<()> {
    let a = s.account(&account)?;
    let _order = a.changes.lock().await;
    let jobs = db::stage_changes(&mut a.db(), &ids, &add, &remove, trash, s.demo)?;
    let _ = app.emit(CHANGED, ());
    if jobs.is_empty() {
        return Ok(());
    }
    if let Some(cfg) = &a.imap {
        return Ok(push_imap(&app, &a, cfg, &jobs, &add, &remove, trash).await?);
    }
    if trash || remove.iter().any(|l| l == "TRASH") || jobs.len() < 2 {
        let mut failed = None;
        for (seq, id) in jobs {
            if let Err(e) = push_queued(&app, &s, &a, &id, seq, &add, &remove, trash).await {
                failed.get_or_insert(e);
            }
        }
        return failed.map_or(Ok(()), |e| Err(e.into()));
    }
    let (seqs, now): (Vec<_>, Vec<_>) = jobs.into_iter().unzip();
    let done = || {
        let c = a.db();
        seqs.iter().try_for_each(|&seq| db::done_pending(&c, seq))
    };
    let token = match a.access_token(&s.http).await {
        Ok(t) => t,
        Err(e) if gmail::is_transient(&e) => return Ok(()),
        Err(e) => {
            done()?;
            return Err(e.into());
        }
    };
    let g = Gmail {
        http: &s.http,
        token: &token,
    };
    let msgs = db::message_ids(&a.db(), &now)?;
    let add_ids: Vec<&str> = add.iter().map(String::as_str).collect();
    let remove_ids: Vec<&str> = remove.iter().map(String::as_str).collect();
    match g.batch_modify(&msgs, &add_ids, &remove_ids).await {
        Ok(()) => Ok(done()?),
        Err(e) if gmail::is_transient(&e) => Ok(()),
        Err(e) => {
            done()?;
            for id in &now {
                refetch(&app, &a, &g, id).await;
            }
            Err(e.into())
        }
    }
}

/// Sends one label change to Gmail. Gmail moves threads in and out of Trash only through trash/untrash.
async fn apply_remote(
    g: &Gmail<'_>,
    id: &str,
    add: &[String],
    remove: &[String],
    trash: bool,
) -> anyhow::Result<()> {
    if trash {
        g.trash(id).await
    } else if remove.iter().any(|l| l == "TRASH") {
        let rest: Vec<String> = remove.iter().filter(|l| *l != "TRASH").cloned().collect();
        g.untrash(id).await?;
        g.modify(id, add, &rest).await
    } else {
        g.modify(id, add, remove).await
    }
}

/// Replaces the cached thread with Gmail's copy, undoing a local change Gmail didn't take.
async fn refetch<Rt: tauri::Runtime>(app: &AppHandle<Rt>, a: &Account, g: &Gmail<'_>, id: &str) {
    let full = db::is_full(&a.db(), id);
    if let Ok(t) = g.thread(id, full).await {
        let _ = db::upsert_thread(&mut a.db(), &t, full);
        let _ = app.emit(CHANGED, ());
    }
}

/// Sends changes made while Gmail couldn't be reached, oldest first. Stops at the first one that still can't get
/// through (the rest stay queued, in order); one Gmail refuses is dropped and its thread re-fetched.
async fn replay_pending(app: &AppHandle, a: &Account, g: &Gmail<'_>) -> anyhow::Result<()> {
    let _order = a.changes.lock().await;
    let ops = db::pending_ops(&a.db())?;
    for op in ops {
        match apply_remote(g, &op.thread, &op.add, &op.remove, op.trash).await {
            Ok(()) => db::done_pending(&a.db(), op.seq)?,
            Err(e) if gmail::is_transient(&e) => return Err(e),
            Err(_) => {
                db::done_pending(&a.db(), op.seq)?;
                if !db::has_pending(&a.db(), &op.thread) {
                    refetch(app, a, g, &op.thread).await;
                }
            }
        }
    }
    Ok(())
}

#[derive(Serialize)]
struct SearchPage {
    rows: Vec<db::ThreadRow>,
    next: Option<String>,
    local: bool,
    oldest: Option<i64>,
}

async fn account_search<Rt: tauri::Runtime>(
    s: &State,
    app: &AppHandle<Rt>,
    a: &Account,
    query: &str,
    cursor: Option<&str>,
) -> anyhow::Result<SearchPage> {
    let local = s.demo || a.imap.is_some();
    let (mut rows, next, oldest) = if local {
        let offset = cursor.unwrap_or("0").parse::<u32>()?;
        let c = a.db();
        let (rows, next) = db::search_local_page(&c, query, offset)?;
        let oldest = c.query_row("SELECT min(date) FROM threads WHERE live = 1", [], |r| {
            r.get(0)
        })?;
        (rows, next, oldest)
    } else {
        let token = a.access_token(&s.http).await?;
        let g = Gmail {
            http: &s.http,
            token: &token,
        };
        let (ids, next) = g
            .thread_page(query, None, cursor.unwrap_or_default())
            .await?;
        let mut missing = Vec::new();
        {
            let c = a.db();
            for id in &ids {
                if !db::has_thread(&c, id)? {
                    missing.push(id.clone());
                }
            }
        }
        fetch_threads(app, a, &g, missing).await?;
        let rows = db::threads_by_ids(&a.db(), &ids)?;
        anyhow::ensure!(
            rows.len() == ids.len(),
            "Some Gmail search results are missing. Retry this page."
        );
        (rows, next, None)
    };
    for row in &mut rows {
        row.account.clone_from(&a.email);
    }
    Ok(SearchPage {
        rows,
        next,
        local,
        oldest,
    })
}

#[tauri::command]
async fn search_page<Rt: tauri::Runtime>(
    s: tauri::State<'_, State>,
    app: AppHandle<Rt>,
    query: String,
    account: String,
    cursor: Option<String>,
) -> R<SearchPage> {
    let a = s.account(&account)?;
    Ok(account_search(&s, &app, &a, &query, cursor.as_deref()).await?)
}

/// Gmail search across the accounts in scope; results are cached locally and returned newest first.
#[tauri::command]
async fn search<Rt: tauri::Runtime>(
    s: tauri::State<'_, State>,
    app: AppHandle<Rt>,
    query: String,
    accounts: Option<Vec<String>>,
) -> R<Vec<db::ThreadRow>> {
    let mut rows = Vec::new();
    for a in s.scope(accounts.as_deref())? {
        rows.extend(account_search(&s, &app, &a, &query, None).await?.rows);
    }
    rows.sort_by_key(|t| std::cmp::Reverse(t.date));
    Ok(rows)
}

/// Splits a header address list on commas outside quotes and angle brackets.
fn parse_addresses(list: &str) -> Vec<(String, String)> {
    let (mut parts, mut cur, mut quoted, mut angled) = (Vec::new(), String::new(), false, false);
    for c in list.chars() {
        match c {
            '"' => quoted = !quoted,
            '<' => angled = true,
            '>' => angled = false,
            ',' if !quoted && !angled => {
                parts.push(std::mem::take(&mut cur));
                continue;
            }
            _ => {}
        }
        cur.push(c);
    }
    parts.push(cur);
    parts
        .iter()
        .filter_map(|p| {
            let p = p.trim();
            match p.split_once('<') {
                Some((name, rest)) => Some((
                    name.trim().trim_matches('"').to_string(),
                    rest.trim_end_matches('>').trim().to_string(),
                )),
                None if p.contains('@') => Some((String::new(), p.to_string())),
                None => None,
            }
        })
        .collect()
}

fn address(list: &str) -> Address<'static> {
    Address::new_list(
        parse_addresses(list)
            .into_iter()
            .map(|(n, e)| Address::new_address((!n.is_empty()).then_some(n), e))
            .collect(),
    )
}

fn bare_ids(s: &str) -> Vec<String> {
    s.split_whitespace()
        .map(|id| id.trim_matches(['<', '>']).to_string())
        .filter(|id| !id.is_empty())
        .collect()
}

#[derive(Serialize, Deserialize, Default)]
struct Draft {
    to: String,
    #[serde(default)]
    cc: String,
    #[serde(default)]
    bcc: String,
    subject: String,
    body: String,
    thread_id: Option<String>,
    in_reply_to: Option<String>,
    references: Option<String>,
    /// Display name for the From header (Settings → Accounts → Sender's name).
    from_name: Option<String>,
    /// HTML version of `body` (sent as multipart/alternative); set when an HTML signature is used.
    html: Option<String>,
    #[serde(default)]
    attachments: Vec<OutgoingFile>,
    /// An invite answer's iCalendar REPLY, sent beside the text as `text/calendar; method=REPLY`.
    #[serde(skip)]
    calendar: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct OutgoingFile {
    name: String,
    mime: String,
    /// Standard base64.
    data: String,
}

/// Gmail rejects messages over 25 MB; base64 makes the sent size about a third bigger than this.
const MAX_ATTACHMENTS: usize = 25 * 1024 * 1024;

/// RFC 5322 message for a draft or a send.
fn build_message(from: String, draft: &Draft) -> anyhow::Result<Vec<u8>> {
    let from_name = draft
        .from_name
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty());
    // Our own Message-ID: mail-builder's default ends in this Mac's hostname, which recipients would see.
    let mut id = [0u8; 16];
    getrandom::fill(&mut id)?;
    let domain = from.rsplit_once('@').map_or("gmail.com", |(_, d)| d);
    let message_id = format!(
        "{}@{domain}",
        id.iter().map(|b| format!("{b:02x}")).collect::<String>()
    );
    let mut msg = MessageBuilder::new()
        .message_id(message_id)
        .from(Address::new_address(
            from_name.map(str::to_string),
            from.clone(),
        ))
        .subject(draft.subject.clone());
    msg = match &draft.calendar {
        Some(ics) => msg.body(MimePart::new(
            "multipart/alternative",
            vec![
                MimePart::new("text/plain", draft.body.as_str()),
                MimePart::new(
                    ContentType::new("text/calendar")
                        .attribute("method", "REPLY")
                        .attribute("charset", "utf-8"),
                    ics.as_str(),
                ),
            ],
        )),
        None => msg.text_body(draft.body.clone()),
    };
    // Drafts may be saved before any recipient is added.
    if !parse_addresses(&draft.to).is_empty() {
        msg = msg.to(address(&draft.to));
    }
    if let Some(html) = draft.html.as_deref().filter(|h| !h.trim().is_empty()) {
        msg = msg.html_body(html.to_string());
    }
    if !parse_addresses(&draft.cc).is_empty() {
        msg = msg.cc(address(&draft.cc));
    }
    // Gmail strips Bcc from what recipients see and still delivers to those addresses.
    if !parse_addresses(&draft.bcc).is_empty() {
        msg = msg.bcc(address(&draft.bcc));
    }
    if let Some(parent) = draft
        .in_reply_to
        .as_deref()
        .map(bare_ids)
        .filter(|v| !v.is_empty())
    {
        let mut refs = bare_ids(draft.references.as_deref().unwrap_or_default());
        refs.extend(
            parent
                .iter()
                .filter(|p| !refs.contains(p))
                .cloned()
                .collect::<Vec<_>>(),
        );
        msg = msg
            .in_reply_to(MessageId::new_list(parent.into_iter()))
            .references(MessageId::new_list(refs.into_iter()));
    }
    let mut total = 0;
    for f in &draft.attachments {
        let bytes = STANDARD.decode(&f.data)?;
        total += bytes.len();
        let mime = if f.mime.is_empty() {
            "application/octet-stream"
        } else {
            &f.mime
        };
        msg = msg.attachment(mime.to_string(), f.name.clone(), bytes);
    }
    if total > MAX_ATTACHMENTS {
        anyhow::bail!("Attachments are over Gmail's 25 MB limit");
    }
    Ok(msg.write_to_vec()?)
}

/// Sends a message; with `draft_id`, sends that Gmail draft (which also removes it from Drafts).
#[tauri::command]
async fn send(
    app: AppHandle,
    s: tauri::State<'_, State>,
    account: String,
    draft: Draft,
    draft_id: Option<String>,
) -> R<()> {
    if !has_recipients(&draft) {
        return Err(anyhow::anyhow!("Add at least one recipient").into());
    }
    let a = s.account(&account)?;
    {
        let _drafts = a.drafts.lock().await;
        db::ensure_unscheduled(&a.db(), draft_id.as_deref())?;
        deliver(&s, &a, &draft, draft_id.as_deref()).await?;
    }
    refresh_after_send(&app, &a, &draft).await;
    spawn_sync(&app);
    Ok(())
}

/// Fetches a reply's conversation again once it's sent, so the open view swaps the draft for the sent email at once
/// rather than at the next sync. New conversations and IMAP accounts come in with the sync that follows a send.
async fn refresh_after_send<Rt: tauri::Runtime>(app: &AppHandle<Rt>, a: &Account, draft: &Draft) {
    let s = app.state::<State>();
    if s.demo || a.imap.is_some() {
        return;
    }
    let Some(id) = draft.thread_id.as_deref().filter(|id| !id.is_empty()) else {
        return;
    };
    let Ok(token) = a.access_token(&s.http).await else {
        return;
    };
    let g = Gmail {
        http: &s.http,
        token: &token,
    };
    refetch(app, a, &g, id).await;
}

/// Sends through Gmail; a saved draft goes out with `drafts.send`, which also removes it from Drafts.
async fn deliver(
    s: &State,
    a: &Arc<Account>,
    draft: &Draft,
    draft_id: Option<&str>,
) -> anyhow::Result<()> {
    if s.demo {
        // shortcut: demo sends are accepted but not added to the mailbox; add a local Sent copy if testing threading.
        return Ok(());
    }
    if let Some(cfg) = &a.imap {
        return deliver_imap(a, cfg, draft, draft_id).await;
    }
    let raw = build_message(a.email.clone(), draft)?;
    let token = a.access_token(&s.http).await?;
    let g = Gmail {
        http: &s.http,
        token: &token,
    };
    match draft_id.filter(|id| !id.is_empty()) {
        Some(id) => g.send_draft(id, &raw, draft.thread_id.as_deref()).await,
        None => g.send(&raw, draft.thread_id.as_deref()).await,
    }
}

/// Sends over SMTP, then files a copy in Sent (IMAP servers don't) and deletes the draft it came from.
async fn deliver_imap(
    a: &Arc<Account>,
    cfg: &imap::Config,
    draft: &Draft,
    draft_id: Option<&str>,
) -> anyhow::Result<()> {
    let raw = build_message(a.email.clone(), draft)?;
    let to: Vec<String> = [&draft.to, &draft.cc, &draft.bcc]
        .into_iter()
        .flat_map(|list| parse_addresses(list))
        .map(|(_, address)| address)
        .collect();
    let password = auth::password(&a.email)?;
    imap::send(cfg, &password, &a.email, &to, &imap::without_bcc(&raw)).await?;
    // The email is out, so this returns now and a scheduled send is marked done at once. Filing it takes a while with
    // big files; a send still claimed when Shift quits goes out again at launch, and SMTP can't tell it's a repeat.
    // A failure filing it mustn't report the send as failed either, which would invite sending it again.
    let (a, cfg, draft_id) = (Arc::clone(a), cfg.clone(), draft_id.map(str::to_owned));
    tauri::async_runtime::spawn(async move {
        let filed = async {
            let mut s = imap::connect(&cfg, &password).await?;
            imap::append(&mut s, &a, "SENT", "(\\Seen)", &raw).await?;
            if let Some(id) = draft_id.filter(|id| !id.is_empty()) {
                imap::remove_by_msgid(&mut s, &a, "DRAFT", &id).await?;
            }
            let _ = s.logout().await;
            anyhow::Ok(())
        }
        .await;
        if let Err(e) = filed {
            eprintln!("{}: sent, but couldn't file it in Sent: {e:#}", a.email);
        }
    });
    Ok(())
}

/// Answers the invite in `message` (`ACCEPTED`, `TENTATIVE` or `DECLINED`) with an email to its organizer, which
/// their calendar reads. Recorded first so the reader shows it at once, and forgotten again if sending fails.
#[tauri::command]
async fn rsvp(
    app: AppHandle,
    s: tauri::State<'_, State>,
    account: String,
    message: String,
    status: String,
    from_name: Option<String>,
) -> R<()> {
    let a = s.account(&account)?;
    let (ics, thread_id, message_id, refs) = db::invite_source(&a.db(), &message)?;
    let name = from_name.as_deref().map(str::trim).unwrap_or_default();
    let reply = invite::reply(&ics, &a.email, name, &status, jiff::Timestamp::now())
        .ok_or_else(|| anyhow::anyhow!("Couldn't read this invite's organizer"))?;
    let before = db::rsvp(&a.db(), &reply.uid)?;
    db::set_rsvp(&a.db(), &reply.uid, Some(&(reply.sequence, status.clone())))?;
    let _ = app.emit(CHANGED, ());
    let who = if name.is_empty() { &a.email } else { name };
    let (verb, line) = match status.as_str() {
        "ACCEPTED" => ("Accepted", "accepted"),
        "TENTATIVE" => ("Tentative", "tentatively accepted"),
        _ => ("Declined", "declined"),
    };
    let draft = Draft {
        to: reply.to,
        subject: format!("{verb}: {}", reply.summary),
        body: format!("{who} has {line} this invitation."),
        thread_id: Some(thread_id),
        in_reply_to: Some(message_id),
        references: Some(refs),
        from_name,
        calendar: Some(reply.ics),
        ..Draft::default()
    };
    if let Err(e) = deliver(&s, &a, &draft, None).await {
        db::set_rsvp(&a.db(), &reply.uid, before.as_ref())?;
        let _ = app.emit(CHANGED, ());
        return Err(e.into());
    }
    spawn_sync(&app);
    Ok(())
}

/// Unsubscribes from the list that sent `message`: one-click when the sender allows it, otherwise by emailing the
/// address it gives. Returns `"done"`, or `"opened"` when only a web page can do it and it was opened in the browser.
#[tauri::command]
async fn unsubscribe(
    app: AppHandle,
    s: tauri::State<'_, State>,
    account: String,
    message: String,
) -> R<String> {
    let a = s.account(&account)?;
    let target = db::unsubscribe(&a.db(), &message)?;
    if let Some(url) = target.strip_prefix("POST ") {
        if !s.demo {
            s.http
                .post(url)
                .form(&[("List-Unsubscribe", "One-Click")])
                .send()
                .await?
                .error_for_status()?;
        }
    } else if target
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("mailto:"))
    {
        let (to, subject, body) = unsubscribe::mailto(&target);
        let draft = Draft {
            to,
            subject: if subject.is_empty() {
                "Unsubscribe".into()
            } else {
                subject
            },
            body: if body.is_empty() {
                "Unsubscribe".into()
            } else {
                body
            },
            ..Draft::default()
        };
        deliver(&s, &a, &draft, None).await?;
        spawn_sync(&app);
    } else {
        tauri_plugin_opener::open_url(&target, None::<&str>)?;
        return Ok("opened".into());
    }
    Ok("done".into())
}

fn has_recipients(d: &Draft) -> bool {
    [&d.to, &d.cc, &d.bcc]
        .iter()
        .any(|l| !parse_addresses(l).is_empty())
}

/// Send later: Gmail's API has no scheduled send, so the email waits here (and in Gmail Drafts) and the sync loop
/// sends it once due. `draft` is a `Draft`; `ui` is opaque data the composer uses to reopen it.
#[tauri::command]
async fn schedule_send<Rt: tauri::Runtime>(
    app: AppHandle<Rt>,
    s: tauri::State<'_, State>,
    account: String,
    draft: serde_json::Value,
    draft_id: Option<String>,
    send_at: i64,
    ui: serde_json::Value,
) -> R<i64> {
    if !has_recipients(&serde_json::from_value::<Draft>(draft.clone())?) {
        return Err(anyhow::anyhow!("Add at least one recipient").into());
    }
    // Sending a saved draft is safe to retry (Gmail answers 404 once it's gone out); a raw send isn't, so a lost reply
    // could send it twice. The composer saves first; without a draft id that save failed.
    let Some(draft_id) = draft_id.as_deref().filter(|id| !id.is_empty()) else {
        return Err(anyhow::anyhow!(
            "Couldn't save it to Drafts first, so it isn't scheduled. Check your connection and try again"
        )
        .into());
    };
    let a = s.account(&account)?;
    let _drafts = a.drafts.lock().await;
    let server = sender::wanted(
        &settings::load(&s.dir),
        a.imap.is_none(),
        s.demo,
        send_at,
        now_ms(),
    );
    let id = db::add_scheduled(&a.db(), Some(draft_id), send_at, &draft, &ui, server)?;
    if server && let Err(e) = sender::put(&s.http, &a.email, draft_id, send_at, false).await {
        db::reschedule(&a.db(), id, None, false)?;
        return Err(e.into());
    }
    let _ = app.emit(CHANGED, ());
    send_when_due(&app, account, send_at);
    Ok(id)
}

/// The Gmail draft in `thread`, as (draft id, message id, Bcc), so the composer can reopen and keep editing it.
#[tauri::command]
async fn find_draft(
    s: tauri::State<'_, State>,
    account: String,
    thread: String,
) -> R<Option<(String, String, String)>> {
    let a = s.account(&account)?;
    // Demo drafts have no Gmail draft; the thread id stands in for the draft id.
    if s.demo {
        let last = db::messages(&a.db(), &thread)?.pop();
        return Ok(last.map(|m| (thread, m.id, String::new())));
    }
    if a.imap.is_some() {
        return Ok(imap::draft_in(&a.db(), &thread)?);
    }
    let token = a.access_token(&s.http).await?;
    let g = Gmail {
        http: &s.http,
        token: &token,
    };
    let Some(d) = g.draft_in_thread(&thread).await? else {
        return Ok(None);
    };
    let bcc = g.draft_bcc(&d.id).await?;
    Ok(Some((d.id, d.message.id, bcc)))
}

/// Runs `account`'s due sends at `at` (ms), so a short wait (undo send) doesn't depend on the sync interval.
/// The sync loop still sends anything this misses, for example after a restart.
fn send_when_due<Rt: tauri::Runtime>(app: &AppHandle<Rt>, account: String, at: i64) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let wait = at - now_ms();
        if wait > 0 {
            tokio::time::sleep(Duration::from_millis(wait as u64)).await;
        }
        let Ok(a) = app.state::<State>().account(&account) else {
            return;
        };
        if let Err(e) = send_due(&app, &a).await {
            let _ = app.emit("sync-error", format!("{}: {e:#}", a.email));
        }
        // The sent email (a new conversation, or one in an IMAP account) shows without waiting for the next tick.
        let _ = app.emit(SYNC_REQUESTED, ());
    });
}

/// Takes a scheduled email back into the composer: its schedule is dropped and its files returned.
#[tauri::command]
async fn take_scheduled(
    s: tauri::State<'_, State>,
    account: String,
    id: i64,
) -> R<serde_json::Value> {
    let a = s.account(&account)?;
    let _drafts = a.drafts.lock().await;
    change_server_schedule(&s, &a, id, None).await?;
    Ok(db::take_scheduled(&mut a.db(), id)?)
}

async fn change_server_schedule(
    s: &State,
    a: &Account,
    id: i64,
    send_at: Option<i64>,
) -> anyhow::Result<bool> {
    let (draft_id, registered) = db::schedule_target(&a.db(), id)?;
    let Some(draft_id) = draft_id else {
        return Ok(false);
    };
    if s.demo || a.imap.is_some() {
        return Ok(false);
    }
    let prefs = settings::load(&s.dir);
    let existing = registered.unwrap_or_else(|| sender::enabled(&prefs));
    if let Some(at) = send_at.filter(|at| sender::wanted(&prefs, true, false, *at, now_ms())) {
        sender::put(&s.http, &a.email, &draft_id, at, existing).await?;
        return Ok(true);
    }
    if existing {
        sender::cancel(&s.http, &a.email, &draft_id).await?;
    }
    Ok(false)
}

#[tauri::command(async)]
fn scheduled(s: tauri::State<State>, accounts: Option<Vec<String>>) -> R<Vec<db::ScheduledRow>> {
    let mut all = Vec::new();
    for a in s.scope(accounts.as_deref())? {
        all.extend(
            db::scheduled(&a.db(), None)?
                .into_iter()
                .map(|r| db::ScheduledRow {
                    account: a.email.clone(),
                    ..r
                }),
        );
    }
    all.sort_by_key(|r| r.send_at);
    Ok(all)
}

/// New send time (milliseconds), or `None` to cancel the schedule and keep the draft.
#[tauri::command]
async fn reschedule(
    app: AppHandle,
    s: tauri::State<'_, State>,
    account: String,
    id: i64,
    send_at: Option<i64>,
) -> R<()> {
    let a = s.account(&account)?;
    let _drafts = a.drafts.lock().await;
    let server = change_server_schedule(&s, &a, id, send_at).await?;
    db::reschedule(&a.db(), id, send_at, server)?;
    let _ = app.emit(CHANGED, ());
    if let Some(at) = send_at {
        send_when_due(&app, account, at);
    }
    Ok(())
}

/// Sends what's due. A draft deleted or sent elsewhere (404) is dropped; other failures retry on the next tick.
// shortcut: IMAP accounts (and Gmail with composer.sendLaterServer off) only send while Shift is running; the sender Worker would need SMTP to cover IMAP.
async fn send_due<Rt: tauri::Runtime>(app: &AppHandle<Rt>, a: &Arc<Account>) -> anyhow::Result<()> {
    // Another sync is already sending; it reads the due rows again before letting go, so nothing is skipped.
    let Ok(_sending) = a.sending.try_lock() else {
        return Ok(());
    };
    let s = app.state::<State>();
    // One email that fails (a bad address, a file too big) mustn't hold up the others: each is tried, and the first
    // error is reported once the rest have gone.
    let mut first_error = None;
    let mut tried = std::collections::HashSet::new();
    // Again until nothing new is due: an Undo send that fell due while a big one uploaded goes now, not next tick.
    loop {
        let now = now_ms();
        let due: Vec<_> = db::scheduled(&a.db(), Some(now))?
            .into_iter()
            .filter(|r| tried.insert(r.id))
            .collect();
        if due.is_empty() {
            break;
        }
        for r in due {
            // Claimed first: from here a cancel is refused instead of racing the send. Skipped if it was cancelled or
            // moved later while earlier ones went out.
            {
                let _drafts = a.drafts.lock().await;
                if !db::claim(&a.db(), r.id, now)? {
                    continue;
                }
            }
            let _ = app.emit(CHANGED, ());
            let draft = serde_json::from_value::<Draft>(r.draft);
            let result = match &draft {
                Ok(d) => deliver(&s, a, d, r.draft_id.as_deref()).await,
                Err(e) => Err(anyhow::anyhow!("{e}")),
            };
            match result {
                Ok(()) => {
                    db::finish_scheduled(&a.db(), r.id)?;
                    if let Ok(d) = &draft {
                        refresh_after_send(app, a, d).await;
                    }
                    let _ = app.emit("scheduled-sent", ());
                }
                // The draft was sent or deleted elsewhere, or by an earlier attempt whose answer was lost.
                Err(e) if gmail::is_not_found(&e) => db::finish_scheduled(&a.db(), r.id)?,
                Err(e) => {
                    db::release(&a.db(), r.id, &format!("{e:#}"))?;
                    let _ = app.emit(CHANGED, ());
                    first_error.get_or_insert(e);
                    continue;
                }
            }
            let _ = app.emit(CHANGED, ());
        }
    }
    first_error.map_or(Ok(()), Err)
}

/// Saves the composer to Gmail Drafts (so it follows you to other devices); returns the draft id and, when Gmail or the
/// composer names it, the conversation.
#[tauri::command]
async fn save_draft(
    s: tauri::State<'_, State>,
    account: String,
    draft: Draft,
    draft_id: Option<String>,
) -> R<(String, Option<String>)> {
    let a = s.account(&account)?;
    let _drafts = a.drafts.lock().await;
    db::ensure_unscheduled(&a.db(), draft_id.as_deref())?;
    if s.demo {
        let id = draft_id.unwrap_or_else(|| "demo-draft".into());
        return Ok((id, draft.thread_id));
    }
    let raw = build_message(a.email.clone(), &draft)?;
    if let Some(cfg) = &a.imap {
        let id =
            imap::message_id(&raw).ok_or_else(|| anyhow::anyhow!("Couldn't save the draft"))?;
        let mut session = imap_session(&a, cfg).await?;
        imap::append(&mut session, &a, "DRAFT", "(\\Draft \\Seen)", &raw).await?;
        // After the new copy is in, so a failure here leaves two drafts rather than none.
        if let Some(old) = draft_id.as_deref().filter(|id| !id.is_empty()) {
            imap::remove_by_msgid(&mut session, &a, "DRAFT", old).await?;
        }
        let _ = session.logout().await;
        // IMAP finds drafts in the local cache, so offline lookups don't need the conversation.
        return Ok((id, None));
    }
    let token = a.access_token(&s.http).await?;
    let saved = Gmail {
        http: &s.http,
        token: &token,
    }
    .save_draft(
        draft_id.as_deref().filter(|id| !id.is_empty()),
        &raw,
        draft.thread_id.as_deref(),
    )
    .await?;
    Ok(saved)
}

#[tauri::command]
async fn delete_draft<Rt: tauri::Runtime>(
    app: AppHandle<Rt>,
    s: tauri::State<'_, State>,
    account: String,
    draft_id: String,
) -> R<()> {
    if draft_id.is_empty() {
        return Ok(());
    }
    let a = s.account(&account)?;
    let _drafts = a.drafts.lock().await;
    db::ensure_unscheduled(&a.db(), Some(&draft_id))?;
    if s.demo {
        db::delete_thread(&a.db(), &draft_id)?;
        let _ = app.emit(CHANGED, ());
        return Ok(());
    }
    if let Some(cfg) = &a.imap {
        let mut session = imap_session(&a, cfg).await?;
        imap::remove_by_msgid(&mut session, &a, "DRAFT", &draft_id).await?;
        let _ = session.logout().await;
        let _ = app.emit(CHANGED, ());
        return Ok(());
    }
    let token = a.access_token(&s.http).await?;
    let g = Gmail {
        http: &s.http,
        token: &token,
    };
    discard_draft(&a, &g, &draft_id).await?;
    let _ = app.emit(CHANGED, ());
    Ok(())
}

/// Deletes a Gmail draft and brings its conversation in the cache up to date, so Drafts drops it now rather than on
/// the next sync: a draft on its own leaves no thread behind, a reply draft leaves the conversation without it.
async fn discard_draft(a: &Account, g: &Gmail<'_>, draft_id: &str) -> anyhow::Result<()> {
    let thread = g.draft_thread(draft_id).await?;
    g.delete_draft(draft_id).await?;
    let full = db::is_full(&a.db(), &thread);
    match g.thread(&thread, full).await {
        Ok(t) => db::upsert_thread(&mut a.db(), &t, full),
        Err(e) if gmail::is_not_found(&e) => db::delete_thread(&a.db(), &thread),
        Err(e) => Err(e),
    }
}

/// An attachment's filename and bytes: from the cache when Gmail sent them inline, else fetched on demand.
async fn attachment_bytes(
    s: &State,
    account: &str,
    message: &str,
    idx: i64,
) -> anyhow::Result<(String, Vec<u8>)> {
    let a = s.account(account)?;
    let (name, data, id) = db::attachment_source(&a.db(), message, idx)?;
    if let Some(data) = data {
        return Ok((name, data));
    }
    let Some(id) = id.filter(|_| !s.demo) else {
        anyhow::bail!("This attachment has no data");
    };
    let token = a.access_token(&s.http).await?;
    let bytes = Gmail {
        http: &s.http,
        token: &token,
    }
    .attachment(message, &id)
    .await?;
    Ok((name, bytes))
}

/// Standard base64, for inline images and forwarding.
#[tauri::command]
async fn attachment_data(
    s: tauri::State<'_, State>,
    account: String,
    message: String,
    idx: i64,
) -> R<String> {
    let (_, bytes) = attachment_bytes(&s, &account, &message, idx).await?;
    Ok(STANDARD.encode(bytes))
}

/// The attachment's name reduced to a plain file name, so it can't point outside the folder.
fn is_format_char(c: char) -> bool {
    matches!(c, '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2069}' | '\u{FEFF}')
}

fn safe_filename(name: &str) -> String {
    let name: String = name
        .chars()
        .map(|c| {
            // Bidi overrides (U+202E…) and other format characters can make "gpj.exe" read as "exe.jpg".
            if "/\\:".contains(c) || c.is_control() || is_format_char(c) {
                '_'
            } else {
                c
            }
        })
        .collect();
    let name = name.trim().trim_start_matches('.');
    if name.is_empty() {
        "attachment".into()
    } else {
        name.into()
    }
}

/// `dir/name`, or `dir/name (2).ext` and so on when that file already exists.
/// Writes a downloaded attachment under a free name and marks it as from the internet, as browsers do. With the
/// quarantine flag, Gatekeeper checks apps (also ones unzipped from it) and Office opens macro files in Protected View.
/// Returns the saved path and whether the quarantine flag was set.
/// Whether macOS will check the file before it runs (it carries `com.apple.quarantine`).
fn quarantine_flag(path: &Path) -> bool {
    std::process::Command::new("/usr/bin/xattr")
        .args(["-p", "com.apple.quarantine"])
        .arg(path)
        .output()
        .is_ok_and(|o| o.status.success())
}

fn write_download(dir: &Path, name: &str, bytes: &[u8]) -> anyhow::Result<(PathBuf, bool)> {
    use std::io::Write;
    let mut path = free_path(dir, name);
    // create_new: never follows a symlink or overwrites a file that appeared since free_path looked.
    let mut file = loop {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(f) => break f,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => path = free_path(dir, name),
            Err(e) => return Err(e.into()),
        }
    };
    file.write_all(bytes)?;
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let flag = format!("0081;{secs:x};Shift;");
    let quarantined = std::process::Command::new("/usr/bin/xattr")
        .args(["-w", "com.apple.quarantine", &flag])
        .arg(&path)
        .status()
        .is_ok_and(|s| s.success());
    if !quarantined {
        eprintln!("couldn't set the quarantine flag on {}", path.display());
    }
    Ok((path, quarantined))
}

#[expect(
    clippy::unwrap_used,
    reason = "the range is endless, so find always returns a path"
)]
fn free_path(dir: &Path, name: &str) -> PathBuf {
    let p = Path::new(name);
    let (stem, ext) = (
        p.file_stem().and_then(|s| s.to_str()).unwrap_or(name),
        p.extension().and_then(|e| e.to_str()),
    );
    (1..)
        .map(|n| match (n, ext) {
            (1, _) => dir.join(name),
            (_, Some(ext)) => dir.join(format!("{stem} ({n}).{ext}")),
            (_, None) => dir.join(format!("{stem} ({n})")),
        })
        .find(|p| !p.exists())
        .unwrap()
}

/// Files that open in a viewer rather than run. Anything else (apps, scripts, installers) is revealed in Finder instead.
/// SVG is left out: it can carry scripts, and its default app may be a browser.
fn opens_directly(name: &str) -> bool {
    const SAFE: &[&str] = &[
        "pdf", "png", "jpg", "jpeg", "gif", "webp", "heic", "tif", "tiff", "bmp", "txt", "md",
        "csv", "rtf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "pages", "numbers", "key",
        "ics", "vcf", "mp3", "m4a", "wav", "mp4", "mov", "zip",
    ];
    Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| SAFE.contains(&e.to_lowercase().as_str()))
}

/// Saves an attachment to Downloads and opens it; returns the saved path.
#[tauri::command]
async fn open_attachment(
    app: AppHandle,
    s: tauri::State<'_, State>,
    account: String,
    message: String,
    idx: i64,
) -> R<String> {
    let key = (account.clone(), message.clone(), idx);
    let saved = s
        .opened
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&key)
        .cloned();
    let still_ours = |(p, q): &(PathBuf, bool)| p.exists() && (!q || quarantine_flag(p));
    let (path, quarantined) = match saved.filter(still_ours) {
        Some(found) => found,
        None => {
            let (name, bytes) = attachment_bytes(&s, &account, &message, idx).await?;
            let saved = write_download(&app.path().download_dir()?, &safe_filename(&name), &bytes)?;
            s.opened
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(key, saved.clone());
            saved
        }
    };
    let name = path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    // Without the flag macOS wouldn't check the file before it runs, so show it in Finder instead of opening it.
    if quarantined && opens_directly(&name) {
        tauri_plugin_opener::open_path(&path, None::<&str>)?;
    } else {
        tauri_plugin_opener::reveal_item_in_dir(&path)?;
    }
    Ok(path.display().to_string())
}

/// Where previewed attachments are written: a private cache folder, emptied at launch and after each preview.
fn preview_dir(app: &AppHandle) -> anyhow::Result<PathBuf> {
    Ok(app.path().app_cache_dir()?.join("previews"))
}

/// Shows an attachment in Quick Look without saving it to Downloads.
#[tauri::command]
async fn preview_attachment(
    app: AppHandle,
    s: tauri::State<'_, State>,
    account: String,
    message: String,
    idx: i64,
) -> R<()> {
    let (name, bytes) = attachment_bytes(&s, &account, &message, idx).await?;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    // A folder per preview keeps the file's own name, which Quick Look shows as the title.
    let dir = preview_dir(&app)?.join(nanos.to_string());
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(safe_filename(&name));
    std::fs::write(&path, bytes)?;
    // shortcut: qlmanage titles its window "[DEBUG] name" and runs as its own process; use QLPreviewPanel in-app if
    // that bothers anyone.
    let mut child = std::process::Command::new("/usr/bin/qlmanage")
        .arg("-p")
        .arg(&path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()?;
    std::thread::spawn(move || {
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(dir);
    });
    Ok(())
}

/// People you've emailed or heard from whose name or address contains `query`, most frequent first.
fn rank_contacts(headers: &[String], query: &str, me: &[String]) -> Vec<String> {
    let q = query.trim().to_lowercase();
    let mut seen: Vec<(String, String, usize)> = Vec::new(); // (email, best name, count)
    for (name, email) in headers.iter().flat_map(|h| parse_addresses(h)) {
        let key = email.to_lowercase();
        if me.iter().any(|m| m.eq_ignore_ascii_case(&key))
            || !(key.contains(&q) || name.to_lowercase().contains(&q))
        {
            continue;
        }
        match seen.iter_mut().find(|(e, _, _)| *e == key) {
            Some(entry) => {
                entry.2 += 1;
                if entry.1.is_empty() {
                    entry.1 = name;
                }
            }
            None => seen.push((key, name, 1)),
        }
    }
    seen.sort_by_key(|entry| std::cmp::Reverse(entry.2));
    seen.into_iter()
        .take(6)
        .map(|(email, name, _)| {
            if name.is_empty() {
                email
            } else {
                format!("{name} <{email}>")
            }
        })
        .collect()
}

#[tauri::command(async)]
fn suggest_contacts(s: tauri::State<State>, query: String) -> R<Vec<String>> {
    if query.trim().is_empty() {
        return Ok(Vec::new());
    }
    // Contacts come from every account, and none of your own addresses are suggested.
    let accounts = s.all();
    let mut headers = Vec::new();
    for a in &accounts {
        headers.extend(db::contact_headers(&a.db(), &query)?);
    }
    let me: Vec<String> = accounts.iter().map(|a| a.email.clone()).collect();
    Ok(rank_contacts(&headers, &query, &me))
}

#[tauri::command(async)]
fn search_local(
    s: tauri::State<State>,
    query: String,
    accounts: Option<Vec<String>>,
) -> R<Vec<db::ThreadRow>> {
    Ok(merged_threads(&s, accounts.as_deref(), 1000, |c| {
        db::search_local(c, &query)
    })?)
}

#[tauri::command(async)]
fn suggest_senders(
    s: tauri::State<State>,
    query: String,
    accounts: Option<Vec<String>>,
) -> R<Vec<String>> {
    let mut out: Vec<String> = Vec::new();
    for a in s.scope(accounts.as_deref())? {
        for sender in db::suggest_senders(&a.db(), &query)? {
            if !out.iter().any(|o| o.eq_ignore_ascii_case(&sender)) {
                out.push(sender);
            }
        }
    }
    out.truncate(5);
    Ok(out)
}

#[tauri::command]
fn get_settings(s: tauri::State<State>) -> serde_json::Value {
    settings::load(&s.dir)
}

#[tauri::command(async)]
fn set_settings(app: AppHandle, s: tauri::State<State>, value: serde_json::Value) -> R<()> {
    let had_sender = sender::enabled(&settings::load(&s.dir));
    settings::save(&s.dir, &value)?;
    // Turning it off takes the jobs and tokens off the server, so cancels made with it off can't leave one sending.
    if had_sender && !sender::enabled(&value) && !s.demo {
        let http = s.http.clone();
        let accounts: Vec<Arc<Account>> = s
            .accounts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter(|a| a.imap.is_none())
            .cloned()
            .collect();
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            for a in accounts {
                let _drafts = a.drafts.lock().await;
                // Turned back on while waiting: its jobs are wanted again.
                if sender::enabled(&settings::load(&app.state::<State>().dir)) {
                    return;
                }
                if let Err(e) = forget_server_jobs(&http, &a).await {
                    let _ = app.emit(
                        "sync-error",
                        format!(
                            "{}: couldn't turn off Send later on the server: {e:#}",
                            a.email
                        ),
                    );
                }
            }
        });
    }
    mcp::apply(&app);
    if cloud::wants_sync(s.demo, &value) {
        tauri::async_runtime::spawn(async move { cloud::sync(&app).await });
    }
    Ok(())
}

#[tauri::command(async)]
fn set_ai_key(s: tauri::State<State>, provider: String, key: String) -> R<()> {
    demo_has_no_ai(&s)?;
    Ok(settings::set_ai_key(&provider, &key)?)
}

#[tauri::command(async)]
fn has_ai_key(s: tauri::State<State>, provider: String) -> bool {
    !s.demo && settings::has_ai_key(&provider)
}

#[tauri::command(async)]
fn delete_ai_key(s: tauri::State<State>, provider: String) -> R<()> {
    demo_has_no_ai(&s)?;
    Ok(settings::delete_ai_key(&provider)?)
}

/// The two in-memory demo accounts, fresh every launch.
fn demo_accounts() -> anyhow::Result<Vec<Arc<Account>>> {
    let mut you = db::open(Path::new(":memory:"))?;
    demo::seed(&mut you)?;
    let mut work = db::open(Path::new(":memory:"))?;
    demo::seed_work(&mut work)?;
    Ok(vec![
        Account::new(demo::EMAIL.into(), you),
        Account::new(demo::WORK_EMAIL.into(), work),
    ])
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    if let Ok(mode) = std::env::var("SHIFT_ICLOUD_SELFTEST") {
        println!("{}", cloud::self_test(&mode));
        return;
    }
    let builder = tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_notification::init());
    #[cfg(target_os = "ios")]
    let builder = builder
        .plugin(tauri_plugin_web_auth::init())
        .plugin(tauri_plugin_phone::init());
    // The updater, window size and position, and the app menu are Mac-only; iOS has none of them.
    #[cfg(desktop)]
    let builder = builder
        .plugin(tauri_plugin_updater::Builder::new().build())
        // Size, position and full screen come back on launch; visibility doesn't, so a launch at login stays hidden.
        .plugin(
            tauri_plugin_window_state::Builder::new()
                .with_state_flags(
                    tauri_plugin_window_state::StateFlags::all()
                        - tauri_plugin_window_state::StateFlags::VISIBLE,
                )
                .build(),
        )
        .on_menu_event(|app, event| {
            if event.id() == CHECK_UPDATES {
                updates::check_now(app);
            } else if event.id() == OPEN_SETTINGS {
                let _ = app.emit(OPEN_SETTINGS, ());
            } else if event.id() == PASTE_PLAIN {
                #[cfg(target_os = "macos")]
                paste_plain();
            }
        });
    builder
        .setup(|app| {
            #[cfg(desktop)]
            app.set_menu(build_menu(app.handle())?)?;
            // The window is created hidden (tauri.conf.json) so a launch at login can stay in the Dock without a flash.
            if !std::env::args().any(|a| a == LAUNCHED_AT_LOGIN)
                && let Some(window) = app.get_webview_window("main")
            {
                window.show()?;
            }
            let demo = cfg!(feature = "demo") || std::env::var_os("SHIFT_DEMO").is_some();
            let dir = storage_dir(app.path().app_data_dir()?, demo)?;
            // The account databases (cached mail) live under here, so only this user may open it.
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if let Err(e) = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)) {
                    eprintln!("Couldn't restrict the app data folder: {e}");
                }
            }
            #[cfg(target_os = "macos")]
            allow_test_banner();
            // Previews left behind by a quit while Quick Look was open.
            if let Ok(dir) = preview_dir(app.handle()) {
                let _ = std::fs::remove_dir_all(dir);
            }
            // Rewrites a login item saved by 0.2.0 and earlier, which had no bundle id and showed as the developer's name.
            #[cfg(desktop)]
            if !demo && !cfg!(debug_assertions)
                && let Ok(item) = login_item(app.handle())
                && item.is_enabled().unwrap_or(false)
                && !std::fs::read_to_string(format!(
                    "{}/Library/LaunchAgents/Shift.plist",
                    std::env::var("HOME").unwrap_or_default()
                ))
                .unwrap_or_default()
                .contains(&app.config().identifier)
            {
                let _ = item.enable();
            }
            let (accounts, broken) = if demo {
                (demo_accounts()?, Vec::new())
            } else {
                std::fs::create_dir_all(dir.join("accounts"))?;
                if let Err(e) = migrate_single_account(&dir) {
                    eprintln!("Couldn't move the old single-account database: {e:#}");
                }
                load_accounts(&dir)?
            };
            app.manage(State {
                demo,
                broken,
                opened: Mutex::default(),
                dir,
                accounts: Mutex::new(accounts),
                // No overall deadline: a big attachment or send on a slow link would be cut off mid-body. These only
                // catch a dead connection; the upload path sets its own total timeout.
                http: reqwest::Client::builder()
                    .connect_timeout(Duration::from_secs(10))
                    .read_timeout(Duration::from_secs(60))
                    .build()?,
                ai_http: ai::client()?,
            });
            app.manage(mcp::Server::default());
            let s = app.state::<State>();
            cloud::init(demo, cloud::wants_sync(demo, &settings::load(&s.dir)));
            // After `cloud::init`, so the token is read from the Keychain iCloud sync uses.
            mcp::apply(app.handle());
            let onboarded = settings::load(&s.dir)["onboarding"]["done"].as_bool() == Some(true);
            if onboarded && !s.all().is_empty() {
                ask_to_notify(app.handle());
            }
            let handle = app.handle().clone();
            app.listen_any(SYNC_REQUESTED, move |_| spawn_sync(&handle));
            let handle = app.handle().clone();
            // shortcut: polls history on an interval; Gmail push (users.watch) needs a Pub/Sub backend.
            tauri::async_runtime::spawn(async move {
                loop {
                    sync(&handle).await;
                    let wait = settings::sync_seconds(&handle.state::<State>().dir);
                    tokio::time::sleep(Duration::from_secs(wait)).await;
                }
            });
            // shortcut: iOS runs a background refresh when it chooses (rarely for an app opened seldom, never after
            // the user force-quits it), so mail arriving in between waits; instant alerts need Gmail push and an APNs
            // server.
            #[cfg(target_os = "ios")]
            {
                use tauri_plugin_phone::PhoneExt;
                let handle = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    while handle.phone().next_refresh().await.is_ok() {
                        sync(&handle).await;
                        if let Err(e) = handle.phone().refresh_done(true) {
                            eprintln!("background refresh: {e}");
                        }
                    }
                });
            }
            app.manage(updates::Updates::default());
            updates::spawn_checks(app.handle());
            // A click on a new-mail notification brings Shift forward and opens what it announced. Set up before
            // the first notification: ones shown earlier report no clicks.
            {
                use tauri_plugin_notification::NotificationExt;
                // shortcut: Copy code is a Mac button only; register it on the phone too (and copy with UIPasteboard)
                // once the phone redesign lands.
                #[cfg(desktop)]
                {
                    use tauri_plugin_notification::{Action, ActionType};
                    app.notification().register_action_types(vec![
                        ActionType::builder(COPY_CODE_TYPE)
                            .actions(vec![Action::builder("copy-code", "Copy code").build()])
                            .build(),
                    ])?;
                }
                let handle = app.handle().clone();
                app.notification().on_action(move |action| {
                    let Some(extra) = action.notification().map(tauri_plugin_notification::ActiveNotification::extra) else {
                        return;
                    };
                    if action.action_id() == "copy-code" {
                        return copy_code_from_notification(&handle, extra);
                    }
                    if action.action_id() != "tap" {
                        return;
                    }
                    #[cfg(desktop)]
                    if let Some(window) = handle.get_webview_window("main") {
                        let _ = window.unminimize();
                        let _ = window.show();
                        let _ = window.set_focus();
                    }
                    let _ = handle.emit(
                        "open-from-notification",
                        serde_json::json!({ "account": extra.get("account"), "thread": extra.get("thread") }),
                    );
                })?;
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            status,
            add_account,
            guess_imap,
            add_imap_account,
            sign_out,
            sync_now,
            labels,
            threads,
            mark_all_read,
            restart_app,
            updates::pending_update,
            updates::check_update,
            updates::install_update,
            updates::cancel_update,
            ai_rewrite,
            ai_draft_reply,
            ai_labels,
            ai_undo_labels,
            ai_cleanup,
            open_at_login,
            set_open_at_login,
            ai_label_inbox,
            find_draft,
            load_more,
            quit_now,
            test_notification,
            allow_notifications,
            haptic,
            empty_mailbox,
            delete_forever,
            create_label,
            rename_label,
            set_label_color,
            delete_label,
            thread,
            modify,
            modify_many,
            search,
            send,
            rsvp,
            unsubscribe,
            get_settings,
            search_local,
            search_page,
            suggest_senders,
            suggest_contacts,
            save_draft,
            delete_draft,
            schedule_send,
            scheduled,
            take_scheduled,
            reschedule,
            attachment_data,
            open_attachment,
            preview_attachment,
            set_settings,
            cloud::cloud_status,
            cloud::set_cloud_sync,
            set_ai_key,
            has_ai_key,
            delete_ai_key,
            mcp::mcp_status,
            mcp::mcp_regenerate_token
        ])
        // The Mac convention for a mail app: closing the window hides it, and Shift keeps syncing and notifying
        // from the Dock. ⌘Q quits; a click on the Dock icon brings the window back.
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event
                && cfg!(target_os = "macos")
            {
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app, event| {
            // Let an unresponsive window quit, but give a responsive one time to save its draft.
            if let tauri::RunEvent::ExitRequested { code: None, api, .. } = &event
                && !QUIT_READY.load(std::sync::atomic::Ordering::SeqCst)
            {
                api.prevent_exit();
                let (started, saving) = tokio::sync::oneshot::channel();
                let listener = app.once("quit-save-started", move |_| {
                    let _ = started.send(());
                });
                let _ = app.emit("before-quit", ());
                let app = app.clone();
                tauri::async_runtime::spawn(async move {
                    if tokio::time::timeout(Duration::from_secs(5), saving).await.is_err() {
                        app.unlisten(listener);
                        quit_now(app);
                    }
                });
            }
            // iOS suspends the app, sync loop included, while it's in the background: catch up on return.
            #[cfg(mobile)]
            if let tauri::RunEvent::Resumed = event {
                spawn_sync(app);
            }
            #[cfg(target_os = "macos")]
            if let tauri::RunEvent::Reopen { .. } = event
                && let Some(window) = app.get_webview_window("main")
            {
                let _ = window.unminimize();
                let _ = window.show();
                let _ = window.set_focus();
            }
        });
}

/// Set once the window has saved its draft (or given up), so the next quit request goes through.
static QUIT_READY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The window's answer to `before-quit`: its draft is saved, quit now.
#[tauri::command]
fn quit_now(app: AppHandle) {
    QUIT_READY.store(true, std::sync::atomic::Ordering::SeqCst);
    app.exit(0);
}

#[cfg(test)]
mod tests {

    #[test]
    fn a_failed_last_page_can_be_retried_from_its_saved_cursor() {
        let c = db::open(Path::new(":memory:")).unwrap();
        let key = "more:INBOX";
        db::set_meta(&c, key, "older").unwrap();
        assert!(
            finish_older_page(&c, key, "", vec![("t".into(), anyhow::anyhow!("offline"))]).is_err()
        );
        assert_eq!(db::get_meta(&c, key).unwrap().as_deref(), Some("older"));
        finish_older_page(&c, key, "", vec![]).unwrap();
        assert_eq!(db::get_meta(&c, key).unwrap().as_deref(), Some("done"));
    }
    #[test]
    fn background_fetching_stays_under_gmails_quota() {
        // 6,000 units a minute per user; background work may use 60% of it at any interval.
        for secs in [15, 30, 60] {
            let per_minute = tick_budget(secs) * 60 / secs as i64;
            assert_eq!(per_minute, 3600, "{secs}s interval");
        }
        assert_eq!(tick_budget(900), tick_budget(60));
        let db = db::open(Path::new(":memory:")).unwrap();
        db.execute("INSERT INTO threads (id, subject, sender, snippet, date, count, full) VALUES ('f', '', '', '', 1, 1, 1)", []).unwrap();
        let ids = vec!["f".to_owned(), "m".to_owned()];
        assert_eq!(budgeted_fetches(&db, &ids, 0), (vec![], 0));
        assert_eq!(
            budgeted_fetches(&db, &ids, FULL_COST),
            (vec![("f".into(), true)], FULL_COST)
        );
        // A longer interval doesn't spend several minutes' worth in one burst.
        assert_eq!(tick_budget(300), 3600);
        assert_eq!(tick_budget(3600), 3600);
        assert!(
            tick_budget(15) >= FULL_COST,
            "even the shortest tick can fetch one full thread"
        );
    }
    use super::*;

    #[test]
    fn follow_ups_move_with_whoever_wrote_last() {
        let t = |labels: &[&[&str]]| -> gmail::Thread {
            let msgs: Vec<_> = labels
                .iter()
                .enumerate()
                .map(|(i, l)| serde_json::json!({ "id": format!("m{i}"), "labelIds": l }))
                .collect();
            serde_json::from_value(serde_json::json!({ "id": "t", "messages": msgs })).unwrap()
        };
        let has = |l: &str| vec![l.to_string()];
        assert_eq!(
            follow_up_move(&t(&[&["INBOX"], &["SENT"]]), &has("N"), "N", "W"),
            Some(("W", "N")),
            "my reply: now waiting"
        );
        assert_eq!(
            follow_up_move(&t(&[&["SENT"], &["INBOX"]]), &has("W"), "N", "W"),
            Some(("N", "W")),
            "their reply: my turn"
        );
        assert_eq!(
            follow_up_move(&t(&[&["INBOX"], &["DRAFT"]]), &has("N"), "N", "W"),
            None,
            "a draft isn't a reply"
        );
        assert_eq!(
            follow_up_move(&t(&[&["SENT"]]), &has("W"), "N", "W"),
            None,
            "still waiting"
        );
        assert_eq!(
            follow_up_move(&t(&[&["SENT"], &["INBOX"]]), &[], "N", "W"),
            Some(("N", "W")),
            "a reply to my email: my turn"
        );
        assert_eq!(
            follow_up_move(&t(&[&["INBOX"]]), &[], "N", "W"),
            None,
            "mail I never wrote in stays untracked"
        );
    }

    #[test]
    fn discarding_a_lone_draft_removes_its_thread_from_the_cache() {
        let a = Account::new(
            "me@example.com".into(),
            db::open(std::path::Path::new(":memory:")).unwrap(),
        );
        let draft: gmail::Thread =
            serde_json::from_value(serde_json::json!({ "id": "t9", "messages": [{
            "id": "m9", "labelIds": ["DRAFT"], "internalDate": "1",
            "payload": { "headers": [{ "name": "Subject", "value": "hi" }] } }] }))
            .unwrap();
        db::upsert_thread(&mut a.db(), &draft, false).unwrap();
        assert_eq!(db::threads(&a.db(), Some("DRAFT")).unwrap().len(), 1);
        tauri::async_runtime::block_on(async {
            let fake = fake_gmail::start(|req, _| {
                if req.path.starts_with("/gmail/v1/users/me/drafts/d1?") {
                    return (
                        200,
                        r#"{"id":"d1","message":{"id":"m9","threadId":"t9"}}"#.into(),
                    );
                }
                if req.path.contains("/threads/t9") {
                    return (404, "{}".into());
                }
                (200, "{}".into())
            });
            let http = reqwest::Client::new();
            let g = Gmail {
                http: &http,
                token: "t",
            };
            discard_draft(&a, &g, "d1").await.unwrap();
            assert!(
                fake.requests()
                    .iter()
                    .any(|r| r.method == "DELETE" && r.path == "/gmail/v1/users/me/drafts/d1")
            );
        });
        assert!(db::threads(&a.db(), Some("DRAFT")).unwrap().is_empty());
    }

    #[test]
    fn label_changes_stay_queued_until_gmail_answers() {
        let path = std::env::temp_dir().join(format!("shift-queue-{}.sqlite3", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let a = Account::new("me@example.com".into(), db::open(&path).unwrap());
        let archive = ["INBOX".to_string()];
        tauri::async_runtime::block_on(async {
            let received = Arc::new(tokio::sync::Notify::new());
            let waiting = received.clone();
            let (release, hold) = std::sync::mpsc::channel::<()>();
            let hold = Mutex::new(hold);
            let _fake = fake_gmail::start(move |req, _| {
                if req.path.contains("/threads/slow/") {
                    waiting.notify_one();
                    let _ = hold.lock().unwrap().recv();
                }
                if req.path.contains("/threads/gone/") {
                    return (404, "{}".into());
                }
                (200, "{}".into())
            });
            let http = reqwest::Client::new();
            let g = Gmail {
                http: &http,
                token: "t",
            };
            let send = |id: &'static str, seq| send_queued(&a, &g, seq, id, &[], &archive, false);

            // Cut off mid-request, as quitting would: still queued for the next sync.
            let seq = queue_change(&a, "slow", &[], &archive, false)
                .unwrap()
                .unwrap();
            tokio::select! {
                () = received.notified() => (),
                result = send("slow", seq) => panic!("request finished before the fake replied: {result:?}"),
            }
            drop(release);
            assert!(db::has_pending(&a.db(), "slow"));
            // A later change to that thread waits behind it rather than going out first.
            assert_eq!(
                queue_change(&a, "slow", &archive, &[], false).unwrap(),
                None
            );

            let seq = queue_change(&a, "ok", &[], &archive, false)
                .unwrap()
                .unwrap();
            send("ok", seq).await.unwrap();
            assert!(
                !db::has_pending(&a.db(), "ok"),
                "taken by Gmail, so off the queue"
            );

            let seq = queue_change(&a, "gone", &[], &archive, false)
                .unwrap()
                .unwrap();
            assert!(send("gone", seq).await.is_err());
            assert!(
                !db::has_pending(&a.db(), "gone"),
                "refused by Gmail, so off the queue"
            );
        });
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn the_demo_starts_separately_from_legacy_mail_and_saved_preferences() {
        let root = std::env::temp_dir().join(format!("shift-demo-{}", std::process::id()));
        let old = root.join("com.nicboada.mail");
        std::fs::create_dir_all(&old).unwrap();
        settings::save(
            &old,
            &serde_json::json!({"composer":{"signature":"Fixture"}}),
        )
        .unwrap();
        let app = root.join("au.com.talkk.shift");
        let demo = storage_dir(app.clone(), true).unwrap();
        assert!(!app.exists());
        assert_eq!(settings::load(&demo), serde_json::json!({}));
        assert!(require_live_account(true).is_err());
        assert!(!cloud::wants_sync(
            true,
            &serde_json::json!({"general":{"icloudSync":true}})
        ));
        assert_eq!(
            settings::load(&storage_dir(app, false).unwrap())["composer"]["signature"],
            "Fixture"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn account_files_are_safe_and_migration_moves_the_old_database() {
        let dir = std::env::temp_dir().join(format!("shift-accounts-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("accounts")).unwrap();
        assert_ne!(
            db_path(&dir, "nic+work@example.com"),
            db_path(&dir, "nic_work@example.com")
        );
        assert_eq!(
            db_path(&dir, "Nic@Example.com"),
            db_path(&dir, "nic@example.com")
        );
        assert!(
            db_path(&dir, "nic+work@example.com")
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("nic_work@example.com~")
        );
        assert_eq!(
            db_path(&dir, "../../etc").parent(),
            Some(dir.join("accounts").as_path())
        );
        let legacy = dir.join("accounts/nic_work@example.com.sqlite3");
        let conn = db::open(&legacy).unwrap();
        db::set_meta(&conn, "email", "nic+work@example.com").unwrap();
        drop(conn);
        let (existing, _) = load_accounts(&dir).unwrap();
        assert_eq!(
            existing[0].cache_path().unwrap(),
            legacy.canonicalize().unwrap()
        );
        assert_ne!(
            existing[0].cache_path().unwrap(),
            db_path(&dir, "nic_work@example.com")
        );
        drop(existing);
        // Signing in again while that file is set aside reuses it instead of adding a second copy of the account.
        assert_eq!(
            new_account_path(&dir, "nic+work@example.com").unwrap(),
            legacy
        );
        assert_ne!(
            new_account_path(&dir, "nic_work@example.com").unwrap(),
            legacy
        );
        std::fs::remove_file(legacy).unwrap();

        let old = db::open(&dir.join("mail.sqlite3")).unwrap();
        db::set_meta(&old, "email", "me@x.com").unwrap();
        drop(old);
        migrate_single_account(&dir).unwrap();
        assert!(!dir.join("mail.sqlite3").exists());
        std::fs::write(
            dir.join("accounts").join("bad@x.com.sqlite3"),
            b"not a database",
        )
        .unwrap();
        let (accounts, broken) = load_accounts(&dir).unwrap();
        assert_eq!(
            accounts
                .iter()
                .map(|a| a.email.as_str())
                .collect::<Vec<_>>(),
            ["me@x.com"]
        );
        assert_eq!(broken, ["bad@x.com"]);
        assert!(std::fs::read_dir(dir.join("accounts")).unwrap().any(|e| {
            e.unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("bad@x.com.sqlite3.broken-")
        }));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn parses_address_lists() {
        assert_eq!(
            parse_addresses(r#""Doe, Jane" <jane@x.com>, bob@y.com, Al <al@z.com>"#),
            vec![
                ("Doe, Jane".into(), "jane@x.com".into()),
                ("".into(), "bob@y.com".into()),
                ("Al".into(), "al@z.com".into())
            ]
        );
        assert!(parse_addresses("  ").is_empty());
    }

    #[test]
    fn ranks_contacts_by_frequency_and_skips_me() {
        let headers = [
            "Maya Chen <maya@x.com>".to_string(),
            "maya@x.com, Max <max@y.com>".to_string(),
            "Me <me@z.com>".to_string(),
        ];
        assert_eq!(
            rank_contacts(&headers, "ma", &["ME@z.com".into()]),
            ["Maya Chen <maya@x.com>", "Max <max@y.com>"]
        );
        assert!(rank_contacts(&headers, "nobody", &["me@z.com".into()]).is_empty());
    }

    #[test]
    fn drafts_build_without_recipients_and_keep_bcc() {
        let d = |to: &str, bcc: &str| Draft {
            to: to.into(),
            cc: String::new(),
            bcc: bcc.into(),
            subject: "s".into(),
            body: "b".into(),
            thread_id: None,
            in_reply_to: None,
            references: None,
            from_name: Some("Me".into()),
            ..Draft::default()
        };
        let empty =
            String::from_utf8(build_message("me@x.com".into(), &d("", "")).unwrap()).unwrap();
        assert!(!empty.contains("To:"), "{empty}");
        let bcc =
            String::from_utf8(build_message("me@x.com".into(), &d("a@x.com", "b@x.com")).unwrap())
                .unwrap();
        assert!(
            bcc.contains("Bcc: <b@x.com>") || bcc.contains("Bcc: b@x.com"),
            "{bcc}"
        );
        assert!(
            bcc.contains("From: \"Me\" <me@x.com>") || bcc.contains("From: Me <me@x.com>"),
            "{bcc}"
        );
    }

    #[test]
    fn attachments_are_added_and_size_capped() {
        let mut d = Draft {
            to: "a@x.com".into(),
            cc: String::new(),
            bcc: String::new(),
            subject: "s".into(),
            body: "see attached".into(),
            thread_id: None,
            in_reply_to: None,
            references: None,
            from_name: None,
            html: None,
            attachments: vec![OutgoingFile {
                name: "notes.txt".into(),
                mime: "text/plain".into(),
                data: STANDARD.encode("hello file"),
            }],
            calendar: None,
        };
        let raw = String::from_utf8(build_message("me@x.com".into(), &d).unwrap()).unwrap();
        assert!(raw.contains("multipart/mixed"), "{raw}");
        assert!(raw.contains("filename=\"notes.txt\""), "{raw}");
        assert!(raw.contains("see attached"), "{raw}");
        let id = raw.lines().find(|l| l.starts_with("Message-ID:")).unwrap();
        assert!(id.ends_with("@x.com>"), "{id}");
        d.attachments[0].data = STANDARD.encode(vec![0u8; MAX_ATTACHMENTS + 1]);
        assert!(build_message("me@x.com".into(), &d).is_err());
    }

    #[test]
    fn invite_answers_carry_a_calendar_reply_beside_the_text() {
        let d = Draft {
            to: "ella@x.com".into(),
            subject: "Accepted: Standup".into(),
            body: "Me has accepted this invitation.".into(),
            calendar: Some("BEGIN:VCALENDAR\r\nMETHOD:REPLY\r\nEND:VCALENDAR\r\n".into()),
            ..Draft::default()
        };
        let raw = String::from_utf8(build_message("me@x.com".into(), &d).unwrap()).unwrap();
        assert!(
            raw.contains("multipart/alternative")
                && raw.contains("Content-Type: text/calendar; method=\"REPLY\"")
                && raw.contains("METHOD:REPLY")
                && raw.contains("accepted this invitation"),
            "{raw}"
        );
    }

    #[test]
    fn downloads_get_a_free_name_and_the_quarantine_flag() {
        let dir = std::env::temp_dir().join(format!("shift-q-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (first, flagged) = write_download(&dir, "x.zip", b"one").unwrap();
        let (second, _) = write_download(&dir, "x.zip", b"two").unwrap();
        assert!(flagged, "the quarantine flag was set");
        assert_eq!(second, dir.join("x (2).zip"));
        assert_eq!(std::fs::read(&first).unwrap(), b"one");
        let flag = std::process::Command::new("/usr/bin/xattr")
            .args(["-p", "com.apple.quarantine"])
            .arg(&second)
            .output()
            .unwrap();
        assert!(String::from_utf8_lossy(&flag.stdout).contains(";Shift;"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn attachment_files_stay_in_their_folder() {
        assert_eq!(safe_filename("../../etc/passwd"), "_.._etc_passwd");
        assert_eq!(safe_filename(".hidden"), "hidden");
        assert_eq!(safe_filename("  "), "attachment");
        assert_eq!(safe_filename("invoice\u{202E}gpj.exe"), "invoice_gpj.exe");
        let dir = std::env::temp_dir().join(format!("shift-dl-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.pdf"), "x").unwrap();
        assert_eq!(free_path(&dir, "a.pdf"), dir.join("a (2).pdf"));
        assert_eq!(free_path(&dir, "b.pdf"), dir.join("b.pdf"));
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(opens_directly("Contract.PDF"));
        assert!(!opens_directly("invoice.pdf.command"));
        assert!(!opens_directly("noext"));
    }

    #[test]
    fn reply_headers_are_valid() {
        let raw = MessageBuilder::new()
            .from("me@x.com")
            .to(address("Doe <d@x.com>"))
            .subject("Re: hi")
            .in_reply_to(MessageId::new_list(bare_ids("<p@x>").into_iter()))
            .references(MessageId::new_list(bare_ids("<a@x> <p@x>").into_iter()))
            .text_body("body")
            .html_body("<b>body</b>")
            .write_to_string()
            .unwrap();
        assert!(raw.contains("multipart/alternative"), "{raw}");
        assert!(raw.contains("In-Reply-To: <p@x>"), "{raw}");
        assert!(raw.contains("References: <a@x> <p@x>"), "{raw}");
        assert!(
            raw.contains("To: \"Doe\" <d@x.com>") || raw.contains("To: Doe <d@x.com>"),
            "{raw}"
        );
    }

    #[test]
    fn references_that_already_end_with_the_parent_keep_it_once() {
        let draft = Draft {
            to: "d@x.com".into(),
            in_reply_to: Some("<p@x>".into()),
            references: Some("<a@x> <p@x>".into()),
            ..Draft::default()
        };
        let raw = String::from_utf8(build_message("me@x.com".into(), &draft).unwrap()).unwrap();
        assert!(raw.contains("References: <a@x> <p@x>\r\n"), "{raw}");
    }
}
