# Shift MCP server

## Why

Nic wants Claude (Claude Code on the Mac first) to read, draft, send and sort mail across every account Shift manages, Gmail and IMAP, through one connection. The claude.ai Gmail connector already covers one Gmail account through Google's API; this beats it on two counts: every account in one place, and speed, because Shift is always open and its local SQLite cache answers in milliseconds without a round trip to Google or any Gmail quota.

## Goals

- Claude can list accounts, list and search conversations, read a conversation, see labels, create drafts (new and replies), send, schedule a send, and change labels (archive, read/unread, star, trash, user labels), on any account or the unified view.
- Reads come from the local cache; writes go through the same Rust paths the UI uses, so the UI updates at once (`mail-changed`) and the offline queue (`pending_ops`), Send later and drafts behave as they do from the app.
- Sends are recoverable: a send from Claude goes out after the user's Undo-send delay (`composer.undoSendSeconds`) as a scheduled send, so it shows in the Scheduled list and can be cancelled there.

## Non-goals (v1)

- Attachments (reading their bytes or attaching files), permanent deletion, Empty Trash/Spam, label create/rename/delete, RSVP, the AI features, settings changes, adding or removing accounts.
- Working while Shift is closed.
- Remote access: the server listens on loopback only.
- The iPhone app (paused).

## Anti-goals

- Any way for a page, another app or another machine to reach the mailbox without the token.
- Claude's changes bypassing the cache and leaving the UI stale or out of step with Gmail.
- A send that can't be stopped.

## Constraints

- The repo is public and Shift is shipped to other people: the server is **off by default** and turned on in Settings.
- Never in demo mode against real data; in demo mode it may run against the demo accounts (useful for testing) on a different port so it can't be mistaken for the real one.
- Every network-reaching path keeps its `s.demo` check.
- Rust rules from CLAUDE.md: rust-best-practices skill, no `unwrap()`, `anyhow` + `.context()`, `cargo fmt`, clippy clean.
- The site's privacy policy must say that, when this is on, mail content goes to whichever MCP client the user connects (Shift itself sends nothing anywhere new).

## Approaches considered

- **A. Server inside Shift (chosen).** Shift runs an MCP Streamable HTTP endpoint on `127.0.0.1`; tools call the existing command functions with `app.state::<State>()`. Fastest, reuses accounts, locks, tokens and events; works only while Shift runs, which it always does on Nic's Mac.
- B. A separate stdio binary that forwards to the running app over a local socket: same result as A with a second binary to build, sign and keep in step. Rejected.
- C. A separate binary opening the SQLite files and Keychain directly: works with Shift closed, but races the app on the databases and token refreshes, and the UI wouldn't see its changes until the next sync. Rejected; it's slower and riskier, against the reason for building this.

## Design

**Transport and auth.** MCP Streamable HTTP (JSON responses; no server-initiated streams needed) at `http://127.0.0.1:<port>/mcp`, fixed port so the client config stays stable (demo uses another). Every request needs `Authorization: Bearer <token>`; the token is random (`getrandom`), made when the server is first turned on, kept in the Keychain, and can be regenerated. Requests with a non-loopback `Host` or any `Origin` header are refused (DNS-rebinding guard).

**Settings.** A new `mcp` section (`mcp.enabled`, default `false`) in `src/settings.ts` `DEFAULTS` and read by Rust, listed as a device-only path for iCloud sync. The settings window gets a section (under AI, or its own "Claude" section) with the toggle, and, when on, the ready-to-paste `claude mcp add --transport http shift http://127.0.0.1:<port>/mcp --header "Authorization: Bearer …"` command with a Copy button and a Regenerate button. Toggling starts or stops the server without a restart.

**Tools (v1).** Each takes `account` (an email) where one account is meant, or an optional `accounts` list where the UI command does (omitted = unified view). Results are compact JSON meant for a model: no HTML, message text only.

