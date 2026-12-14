//! Sync of accounts and settings through iCloud: key-value storage for the settings and the account list, the
//! iCloud Keychain for sign-ins. `reconcile` is the pure merge; the rest moves its inputs and outputs in and out.

use crate::{Account, State, imap, settings};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};
use tauri::{AppHandle, Emitter, Manager};

/// Paths that never leave this Mac, and are kept when a remote section replaces the local one.
const DEVICE_ONLY: &[&str] = &[
    "general.icloudSync",
    "accessibility",
    "onboarding",
    "mcp",
    "composer.sendLaterServer",
];
const SETTINGS_PREFIX: &str = "settings.";
const ACCOUNTS_KEY: &str = "accounts";
const MARKER_TTL_MS: i64 = 30 * 24 * 60 * 60 * 1000;
/// Apple allows 1 MB for a key and 1 MB in all; stay under half of that for one value.
const MAX_VALUE: usize = 512 * 1024;
const MAX_TOTAL: usize = 1024 * 1024;
const UNAVAILABLE: &str = "Sign in to iCloud in System Settings to sync";
const AI_PROVIDERS: &[&str] = &[
    "anthropic",
    "openai",
    "google",
    "xai",
    "mistral",
    "openrouter",
    "ollama",
    "custom",
];

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Stamped {
    pub v: Value,
    pub t: i64,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Gmail,
    Imap,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Entry {
    pub email: String,
    pub kind: Kind,
    #[serde(default)]
    pub imap: Option<imap::Config>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Manifest {
    #[serde(default)]
    pub accounts: Vec<Entry>,
    /// Lower-cased email to when it was signed out.
    #[serde(default)]
    pub removed: BTreeMap<String, i64>,
}

/// What this Mac last synced, kept in `cloud-state.json`.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CloudState {
    /// By store key (`settings.<section>`): the value last synced and its time.
    #[serde(default)]
    pub sections: BTreeMap<String, Stamped>,
    #[serde(default)]
    pub manifest: Manifest,
    #[serde(default)]
    pub manifest_t: i64,
    /// Accounts signed out here since the last sync.
    #[serde(default)]
    pub signed_out: Vec<String>,
    #[serde(default)]
    pub last_sync: Option<i64>,
}

pub struct Input<'a> {
    pub settings: &'a Value,
    pub state: &'a CloudState,
    /// The store's string values by key.
    pub remote: &'a BTreeMap<String, String>,
    pub local: &'a [Entry],
    pub now: i64,
}

#[derive(Debug)]
pub struct Outcome {
    pub settings: Value,
    pub settings_changed: bool,
    pub uploads: BTreeMap<String, String>,
    pub state: CloudState,
    pub add: Vec<Entry>,
    pub remove: Vec<String>,
    pub errors: Vec<String>,
}

fn lower(email: &str) -> String {
    email.to_lowercase()
}

fn parse_stamped(raw: &str) -> Option<Stamped> {
    serde_json::from_str(raw).ok()
}

fn path_get<'a>(v: &'a Value, path: &[&str]) -> Option<&'a Value> {
    path.iter().try_fold(v, |v, k| v.get(k))
}

fn path_remove(v: &mut Value, path: &[&str]) {
    match path {
        [] => {}
        [last] => {
            if let Some(o) = v.as_object_mut() {
                o.remove(*last);
            }
        }
        [first, rest @ ..] => {
            if let Some(child) = v.get_mut(first) {
                path_remove(child, rest);
            }
        }
    }
}

fn path_set(v: &mut Value, path: &[&str], value: Value) {
    let Some((first, rest)) = path.split_first() else {
        return;
    };
    let Some(o) = v.as_object_mut() else { return };
    if rest.is_empty() {
        o.insert((*first).into(), value);
    } else {
        path_set(
            o.entry(*first)
                .or_insert_with(|| Value::Object(Default::default())),
            rest,
            value,
        );
    }
}

/// The device-only paths inside one top-level section, below the section name.
fn device_paths(section: &str) -> impl Iterator<Item = Vec<&'static str>> {
    DEVICE_ONLY.iter().filter_map(move |p| {
        let mut parts = p.split('.');
        (parts.next() == Some(section)).then(|| parts.collect::<Vec<_>>())
    })
}

fn is_device_section(section: &str) -> bool {
    device_paths(section).any(|rest| rest.is_empty())
}

/// A section as it travels: without its device-only parts. None when nothing is left to share.
fn syncable(section: &str, value: &Value) -> Option<Value> {
    if is_device_section(section) {
        return None;
    }
    let mut v = value.clone();
    for rest in device_paths(section) {
        path_remove(&mut v, &rest);
    }
    (v.as_object().is_none_or(|o| !o.is_empty())).then_some(v)
}

/// A remote section as the local one after adopting it: the device-only parts stay as they are here.
fn adopt(section: &str, remote: &Value, local: Option<&Value>) -> Option<Value> {
    let mut v = syncable(section, remote)?;
    if let Some(local) = local {
        for rest in device_paths(section) {
            if let Some(kept) = path_get(local, &rest) {
                path_set(&mut v, &rest, kept.clone());
            }
        }
    }
    Some(v)
}

