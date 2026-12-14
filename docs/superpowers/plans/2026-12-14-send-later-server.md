# Send later server Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Send later emails from Gmail accounts go out on time with the Mac off, through a Worker on Nic's Cloudflare account.

**Architecture:** A `shift-sender` Worker (D1 and a one-minute cron) stores (account, draft id, time) plus the account's encrypted refresh token, and calls Gmail's `drafts.send` when the email is due. Shift registers and cancels jobs from `schedule_send`, `reschedule` and sign-out when `composer.sendLaterServer` is on. The Mac's own `send_due` stays as a second sender; `drafts.send` is idempotent (404 the second time).

**Tech Stack:** Cloudflare Workers (plain JS module), D1, WebCrypto, `bun test` for Worker logic; Rust/Tauri (`reqwest`) in Shift.

**Spec:** `docs/superpowers/specs/2026-12-14-send-later-offline-design.md`

## Global Constraints

- The Worker URL is the constant `SENDER_URL = "https://shift-sender.<subdomain>.workers.dev"`, filled in after the first deploy.
- Only send to the server when: the account is Gmail (`a.imap.is_none()`), `!s.demo`, `composer.sendLaterServer == true`, and `send_at - now > 60_000`.
- No secret goes into the repo. `GOOGLE_CLIENT_ID`, `GOOGLE_CLIENT_SECRET`, `TOKEN_KEY` and `ACCOUNTS` are Worker secrets.
- Rust follows `rust-best-practices`: no `unwrap`, `anyhow` with `.context()`, then `cargo fmt`.

## Review Focus

- Cancelling a scheduled email while offline must refuse, not cancel locally while the server still sends.
- Rescheduling must replace the server job's time (an upsert keyed by account and draft id), not add a second job.
- A cron run that overlaps another must not send one job twice (the atomic claim).
- A token for account A must not register or cancel jobs for account B (the profile check on PUT, the hash check on DELETE).
- Undo send (a few seconds) must never reach the server (the 60 s threshold).

---

### Task 1: Worker

**Files:**
- Create: `sender/wrangler.jsonc`, `sender/schema.sql`, `sender/src/worker.js`, `sender/src/logic.js`, `sender/src/logic.test.js`, `sender/package.json`

**Interfaces:**
- Produces HTTP: `PUT /jobs {account, draftId, sendAt(ms), refreshToken}` → 204; `DELETE /jobs {account, draftId, refreshToken}` → 204; `DELETE /accounts {account, refreshToken}` → 204. 401 for a wrong token or account, 400 for a bad body.
- `logic.js` (pure, tested): `outcome(status: number, attempts: number, firstTryMs: number, now: number) -> "done" | "retry" | "fail"`, where 2xx or 404 is `done`; 429 or 5xx within 24 h is `retry`; anything else is `fail`.

- [ ] Step 1: Write the tests for `outcome`: (200)→done, (404)→done, (503, within 1 h)→retry, (429)→retry, (503, 25 h after the first try)→fail, (400)→fail.
- [ ] Step 2: Implement `logic.js`, and run `cd sender && bun test`. It should pass.
- [ ] Step 3: Write `schema.sql`:
  - `accounts(email PK, token_enc, token_hash)`
  - `jobs(account, draft_id, send_at, claimed, attempts, first_try, PK(account, draft_id))`
- [ ] Step 4: Write `worker.js`:
  - `fetch` handles the routes above.
  - `scheduled` claims due jobs with `UPDATE jobs SET claimed=? WHERE send_at<=? AND (claimed IS NULL OR claimed<?) RETURNING *`, then sends each and applies `outcome`.
  - On `fail`, it sends the account a notice email via `messages.send`, best effort.
  - AES-GCM uses a key from `TOKEN_KEY` (base64, 32 bytes) and a random 12-byte IV stored with the ciphertext.
- [ ] Step 5: Set up the resources:
  - `bunx wrangler d1 create shift-sender`, then apply the schema.
  - Set the four secrets, piping each from `.env.local` or `openssl rand` so no value is on the command line.
  - Deploy, then check that `curl -X PUT` with a bad token gives 401.
- [ ] Step 6: Commit.

### Task 2: Shift client

**Files:**
- Create: `src-tauri/src/sender.rs`
- Modify: `src-tauri/src/lib.rs` (`schedule_send`, `reschedule`, `sign_out`, and `mod sender`), `src/settings.ts` (`composer.sendLaterServer: false`), `src/settings-ui.ts` (the toggle row), `site/src/pages/privacy.astro` (one line)

**Interfaces:**
- `sender::wanted(prefs: &serde_json::Value, a: &Account, demo: bool, send_at: i64, now: i64) -> bool`
- `sender::put(http, email: &str, draft_id: &str, send_at: i64) -> anyhow::Result<()>`
- `sender::cancel(http, email: &str, draft_id: &str) -> anyhow::Result<()>`
- `sender::forget(http, email: &str)` (best effort)
- Each reads the refresh token through `auth::password(email)`.
- `db::scheduled_row(conn, id) -> Option<(draft_id, send_at)>`, if there isn't one already.

- [ ] Step 1: Write the tests for `wanted`:
  - false when the setting is off
  - false in the demo
  - false for IMAP
  - false at 30 s out
  - true at 10 min out
- [ ] Step 2: Implement it. Run `cargo test sender`. It should pass.
- [ ] Step 3: Change `schedule_send`: when `wanted`, `sender::put` before `db::add_scheduled`, with the error "Couldn't reach the Send later server, so it isn't scheduled. Check your connection and try again".
- [ ] Step 4: Change `reschedule` (make it async):
  - `None`: `sender::cancel` first when the setting is on and it's a Gmail account. On failure, the error is "Couldn't cancel it on the Send later server, so it may still send. Check your connection and try again".
  - A later time: `wanted`, then `put`.
  - Now: no server call.
- [ ] Step 5: Change `sign_out`: call `sender::forget` before `remove_account`.
- [ ] Step 6: Add the Settings toggle under Composer ("Send later with the Mac off"), plus a privacy line.
- [ ] Step 7: Run all the checks (`bun test`, `bun run build`, `bun run format:check`, `cargo fmt --check`, `cargo test`, `cargo clippy --all-targets`), then commit.

### Task 3: End to end

- [ ] With Nic's OK, schedule a test email to Nic's own address two minutes out, quit Shift, and confirm it arrives and the D1 job is gone.
