# Send later with the Mac off

## Why

Nic uses Send later a lot. Today a scheduled email only goes out while Shift is running: the Gmail draft is saved, a row goes in the local `scheduled` table, and `send_due` on the Mac sends it. With the Mac off or asleep, nothing sends. Shift is for Nic's own use only, so this needs no Shift server, no Google verification work and no privacy-policy change.

## Goals

- A Send later email goes out within about 5 minutes of its time, even with the Mac off.
- Nothing is ever sent twice, and a cancelled email never goes out.
- Gmail accounts only. That covers all three of Nic's.

Non-goals: IMAP accounts, sending at the exact minute, any server of our own, setup inside Shift's UI.

## Approaches

- **Apps Script in each Gmail account (chosen).** A script in Nic's own Google account runs every 5 minutes and sends due drafts. It needs no server and no extra sign-in, and it's safe to run beside the Mac because sending a saved draft twice fails with a 404 instead of sending twice.
- **Cloudflare Worker, cron and D1.** It can send at the exact minute, but it needs a second (send-only) sign-in, storage, encryption and an API, keeps full copies of emails on Cloudflare, and would have to take over sending from the Mac completely, because a raw send can go out twice.

Nic picked Apps Script, with a 5-minute interval.

## Design

**The marker.** A draft scheduled with Send later carries the header `X-Shift-Send-At: <RFC 3339 UTC time>`. `Draft` gains `send_at: Option<i64>`, and `build_message` adds the header when it's set. Ordinary draft saves don't set it, so any edit to a reopened draft removes the marker by itself.

**Shift (Gmail accounts, not demo):**
- `schedule_send`: when the send is more than 2 minutes away (so Send later, not Undo send), save the draft again with the marker before adding the row. If that save fails, scheduling fails with a clear error, the same as when the first draft save fails today.
- `reschedule` to a new later time: save the draft again with the new marker, then update the row.
- `reschedule` to `None` (cancel, or reopen to edit): save the draft without the marker *first*. If that fails, refuse with "Couldn't cancel it, so it may still send", so a cancel never only half happens.
- `reschedule` to now (Send now): no draft change; the Mac sends it as today.
- The MCP `schedule_send` tool goes through the same path.
- `send_due` doesn't change: when the script has already sent an email, the Mac gets a 404 and drops the row.
- Update the `shortcut:` note above `send_due`.

**The script** (`scripts/send-later.gs`, plus setup steps in the README):
- A time-driven trigger runs every 5 minutes.
- It reads each draft's `X-Shift-Send-At`, and sends with `draft.send()` the ones that are due.
- When a send fails, it emails Nic once for that draft (remembered in `PropertiesService`) and tries again next run.
- Setup is once per account: paste the script, run `install()` to create the trigger, approve access.

## Constraints and known limits

- Apps Script on a personal Gmail account can send to about 100 recipients a day, and Workspace accounts about 1,500. Its total trigger runtime is 90 minutes a day; a run every 5 minutes uses far less.
- Recipients can see the `X-Shift-Send-At` header if they view the raw message. It's harmless, and accepted.
- If the Mac and the script both try to send in the same moment, Gmail's draft send should let only one through. To confirm in testing.

## To check first (a spike, before building)

1. Gmail keeps a custom `X-` header on a draft saved through the API.
2. Apps Script's `GmailDraft.getMessage().getHeader("X-Shift-Send-At")` reads it.

If either fails, the fallback marker is a user label such as `Shift/Scheduled`, with the time in the label name.

## Left to the builder

The script's exact code, the README wording, and the error text.