enum Plan {
    Keep,
    Upload,
    Adopt,
}

/// Merges this Mac's settings and accounts with iCloud's copy. No I/O and no clock: `now` comes in.
///
/// Per settings section: a local change since the last sync uploads (and wins a clash); otherwise a newer remote
/// section replaces the local one. With no record of a section (first enable), the remote one wins where present.
pub fn reconcile(input: &Input) -> Outcome {
    let Input {
        settings,
        state,
        remote,
        local,
        now,
    } = *input;
    let mut merged = settings.clone();
    if !merged.is_object() {
        merged = Value::Object(Default::default());
    }
    let mut next = state.clone();
    let mut uploads = BTreeMap::new();
    let mut errors = Vec::new();

    let names: BTreeSet<String> = merged
        .as_object()
        .into_iter()
        .flat_map(|o| o.keys().cloned())
        .chain(
            remote
                .keys()
                .filter_map(|k| k.strip_prefix(SETTINGS_PREFIX).map(str::to_owned)),
        )
        .filter(|n| !is_device_section(n))
        .collect();

    for name in names {
        let key = format!("{SETTINGS_PREFIX}{name}");
        let current = merged.get(&name).cloned();
        let ours = current.as_ref().and_then(|v| syncable(&name, v));
        let theirs = remote.get(&key).and_then(|raw| parse_stamped(raw));
        let plan = match (state.sections.get(&key), &theirs) {
            (None, Some(_)) => Plan::Adopt,
            (None, None) => {
                if ours.is_some() {
                    Plan::Upload
                } else {
                    Plan::Keep
                }
            }
            (Some(last), theirs) => {
                if ours.as_ref().is_some_and(|v| *v != last.v) {
                    Plan::Upload
                } else if theirs.as_ref().is_some_and(|r| r.t > last.t) {
                    Plan::Adopt
                } else if theirs.is_none() && ours.is_some() {
                    Plan::Upload
                } else {
                    Plan::Keep
                }
            }
        };
        match (plan, ours, theirs) {
            (Plan::Upload, Some(v), _) => {
                let stamped = Stamped { v, t: now };
                if let Ok(raw) = serde_json::to_string(&stamped) {
                    uploads.insert(key.clone(), raw);
                    next.sections.insert(key, stamped);
                }
            }
            (Plan::Adopt, _, Some(r)) => {
                if let Some(v) = adopt(&name, &r.v, current.as_ref())
                    && let Some(o) = merged.as_object_mut()
                {
                    next.sections.insert(
                        key,
                        Stamped {
                            v: syncable(&name, &v).unwrap_or(Value::Null),
                            t: r.t,
                        },
                    );
                    o.insert(name, v);
                }
            }
            _ => {}
        }
    }

    let remote_manifest = remote.get(ACCOUNTS_KEY).and_then(|raw| {
        let s = parse_stamped(raw)?;
        Some((serde_json::from_value::<Manifest>(s.v).ok()?, s.t))
    });
    let (manifest, add, remove) = merge_accounts(state, remote_manifest.as_ref(), local, now);
    if remote_manifest.as_ref().map(|(m, _)| m) != Some(&manifest)
        && (remote_manifest.is_some() || manifest != Manifest::default())
        && let Ok(v) = serde_json::to_value(&manifest)
        && let Ok(raw) = serde_json::to_string(&Stamped { v, t: now })
    {
        uploads.insert(ACCOUNTS_KEY.into(), raw);
        next.manifest_t = now;
    } else if let Some((_, t)) = &remote_manifest {
        next.manifest_t = *t;
    }
    next.manifest = manifest;
    next.signed_out.clear();

    let mut refused: Vec<String> = uploads
        .iter()
        .filter(|(_, raw)| raw.len() > MAX_VALUE)
        .map(|(k, _)| k.clone())
        .collect();
    let kept: usize = remote
        .iter()
        .filter(|(k, _)| !uploads.contains_key(*k))
        .map(|(k, v)| k.len() + v.len())
        .chain(uploads.iter().map(|(k, v)| k.len() + v.len()))
        .sum();
    if kept > MAX_TOTAL {
        refused = uploads.keys().cloned().collect();
    }
    for key in &refused {
        uploads.remove(key);
        if key == ACCOUNTS_KEY {
            next.manifest = state.manifest.clone();
            next.manifest_t = state.manifest_t;
        } else if let Some(old) = state.sections.get(key) {
            next.sections.insert(key.clone(), old.clone());
        } else {
            next.sections.remove(key);
        }
        errors.push(format!(
            "{} is too large to sync through iCloud",
            key.strip_prefix(SETTINGS_PREFIX).unwrap_or(key)
        ));
    }

    Outcome {
        settings_changed: merged != *settings,
        settings: merged,
        uploads,
        state: next,
        add,
        remove,
        errors,
    }
}

