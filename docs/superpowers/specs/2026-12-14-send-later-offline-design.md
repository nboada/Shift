# Send later with the Mac off

## Why

Nic uses Send later a lot and needs it to work like Spark: schedule an email and it goes out on time, whatever the Mac is doing. Today a scheduled email only goes out while Shift runs. The Gmail draft is saved, a row goes in the local `scheduled` table, and `send_due` on the Mac sends it. Shift is for Nic's own use only.

## Goals

- A Send later email from a Gmail account goes out within about a minute of its time, with the Mac on, off or asleep.
- Nothing is sent twice, and a cancelled email never goes out.
- Nothing to set up per account, and no email content stored off the Mac.

Non-goals: IMAP accounts, Undo send (it stays on the Mac), a status view of the server in Shift.

## Approaches

- **Apps Script in each Gmail account.** No server, but it needs setting up once per account, sends up to 5 minutes late, and Shift can't see or fix it. Dropped: Nic wants it to just work.
- **A sender on Nic's Cloudflare account (chosen).** A small Worker holds "send draft X of account Y at time T" and, once a minute, asks Gmail to send whatever is due. This is how Spark does it. Because Nic is the only user, Google's verification of a server holding tokens doesn't apply.

## Design

**The Worker** (`sender/`, its own Worker `shift-sender`, on workers.dev, with D1 and a `* * * * *` cron):
- `PUT /jobs`, with body `{account, draftId, sendAt, refreshToken}`: refreshes the token, checks with Gmail (`users/me/profile`) that it belongs to `account`, and checks `account` is in the `ACCOUNTS` allowlist secret. It then stores the token encrypted (AES-GCM, key in the `TOKEN_KEY` secret) and upserts the job keyed by (account, draftId).
- `DELETE /jobs`, with body `{account, draftId, refreshToken}`: removes the job. The token must match the stored one (SHA-256).
- `DELETE /accounts`, with body `{account, refreshToken}`: removes the account's token and jobs. Called on sign-out.
- The cron claims due jobs (`UPDATE … SET claimed = now WHERE claimed IS NULL`), then calls `drafts.send` for each:
  - 2xx or 404 (already sent by the Mac, or deleted): the job is deleted.
  - 429 or 5xx: it retries next minute, for up to 24 hours.
  - Other errors, a dead token, or 24 hours of retries: the job is deleted, and a notice email goes to the account itself, when the token still works.
- A claim older than 5 minutes counts as lost and is retried.
- No shared key: holding the account's refresh token is the credential.
- Google client id and secret are Worker secrets, from `.env.local`.

**Shift** (Gmail accounts, not demo, only with `composer.sendLaterServer` on, default off, device-only):
- `schedule_send` (the composer and the MCP tool both use it): when the send is more than 60 s away, `PUT /jobs` before adding the row. If that fails, scheduling fails ("Couldn't reach the Send later server…").
- `reschedule` to a later time: `PUT /jobs`. To `None` (cancel, or reopen to edit): `DELETE /jobs` *first*; if that fails, refuse, so a cancel never only half happens. To now: no server call.
- Sign-out: `DELETE /accounts`, best effort, before the token is revoked.
- `send_due` doesn't change. The Mac still sends when it's on, and whichever sender is second gets a 404.
- The server URL is a constant; Settings → Composer gets a toggle.
- The privacy policy gains a line on what goes to the server when the setting is on.

## Constraints

- Every Tauri command change follows the `build.rs` and capabilities rules (no new command is planned).
- Cloudflare free plan: cron triggers and D1 are included.
- The Worker sees the refresh token, which gives full access to the mailbox. It's stored encrypted, and only for allowlisted accounts.

## Left to the builder

The D1 schema details, the notice email's wording, and the Worker's file layout.