| Tool | Does | Built on |
|---|---|---|
| `list_accounts` | emails, kind (Gmail/IMAP), in unified view or not | `status` |
| `list_labels` | system and user labels per account, with unread counts | `labels` |
| `list_threads` | one mailbox or label, newest first, `limit`, optional `unread_only` | `threads` |
| `search` | local search first; `remote: true` also asks Gmail | `search_local`, `search` |
| `read_thread` | every message: from, to, cc, date, subject, text (HTML converted to text when there's no text part), attachment names, draft flag, Message-ID | `thread` |
| `create_draft` | new email, or a reply when `thread_id` is given (headers filled from the thread's last message: `In-Reply-To`, `References`, `Re:` subject, reply-to/recipients). Returns the draft id | `save_draft` |
| `update_draft` / `delete_draft` | edit or discard a draft by id | `save_draft`, `delete_draft` |
| `send` | sends a draft by id, or new fields directly (saved as a draft first). Goes out after the Undo-send delay as a scheduled send | `save_draft` + `schedule_send` |
| `schedule_send` | same, at a given time | `save_draft` + `schedule_send` |
| `modify_threads` | add/remove labels, archive, read/unread, star, trash, on one or more threads | `modify_many` |

Signatures: drafts and sends from Claude get the account's signature the same way the composer adds it (the builder takes it from the composer's logic; if that lives only in TypeScript, v1 adds text signatures only and leaves a `shortcut:` note). `from_name` comes from the account's sender-name setting.

**Accounts on writes.** Every row from `list_threads` and `search` carries its `account`. Reads of one thing (`read_thread`) and every write (`create_draft`, `update_draft`, `delete_draft`, `send`, `schedule_send`) take a required `account`. `modify_threads` takes a list of `{account, thread_id}` pairs, groups them into one `modify_many` per account, and returns a result per account, so one account failing doesn't hide the others' success.

**Drafts.** `read_thread` returns the draft id for each draft message (via `find_draft` where the cache doesn't have it), and the draft tools take `account` + `draft_id`, whatever form the id has (Gmail draft id, IMAP Message-ID, demo thread id).

**Send timing.** The due time is computed in Rust: now + `composer.undoSendSeconds`, with a floor of 10 seconds when Undo send is off, so a send from Claude can always be stopped. The `ui` payload is the minimum the composer needs to reopen the email from Scheduled (the builder checks `composer.ts`'s reopen path); `from_name` comes from the account's sender-name setting. Signatures: if the composer's signature logic is TypeScript-only, v1 adds text signatures only, with a `shortcut:` note.

**Sizes.** `list_threads` and `search` default to 25 rows, at most 100. `read_thread` truncates each message's text at 20,000 characters with a visible `[truncated]` marker and drops quoted history the way the reader folds it, where that's cheap.

**Search on IMAP.** `remote: true` falls back to local search for IMAP accounts, and the result says so.

**Errors.** If the port is taken, the server doesn't fall back to another port (that would break the saved client config). The settings section shows the error instead. The demo uses its own fixed port.

**Token in the UI.** New Tauri commands `mcp_token` and `mcp_regenerate_token`, registered in `generate_handler!`, `build.rs` and `capabilities/default.json`. The settings section shows the paste command with the token and a Copy button. Regenerate invalidates the old token immediately, without restarting the server.

**Visibility.** Writes emit `mail-changed` as the UI's own writes do, so Shift shows them immediately. A send shows in Scheduled until it goes out.

**Code layout.** A new `mcp.rs` holding the server, the tool table and the JSON shaping; `lib.rs` starts it from `setup` when the setting is on and on `settings-changed`. The tools call the existing command functions (or the plain functions under them) rather than copying their logic. The commands are plain async functions taking `tauri::State`, so the tools call them with `app.state::<State>()`; where a command can't be called that way, split out the plain function underneath (a small refactor, not a rewrite). Use the official Rust MCP SDK (`rmcp`, server + Streamable HTTP over `axum`) rather than a hand-written HTTP parser; new dependencies must keep `cargo audit` clean. Confirm the current API with Context7 at planning time.

**Tests.** Tool calls against the demo accounts in `cargo test` (the demo fixtures already go through the real parser and `db`): list, search, read, draft, reply headers, modify, send-becomes-scheduled. Auth: missing/wrong token and a foreign `Origin` are refused.

## Decided by Nic

- Approach A, in-app server.
- Multiple accounts through one connection is the point; speed from the local cache is the second.

## Calls I made (check these)

- Sending goes through the Undo-send delay as a scheduled send; no extra confirmation inside Shift. Claude Code already asks before each tool call unless permissions are bypassed.
- Off by default, loopback only, bearer token in the Keychain.
- v1 tool list and non-goals above.
- A 10-second minimum before a send from Claude goes out, even with Undo send off.
- `rmcp` + `axum` as new dependencies.
- Result size caps: 25 rows by default (100 max), 20,000 characters per message.
- A port clash shows an error in Settings instead of moving to another port.

## Left to the builder

- Port numbers, exact JSON result shapes, tool descriptions.
- The exact `ui` payload for reopening a scheduled email from Claude.
- Where the settings section sits and its copy.