fn merge_accounts(
    state: &CloudState,
    remote: Option<&(Manifest, i64)>,
    local: &[Entry],
    now: i64,
) -> (Manifest, Vec<Entry>, Vec<String>) {
    let known = &state.manifest;
    let mut markers = known.removed.clone();
    for (email, t) in remote.iter().flat_map(|(m, _)| &m.removed) {
        let at = markers.entry(email.clone()).or_insert(*t);
        *at = (*at).max(*t);
    }
    for email in &state.signed_out {
        markers.insert(lower(email), now);
    }
    // An account this Mac never synced is the user's own sign-in, whatever an older marker says.
    for e in local {
        if !known
            .accounts
            .iter()
            .any(|k| k.email.eq_ignore_ascii_case(&e.email))
        {
            markers.remove(&lower(&e.email));
        }
    }
    markers.retain(|_, t| now - *t <= MARKER_TTL_MS);

    let remove: Vec<String> = local
        .iter()
        .filter(|e| markers.contains_key(&lower(&e.email)))
        .map(|e| e.email.clone())
        .collect();

    let mut accounts: Vec<Entry> = Vec::new();
    let remote_accounts = remote
        .map(|(m, _)| m.accounts.as_slice())
        .unwrap_or_default();
    let ours = |email: &str| local.iter().find(|e| e.email.eq_ignore_ascii_case(email));
    for e in remote_accounts.iter().chain(local) {
        if markers.contains_key(&lower(&e.email))
            || accounts
                .iter()
                .any(|a| a.email.eq_ignore_ascii_case(&e.email))
        {
            continue;
        }
        let entry = match ours(&e.email) {
            // A server change made here wins; one that matches what was last synced defers to iCloud's.
            Some(mine)
                if known
                    .accounts
                    .iter()
                    .find(|k| k.email.eq_ignore_ascii_case(&mine.email))
                    != Some(mine) =>
            {
                mine
            }
            _ => e,
        };
        accounts.push(entry.clone());
    }
    let add = accounts
        .iter()
        .filter(|a| ours(&a.email).is_none())
        .cloned()
        .collect();
    (
        Manifest {
            accounts,
            removed: markers,
        },
        add,
        remove,
    )
}

// ---- iCloud key-value storage ----

#[cfg(target_vendor = "apple")]
mod kv {
    use objc2::rc::Retained;
    use objc2_foundation::{NSFileManager, NSString, NSUbiquitousKeyValueStore};
    use std::collections::BTreeMap;

    pub fn signed_in() -> bool {
        NSFileManager::defaultManager()
            .ubiquityIdentityToken()
            .is_some()
    }

    pub fn snapshot() -> BTreeMap<String, String> {
        let store = NSUbiquitousKeyValueStore::defaultStore();
        let all = store.dictionaryRepresentation();
        let mut out = BTreeMap::new();
        for key in all.allKeys() {
            let Some(value) = all.objectForKey(&key) else {
                continue;
            };
            if let Ok(text) = value.downcast::<NSString>() {
                out.insert(key.to_string(), text.to_string());
            }
        }
        out
    }

    pub fn set(key: &str, value: &str) {
        let store: Retained<NSUbiquitousKeyValueStore> = NSUbiquitousKeyValueStore::defaultStore();
        store.setString_forKey(Some(&NSString::from_str(value)), &NSString::from_str(key));
    }

    pub fn synchronize() {
        NSUbiquitousKeyValueStore::defaultStore().synchronize();
    }

    pub fn remove(key: &str) {
        NSUbiquitousKeyValueStore::defaultStore().removeObjectForKey(&NSString::from_str(key));
    }
}

#[cfg(not(target_vendor = "apple"))]
mod kv {
    use std::collections::BTreeMap;

    pub fn signed_in() -> bool {
        false
    }
    pub fn snapshot() -> BTreeMap<String, String> {
        BTreeMap::new()
    }
    pub fn set(_key: &str, _value: &str) {}
    pub fn synchronize() {}
    pub fn remove(_key: &str) {}
}

// ---- iCloud Keychain ----

static KEYCHAIN_ON: AtomicBool = AtomicBool::new(false);
static DEMO: AtomicBool = AtomicBool::new(false);
static KEYCHAIN_ERROR: Mutex<Option<String>> = Mutex::new(None);

/// Called at launch with the saved setting. Demo mode never reaches the iCloud Keychain.
pub fn init(demo: bool, on: bool) {
    DEMO.store(demo, Ordering::SeqCst);
    KEYCHAIN_ON.store(on && !demo, Ordering::SeqCst);
}

fn keychain_on() -> bool {
    KEYCHAIN_ON.load(Ordering::SeqCst)
}

