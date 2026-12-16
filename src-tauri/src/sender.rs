//! Shift's Send later sender (`sender/` in the repo): a Worker on Nic's Cloudflare account that sends a scheduled Gmail
//! draft on time with the Mac off. It's told (account, draft id, time) along with the account's refresh token, its only
//! credential. The Mac keeps sending too; sending a saved draft twice fails with 404, so nothing goes out twice.

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

const URL: &str = "https://shift-sender.nicolas-d2b.workers.dev";
/// Undo send is a scheduled send a few seconds away; it stays on the Mac.
const MIN_LEAD_MS: i64 = 60_000;

pub fn enabled(prefs: &Value) -> bool {
    prefs["composer"]["sendLaterServer"].as_bool() == Some(true)
}

/// Whether a send at `send_at` goes to the server as well as the Mac's own queue.
pub fn wanted(prefs: &Value, gmail: bool, demo: bool, send_at: i64, now: i64) -> bool {
    enabled(prefs) && gmail && !demo && send_at - now > MIN_LEAD_MS
}

async fn call(
    http: &reqwest::Client,
    method: reqwest::Method,
    path: &str,
    body: Value,
) -> Result<reqwest::Response> {
    let r = http
        .request(method, format!("{URL}{path}"))
        .json(&body)
        .send()
        .await
        .context("Couldn't reach the Send later server")?;
    if r.status() == reqwest::StatusCode::CONFLICT {
        bail!(
            "Already sending or no longer scheduled on the server. Check Sent before trying again"
        );
    }
    if !r.status().is_success() {
        bail!("The Send later server refused it ({})", r.status());
    }
    Ok(r)
}

pub async fn put(
    http: &reqwest::Client,
    email: &str,
    draft_id: &str,
    send_at: i64,
    existing: bool,
) -> Result<()> {
    let token = crate::auth::password(email)?;
    let body =
        json!({ "account": email, "draftId": draft_id, "sendAt": send_at, "refreshToken": token });
    let method = if existing {
        reqwest::Method::PATCH
    } else {
        reqwest::Method::PUT
    };
    call(http, method, "/jobs", body).await?;
    Ok(())
}

pub async fn cancel(http: &reqwest::Client, email: &str, draft_id: &str) -> Result<()> {
    let token = crate::auth::password(email)?;
    let body = json!({ "account": email, "draftId": draft_id, "refreshToken": token });
    call(http, reqwest::Method::DELETE, "/jobs", body).await?;
    Ok(())
}

/// Drops the account's token and jobs from the server, returning the draft ids of the jobs it confirms it removed.
/// One being sent right now isn't among them.
pub async fn forget(http: &reqwest::Client, email: &str) -> Result<Vec<String>> {
    #[derive(serde::Deserialize)]
    struct Forgotten {
        removed: Vec<String>,
    }
    let token = crate::auth::password(email)?;
    let body = json!({ "account": email, "refreshToken": token });
    let r = call(http, reqwest::Method::DELETE, "/accounts", body).await?;
    let forgotten: Forgotten = r
        .json()
        .await
        .context("The Send later server didn't say what it removed")?;
    Ok(forgotten.removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_000_000_000_000;
    const LATER: i64 = NOW + 10 * 60_000;

    fn on() -> Value {
        json!({ "composer": { "sendLaterServer": true } })
    }

    #[test]
    fn wanted_for_a_gmail_send_later_with_the_setting_on() {
        assert!(wanted(&on(), true, false, LATER, NOW));
    }

    #[test]
    fn not_wanted_with_the_setting_off() {
        assert!(!wanted(&json!({}), true, false, LATER, NOW));
    }

    #[test]
    fn not_wanted_in_the_demo() {
        assert!(!wanted(&on(), true, true, LATER, NOW));
    }

    #[test]
    fn not_wanted_for_imap() {
        assert!(!wanted(&on(), false, false, LATER, NOW));
    }

    #[test]
    fn not_wanted_for_undo_send() {
        assert!(!wanted(&on(), true, false, NOW + 30_000, NOW));
    }
}