fn keychain_failed(e: &anyhow::Error) {
    *KEYCHAIN_ERROR
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Some(format!("iCloud Keychain: {e:#}"));
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
fn cloud_entry(service: &str, user: &str) -> Result<keyring_core::Entry> {
    use keyring_core::api::CredentialStoreApi;
    use std::sync::{Arc, OnceLock};
    static STORE: OnceLock<Option<Arc<apple_native_keyring_store::protected::Store>>> =
        OnceLock::new();
    if DEMO.load(Ordering::SeqCst) {
        bail!("not available in the demo");
    }
    let store = STORE
        .get_or_init(|| {
            let config = std::collections::HashMap::from([("cloud-sync", "true")]);
            apple_native_keyring_store::protected::Store::new_with_configuration(&config).ok()
        })
        .as_ref()
        .context("the iCloud Keychain store couldn't start")?;
    Ok(store.build(service, user, None)?)
}

#[cfg(not(any(target_os = "macos", target_os = "ios")))]
fn cloud_entry(_service: &str, _user: &str) -> Result<keyring_core::Entry> {
    bail!("the iCloud Keychain needs a Mac")
}

fn local_entry(service: &str, user: &str) -> Result<keyring_core::Entry> {
    crate::auth::keychain_entry(service, user)
}

/// A credential: from the iCloud Keychain first while sync is on, from this Mac's own Keychain first otherwise. The
/// other store is the fallback, so turning sync off never strands a sign-in.
pub fn get_secret(service: &str, user: &str) -> Result<String> {
    let cloud = || -> Result<String> { Ok(cloud_entry(service, user)?.get_password()?) };
    let local = || -> Result<String> { Ok(local_entry(service, user)?.get_password()?) };
    if keychain_on() {
        return cloud().or_else(|_| local());
    }
    local().or_else(|e| {
        if DEMO.load(Ordering::SeqCst) {
            Err(e)
        } else {
            cloud().map_err(|_| e)
        }
    })
}

/// Saves to the iCloud Keychain while sync is on and drops the local copy once that is stored; if the iCloud one
/// can't be written (no entitlement, iCloud Keychain off) the credential stays local and the status says why.
pub fn set_secret(service: &str, user: &str, secret: &str) -> Result<()> {
    if keychain_on() {
        let stored = cloud_entry(service, user).and_then(|e| {
            e.set_password(secret)?;
            anyhow::ensure!(
                e.get_password()? == secret,
                "the saved value didn't read back"
            );
            Ok(())
        });
        match stored {
            Ok(()) => {
                if let Ok(old) = local_entry(service, user) {
                    let _ = old.delete_credential();
                }
                return Ok(());
            }
            Err(e) => keychain_failed(&e),
        }
    }
    local_entry(service, user)?.set_password(secret)?;
    Ok(())
}

pub fn delete_secret(service: &str, user: &str) {
    if let Ok(e) = local_entry(service, user) {
        let _ = e.delete_credential();
    }
    if keychain_on()
        && let Ok(e) = cloud_entry(service, user)
    {
        let _ = e.delete_credential();
    }
}

/// Moves each existing sign-in to the iCloud Keychain: write, read back, and only then delete the local item.
fn migrate_credentials(emails: &[String]) {
    let items = emails
        .iter()
        .map(|e| crate::auth::credential_user(e))
        .chain(AI_PROVIDERS.iter().map(|p| settings::ai_credential_user(p)));
    for user in items {
        let service = crate::auth::KEYCHAIN_SERVICE;
        let Ok(local) = local_entry(service, &user) else {
            continue;
        };
        let Ok(secret) = local.get_password() else {
            continue;
        };
        let moved = cloud_entry(service, &user).and_then(|c| {
            c.set_password(&secret)?;
            anyhow::ensure!(
                c.get_password()? == secret,
                "the saved value didn't read back"
            );
            Ok(())
        });
        match moved {
            Ok(()) => {
                let _ = local.delete_credential();
            }
            Err(e) => {
                keychain_failed(&e);
                return;
            }
        }
    }
}

// ---- Persistence and status ----

fn state_path(dir: &Path) -> PathBuf {
    dir.join("cloud-state.json")
}

fn load_state(dir: &Path) -> CloudState {
    std::fs::read(state_path(dir))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn save_state(dir: &Path, state: &CloudState) -> Result<()> {
    let tmp = dir.join("cloud-state.json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(state)?)?;
    std::fs::rename(tmp, state_path(dir))?;
    Ok(())
}

/// Whether sync is on: never in the demo.
pub fn wants_sync(demo: bool, prefs: &Value) -> bool {
    !demo && prefs["general"]["icloudSync"].as_bool() == Some(true)
}

#[derive(Default)]
struct Runtime {
    error: Option<String>,
    waiting: Vec<String>,
    migrated: bool,
}

static RUNTIME: Mutex<Runtime> = Mutex::new(Runtime {
    error: None,
    waiting: Vec::new(),
    migrated: false,
});
static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn runtime() -> std::sync::MutexGuard<'static, Runtime> {
    RUNTIME.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct CloudStatus {
    enabled: bool,
    available: bool,
    last_sync: Option<i64>,
    error: Option<String>,
    waiting: Vec<String>,
}

fn status_of(s: &State) -> CloudStatus {
    let enabled = wants_sync(s.demo, &settings::load(&s.dir));
    let available = !s.demo && kv::signed_in();
    let rt = runtime();
    let keychain = KEYCHAIN_ERROR
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    CloudStatus {
        enabled,
        available,
        last_sync: load_state(&s.dir).last_sync,
        error: if enabled && !available {
            Some(UNAVAILABLE.into())
        } else {
            rt.error.clone().or(keychain).filter(|_| enabled)
        },
        waiting: rt.waiting.clone(),
    }
}

/// Refused in the demo, which is how the settings window knows to hide the iCloud group there.
#[tauri::command]
pub fn cloud_status(s: tauri::State<State>) -> crate::R<CloudStatus> {
    if s.demo {
        return Err(anyhow::anyhow!("Sync with iCloud is unavailable in the demo").into());
    }
    Ok(status_of(&s))
}

#[tauri::command]
pub async fn set_cloud_sync(
    app: AppHandle,
    s: tauri::State<'_, State>,
    enabled: bool,
) -> crate::R<CloudStatus> {
    if s.demo {
        return Err(anyhow::anyhow!("Sync with iCloud is unavailable in the demo").into());
    }
    let mut prefs = settings::load(&s.dir);
    path_set(&mut prefs, &["general", "icloudSync"], Value::Bool(enabled));
    settings::save(&s.dir, &prefs)?;
    KEYCHAIN_ON.store(enabled, Ordering::SeqCst);
    *KEYCHAIN_ERROR
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = None;
    runtime().error = None;
    let _ = app.emit("settings-changed", &prefs);
    if enabled {
        runtime().migrated = false;
        sync(&app).await;
    }
    Ok(status_of(&s))
}

/// Records that an account was signed out here, so the next sync marks it removed for the other Macs. Only once sync
/// has run on this Mac; before that there is nothing to tell the others.
pub async fn note_signed_out(dir: &Path, email: &str) {
    let _guard = LOCK.lock().await;
    let mut state = load_state(dir);
    if state_path(dir).exists() {
        state.signed_out.push(email.to_owned());
        let _ = save_state(dir, &state);
    }
}

/// Records that an account was signed in again here before the removal was synced.
pub async fn note_signed_in(dir: &Path, email: &str) {
    let _guard = LOCK.lock().await;
    let mut state = load_state(dir);
    if state_path(dir).exists() {
        state.signed_out.retain(|e| !e.eq_ignore_ascii_case(email));
        state
            .manifest
            .accounts
            .retain(|a| !a.email.eq_ignore_ascii_case(email));
        let _ = save_state(dir, &state);
    }
}

fn entry_of(a: &Account) -> Entry {
    Entry {
        email: a.email.clone(),
        kind: if a.imap.is_some() {
            Kind::Imap
        } else {
            Kind::Gmail
        },
        imap: a.imap.clone(),
    }
}

/// Runs one reconcile when sync is on. Failures land in the status; mail never waits on this.
// shortcut: polls on the sync tick, observe NSUbiquitousKeyValueStoreDidChangeExternallyNotification when it must be instant
pub async fn sync(app: &AppHandle) {
    let s = app.state::<State>();
    if !wants_sync(s.demo, &settings::load(&s.dir)) {
        return;
    }
    let _guard = LOCK.lock().await;
    let result = run(app, &s).await;
    runtime().error = result.err().map(|e| format!("{e:#}"));
}

async fn run(app: &AppHandle, s: &State) -> Result<()> {
    if !kv::signed_in() {
        bail!(UNAVAILABLE);
    }
    let local: Vec<Entry> = s.all().iter().map(|a| entry_of(a)).collect();
    if !std::mem::replace(&mut runtime().migrated, true) {
        let emails: Vec<String> = local.iter().map(|e| e.email.clone()).collect();
        migrate_credentials(&emails);
    }
    kv::synchronize();
    let prefs = settings::load(&s.dir);
    let state = load_state(&s.dir);
    let remote = kv::snapshot();
    let now = crate::now_ms();
    let out = reconcile(&Input {
        settings: &prefs,
        state: &state,
        remote: &remote,
        local: &local,
        now,
    });
    if out.settings_changed {
        settings::save(&s.dir, &out.settings)?;
        let _ = app.emit("settings-changed", &out.settings);
    }
    for (key, raw) in &out.uploads {
        kv::set(key, raw);
    }
    if !out.uploads.is_empty() {
        kv::synchronize();
    }

    let mut changed = false;
    let mut problems = out.errors.clone();
    for email in &out.remove {
        match crate::remove_account(s, email, false).await {
            Ok(()) => changed = true,
            Err(e) => problems.push(format!("Couldn't remove {email}: {e:#}")),
        }
    }
    let mut waiting = Vec::new();
    for entry in &out.add {
        if crate::auth::password(&entry.email).is_err() {
            waiting.push(entry.email.clone());
        } else if s.account(&entry.email).is_err() {
            match add_synced_account(s, entry) {
                Ok(()) => changed = true,
                Err(e) => problems.push(format!("Couldn't add {}: {e:#}", entry.email)),
            }
        }
    }
    runtime().waiting = waiting;
    if changed {
        let _ = app.emit("accounts-changed", ());
        crate::spawn_sync(app);
    }

    let mut next = out.state;
    next.last_sync = Some(now);
    let mut current = load_state(&s.dir);
    next.signed_out = std::mem::take(&mut current.signed_out)
        .into_iter()
        .filter(|e| !state.signed_out.contains(e))
        .collect();
    save_state(&s.dir, &next)?;
    if !problems.is_empty() {
        bail!("{}", problems.join("; "));
    }
    Ok(())
}

fn add_synced_account(s: &State, entry: &Entry) -> Result<()> {
    let conn = crate::db::open(&crate::new_account_path(&s.dir, &entry.email)?)?;
    crate::db::set_meta(&conn, "email", &entry.email)?;
    match (&entry.kind, &entry.imap) {
        (Kind::Imap, Some(config)) => {
            crate::db::set_meta(&conn, "imap", &serde_json::to_string(config)?)?;
        }
        (Kind::Imap, None) => bail!("its server settings didn't arrive"),
        (Kind::Gmail, _) => {}
    }
    s.accounts
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(Account::new(entry.email.clone(), conn));
    Ok(())
}

/// `SHIFT_ICLOUD_SELFTEST`: checks a signed build's iCloud access without touching accounts or settings, using a
/// throwaway key-value entry and iCloud Keychain item. `write` leaves them for another Mac, `read` checks what another
/// Mac wrote and deletes it, anything else writes, reads back and deletes on this Mac.
pub fn self_test(mode: &str) -> String {
    const KEY: &str = "selftest";
    let service = crate::auth::KEYCHAIN_SERVICE;
    let signed_in = kv::signed_in();
    let stamp = crate::now_ms().to_string();
    if mode == "read" {
        kv::synchronize();
        let value = kv::snapshot().get(KEY).cloned();
        let keychain = cloud_entry(service, KEY).and_then(|e| {
            let secret = e.get_password()?;
            let _ = e.delete_credential();
            Ok(secret)
        });
        kv::remove(KEY);
        kv::synchronize();
        return serde_json::json!({
            "icloudSignedIn": signed_in,
            "keyValue": value,
            "keychain": keychain.unwrap_or_else(|e| format!("error: {e:#}")),
        })
        .to_string();
    }
    kv::set(KEY, &stamp);
    kv::synchronize();
    let kv_ok = kv::snapshot().get(KEY) == Some(&stamp);
    let keychain = cloud_entry(service, KEY).and_then(|e| {
        e.set_password(&stamp)?;
        anyhow::ensure!(e.get_password()? == stamp, "read back a different value");
        if mode != "write" {
            let _ = e.delete_credential();
        }
        Ok(())
    });
    if mode != "write" {
        kv::remove(KEY);
        kv::synchronize();
    }
    serde_json::json!({
        "icloudSignedIn": signed_in,
        "wrote": stamp,
        "keyValueRoundTrip": kv_ok,
        "keychain": keychain.map_or_else(|e| format!("{e:#}"), |()| "ok".into()),
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const DAY: i64 = 24 * 60 * 60 * 1000;
    const NOW: i64 = 100 * DAY;

    fn gmail(email: &str) -> Entry {
        Entry {
            email: email.into(),
            kind: Kind::Gmail,
            imap: None,
        }
    }

    fn imap_entry(email: &str) -> Entry {
        Entry {
            email: email.into(),
            kind: Kind::Imap,
            imap: Some(imap::Config {
                user: email.into(),
                imap_host: "imap.example.com".into(),
                imap_port: 993,
                smtp_host: "smtp.example.com".into(),
                smtp_port: 465,
            }),
        }
    }

    fn stamp(v: Value, t: i64) -> String {
        serde_json::to_string(&Stamped { v, t }).unwrap()
    }

    fn manifest(accounts: &[Entry], removed: &[(&str, i64)]) -> Manifest {
        Manifest {
            accounts: accounts.to_vec(),
            removed: removed.iter().map(|(e, t)| ((*e).into(), *t)).collect(),
        }
    }

    fn remote_manifest(m: &Manifest, t: i64) -> String {
        stamp(serde_json::to_value(m).unwrap(), t)
    }

    fn run(
        settings: &Value,
        state: &CloudState,
        remote: &[(&str, String)],
        local: &[Entry],
    ) -> Outcome {
        let remote: BTreeMap<String, String> = remote
            .iter()
            .map(|(k, v)| ((*k).into(), v.clone()))
            .collect();
        reconcile(&Input {
            settings,
            state,
            remote: &remote,
            local,
            now: NOW,
        })
    }

    fn synced(state: &mut CloudState, key: &str, v: Value, t: i64) {
        state.sections.insert(key.into(), Stamped { v, t });
    }

    #[test]
    fn first_enable_uploads_everything_to_an_empty_icloud() {
        let settings =
            json!({ "general": { "syncSeconds": 60 }, "composer": { "signature": "Nic" } });
        let out = run(&settings, &CloudState::default(), &[], &[gmail("a@x.com")]);
        assert_eq!(out.uploads.len(), 3);
        assert!(out.uploads.contains_key("settings.general"));
        assert!(out.uploads.contains_key("settings.composer"));
        assert!(out.uploads.contains_key("accounts"));
        assert!(!out.settings_changed);
        assert_eq!(out.state.sections["settings.composer"].t, NOW);
    }

    #[test]
    fn first_enable_on_a_second_mac_takes_icloud_sections_and_uploads_the_rest() {
        let settings = json!({ "general": { "syncSeconds": 60 }, "inbox": { "x": 1 } });
        let remote = [
            ("settings.general", stamp(json!({ "syncSeconds": 30 }), 5)),
            ("settings.composer", stamp(json!({ "signature": "Nic" }), 6)),
        ];
        let out = run(&settings, &CloudState::default(), &remote, &[]);
        assert_eq!(out.settings["general"]["syncSeconds"], 30);
        assert_eq!(out.settings["composer"]["signature"], "Nic");
        assert_eq!(out.settings["inbox"]["x"], 1);
        assert!(out.settings_changed);
        assert_eq!(
            out.uploads.keys().collect::<Vec<_>>(),
            ["settings.inbox"],
            "only the section iCloud lacked"
        );
        assert_eq!(out.state.sections["settings.general"].t, 5);
    }

    #[test]
    fn different_sections_changed_on_two_macs_both_survive() {
        let mut state = CloudState::default();
        synced(&mut state, "settings.general", json!({ "a": 1 }), 10);
        synced(&mut state, "settings.inbox", json!({ "b": 1 }), 10);
        let settings = json!({ "general": { "a": 2 }, "inbox": { "b": 1 } });
        let remote = [
            ("settings.general", stamp(json!({ "a": 1 }), 10)),
            ("settings.inbox", stamp(json!({ "b": 9 }), 20)),
        ];
        let out = run(&settings, &state, &remote, &[]);
        assert_eq!(out.settings["general"]["a"], 2, "local change kept");
        assert_eq!(out.settings["inbox"]["b"], 9, "remote change taken");
        assert_eq!(out.uploads.keys().collect::<Vec<_>>(), ["settings.general"]);
    }

    #[test]
    fn the_same_section_changed_on_both_ends_with_the_later_write_winning() {
        let mut state = CloudState::default();
        synced(&mut state, "settings.general", json!({ "a": 1 }), 10);
        let remote = [("settings.general", stamp(json!({ "a": 5 }), 20))];

        let local_edit = run(&json!({ "general": { "a": 2 } }), &state, &remote, &[]);
        assert_eq!(
            local_edit.settings["general"]["a"], 2,
            "an edit made here is the later one"
        );
        assert!(local_edit.uploads.contains_key("settings.general"));

        let quiet = run(&json!({ "general": { "a": 1 } }), &state, &remote, &[]);
        assert_eq!(quiet.settings["general"]["a"], 5);
        assert!(quiet.uploads.is_empty());
    }

    #[test]
    fn a_section_missing_from_icloud_is_uploaded_again() {
        let mut state = CloudState::default();
        synced(&mut state, "settings.general", json!({ "a": 1 }), 10);
        let out = run(&json!({ "general": { "a": 1 } }), &state, &[], &[]);
        assert!(out.uploads.contains_key("settings.general"));
    }

    #[test]
    fn device_only_settings_never_upload_and_are_never_overwritten() {
        let settings = json!({
            "general": { "icloudSync": true, "syncSeconds": 60 },
            "accessibility": { "zoom": 1.5 },
            "onboarding": { "done": true },
            "mcp": { "enabled": true },
        });
        let out = run(&settings, &CloudState::default(), &[], &[]);
        assert_eq!(out.uploads.keys().collect::<Vec<_>>(), ["settings.general"]);
        let raw = &out.uploads["settings.general"];
        assert!(!raw.contains("icloudSync"));

        let remote = [
            (
                "settings.general",
                stamp(json!({ "syncSeconds": 15, "icloudSync": false }), 50),
            ),
            ("settings.accessibility", stamp(json!({ "zoom": 3 }), 50)),
            ("settings.onboarding", stamp(json!({ "done": false }), 50)),
            ("settings.mcp", stamp(json!({ "enabled": false }), 50)),
        ];
        let out = run(&settings, &CloudState::default(), &remote, &[]);
        assert_eq!(out.settings["general"]["syncSeconds"], 15);
        assert_eq!(out.settings["general"]["icloudSync"], true);
        assert_eq!(out.settings["accessibility"]["zoom"], 1.5);
        assert_eq!(out.settings["onboarding"]["done"], true);
        assert_eq!(out.settings["mcp"]["enabled"], true);
        assert!(!out.state.sections.contains_key("settings.accessibility"));
    }

    #[test]
    fn malformed_icloud_values_are_ignored_and_the_local_copy_kept() {
        let settings = json!({ "general": { "a": 1 } });
        for bad in [
            "not json",
            "{\"v\":{}}",
            "{\"t\":5}",
            "[]",
            "{\"v\":{},\"t\":\"x\"}",
        ] {
            let remote = [
                ("settings.general", bad.to_string()),
                ("accounts", bad.to_string()),
            ];
            let out = run(
                &settings,
                &CloudState::default(),
                &remote,
                &[gmail("a@x.com")],
            );
            assert_eq!(out.settings, settings, "{bad}");
            assert!(out.uploads.contains_key("settings.general"), "{bad}");
            assert!(out.remove.is_empty() && out.add.is_empty(), "{bad}");
        }
    }

    #[test]
    fn an_account_added_elsewhere_is_added_here() {
        let remote = [(
            "accounts",
            remote_manifest(
                &manifest(&[gmail("a@x.com"), imap_entry("b@x.com")], &[]),
                5,
            ),
        )];
        let out = run(
            &json!({}),
            &CloudState::default(),
            &remote,
            &[gmail("a@x.com")],
        );
        assert_eq!(out.add, [imap_entry("b@x.com")]);
        assert!(out.remove.is_empty());
        assert!(out.uploads.is_empty(), "nothing new to say to iCloud");
        assert_eq!(out.state.manifest.accounts.len(), 2);
    }

    #[test]
    fn a_local_account_missing_from_the_manifest_is_added_to_it() {
        let remote = [(
            "accounts",
            remote_manifest(&manifest(&[gmail("a@x.com")], &[]), 5),
        )];
        let out = run(
            &json!({}),
            &CloudState::default(),
            &remote,
            &[gmail("a@x.com"), gmail("c@x.com")],
        );
        let sent: Stamped = serde_json::from_str(&out.uploads["accounts"]).unwrap();
        let sent: Manifest = serde_json::from_value(sent.v).unwrap();
        assert_eq!(sent.accounts, [gmail("a@x.com"), gmail("c@x.com")]);
        assert!(out.add.is_empty());
    }

    #[test]
    fn an_account_removed_elsewhere_is_removed_here_even_after_the_mac_was_off() {
        let state = CloudState {
            manifest: manifest(&[gmail("a@x.com"), gmail("b@x.com")], &[]),
            ..Default::default()
        };
        let remote = [(
            "accounts",
            remote_manifest(
                &manifest(&[gmail("a@x.com")], &[("b@x.com", NOW - 20 * DAY)]),
                5,
            ),
        )];
        let out = run(
            &json!({}),
            &state,
            &remote,
            &[gmail("a@x.com"), gmail("b@x.com")],
        );
        assert_eq!(out.remove, ["b@x.com"]);
        assert_eq!(out.state.manifest.accounts, [gmail("a@x.com")]);
    }

    #[test]
    fn signing_out_here_leaves_a_marker_and_leaves_the_manifest() {
        let state = CloudState {
            manifest: manifest(&[gmail("a@x.com"), gmail("B@x.com")], &[]),
            signed_out: vec!["B@x.com".into()],
            ..Default::default()
        };
        let remote = [("accounts", remote_manifest(&state.manifest, 5))];
        let out = run(&json!({}), &state, &remote, &[gmail("a@x.com")]);
        let sent: Stamped = serde_json::from_str(&out.uploads["accounts"]).unwrap();
        let sent: Manifest = serde_json::from_value(sent.v).unwrap();
        assert_eq!(sent.accounts, [gmail("a@x.com")]);
        assert_eq!(sent.removed["b@x.com"], NOW);
        assert!(out.add.is_empty(), "not added back");
        assert!(out.state.signed_out.is_empty());
    }

    #[test]
    fn removal_markers_older_than_thirty_days_are_ignored_and_pruned() {
        let state = CloudState {
            manifest: manifest(&[gmail("b@x.com")], &[]),
            ..Default::default()
        };
        let stale = NOW - 31 * DAY;
        let remote = [(
            "accounts",
            remote_manifest(&manifest(&[], &[("b@x.com", stale)]), 5),
        )];
        let out = run(&json!({}), &state, &remote, &[gmail("b@x.com")]);
        assert!(out.remove.is_empty());
        assert!(out.state.manifest.removed.is_empty());
        assert_eq!(out.state.manifest.accounts, [gmail("b@x.com")]);
        assert!(
            out.uploads.contains_key("accounts"),
            "the pruned manifest goes back up"
        );
    }

    #[test]
    fn signing_in_again_clears_the_accounts_marker() {
        let remote = [(
            "accounts",
            remote_manifest(&manifest(&[], &[("b@x.com", NOW - DAY)]), 5),
        )];
        let out = run(
            &json!({}),
            &CloudState::default(),
            &remote,
            &[gmail("b@x.com")],
        );
        assert!(
            out.remove.is_empty(),
            "this Mac never synced b, so its own sign-in stands"
        );
        let sent: Stamped = serde_json::from_str(&out.uploads["accounts"]).unwrap();
        let sent: Manifest = serde_json::from_value(sent.v).unwrap();
        assert!(sent.removed.is_empty());
        assert_eq!(sent.accounts, [gmail("b@x.com")]);
    }

    #[test]
    fn a_value_too_large_for_icloud_is_refused_with_a_message() {
        let big = "x".repeat(MAX_VALUE + 1);
        let out = run(
            &json!({ "composer": { "sig": big }, "inbox": { "a": 1 } }),
            &CloudState::default(),
            &[],
            &[],
        );
        assert!(!out.uploads.contains_key("settings.composer"));
        assert!(out.uploads.contains_key("settings.inbox"));
        assert!(
            !out.state.sections.contains_key("settings.composer"),
            "stays pending"
        );
        assert_eq!(out.errors, ["composer is too large to sync through iCloud"]);
    }

    #[test]
    fn demo_mode_never_syncs() {
        let on = json!({ "general": { "icloudSync": true } });
        assert!(wants_sync(false, &on));
        assert!(!wants_sync(true, &on));
        assert!(!wants_sync(false, &json!({})));
    }
}
