# Shift release-candidate review

29 November 2026 · macOS · `prod-ready/combined` (`prod-ready/astra` with `prod-ready/opus` applied on top)

The branch passes the automated checks and the native demo exercises the core reading and writing flows. Public release still depends on provider interoperability, Google OAuth verification status, and a signed upgrade from an installed version. All mailbox data used in this review was synthetic.

## Behaviour

| Area | Changes verified |
| --- | --- |
| Gmail sync and older mail | Charge body and metadata fetches at their respective costs. Limit the background allowance to 3,600 units per tick at long intervals. Preserve the previous page cursor after an error. Scroll through cached pages beyond 1,000 conversations. Find drafts beyond the first Gmail draft page. |
| Mailbox actions | Commit optimistic label updates with their replay records. Keep pending labels while fetching bodies. Undo restores each selected conversation’s original labels and brings rows back in search results. Archive outside the Inbox says so instead of doing nothing. A fetch keeps a thread's queued label changes on top of Gmail's copy, a 401 keeps them queued, and a thread that keeps failing joins the backfill queue instead of holding the history cursor. Permanent deletion waits for server confirmation and preserves messages outside the target bin. A disconnected IMAP login leaves operations queued. |
| Reader and search | Late messages, labels and search results stay with their originating view. Archiving can return to the list. Keyboard focus is visible. The reader releases older prefetched conversations. |
| Composer | Save and send wait for attachment reads and draft recipient details. Failed saves preserve edits through navigation, quit and update restart. Send later validates the time and the latest saved draft. Old Undo actions cannot cancel another delivery. Switching From inserts the new signature above a forwarded original. Opening a draft opens the draft itself even after a reply arrived; Reply never answers the user's own draft; Return in a field no longer sends; ⌘Z takes back a send still counting down. |
| Invites, codes and AI | The native fixture exercises RSVP and code display. Future and out-of-range timestamps cannot surface fresh codes, and account numbers and IDs are not read as codes. AI replies and generated text stay with the originating conversation and composer. |
| IMAP and updates | IMAP keeps read and pin flags, moves into renamed folders and dates mail by arrival; a scheduled IMAP send isn't sent twice after a quit mid-filing. IMAP threading finds a message's conversation through an indexed reference table (schema 8) rather than scanning every stored message. A background update that fails to install is offered instead, and one installed in the background stays one click away. |
| Accounts | New cache names distinguish addresses that used to collide. Existing caches reopen under their saved account. Demo accounts, settings and Keychain operations are isolated from the installed app. |

## Preferences

Notifications → Toast duration offers Automatic, 4, 8, 15 or 30 seconds for toasts with Undo; toasts without a button stay half as long (at least four seconds), and Automatic keeps eight and four. Hovering pauses a toast. The independent Undo send delay (Composer → Sending) is Off, 3, 5, 10, 20 or 30 seconds, with a three-second default; its countdown follows the scheduled delivery deadline and closes when the email goes. General → Reading → After archiving or deleting opens the next or previous email, or returns to the list. Composer → Check before sending asks first about a missing subject or a mentioned attachment that isn't there, on the Mac and in an iPhone sheet. Appearance makes sender-domain logo lookup opt-in.

Settings order is **General → Accounts → Inbox → Composer → Notifications → Appearance → Accessibility → Keyboard shortcuts → Swipes → AI**: most used first, related options together, and AI (keys, mail sent to a provider) last. Scheduling's options are Composer → Send later. General runs Reading, Sync, Startup, Updates; Composer runs Sending, Replying, Signature, Send later. Account removal stays last in each account. The ⌘K palette lists the same sections.

## Security

The reader sanitises mail with DOMPurify and runs its packaged frame script in an opaque-origin sandbox. Quote and HTML signature previews disable scripts. The release CSP excludes the Vite WebSocket. Remote images require permission. Sender-controlled HTML attributes, RSVP states and configurable colours received additional validation. The main window has explicit Tauri command permissions. Database queries bind mail and search values as parameters.

OAuth uses PKCE. Refresh tokens, IMAP passwords and provider keys use Keychain. IMAP validates TLS through the platform verifier. SMTP uses implicit TLS on port 465 and STARTTLS on the submission path. AI requests go directly to the selected provider and stop at redirects. Signing in with Google to an address already added over IMAP is refused (it would overwrite its password), the sign-in loopback only ends on our own state, saved file names drop bidi and format characters, the opener permission allows http, https and mailto only, and the email frame turns off DNS prefetch and opens MathML and SVG links outside the frame. Configured local-network AI endpoints still permit HTTP. The local SQLite mail cache relies on filesystem permissions and device encryption.

Bun reported no vulnerabilities across 111 packages. The project-configured Cargo audit checked 612 dependencies and reported the unmaintained transitive crate `pin-utils` 0.1.1. Security verification here covered source, generated policy and fixture behaviour. The repository’s Google verification guide records the submission and assessment work separately.

## Performance

The median of five redraws with 1,000 unchanged fixture rows fell from **359 ms to 7 ms** on the Mac Mini. The native test also verifies that an unchanged row keeps its DOM node and that a changed subject appears on screen. A pending-operation index avoids scanning the journal per thread. A small label, Trash or Spam lists from its own rows: about 35 ms to under 1 ms per account on a 100,000-thread test database. Listing scheduled mail skips attachment payloads.

An unbundled optimised native build with two in-memory accounts reached its first painted inbox **872, 386 and 398 ms** after process launch. The benchmark used a separate app identity and a measurement callback. The app process used **124–126 MiB** after the UI smoke checks, excluding WebKit helper processes. These measurements cover a fresh process on the same system with warm filesystem caches on repeat runs. Deep scrolling still grows the DOM, local search scans the cache, and the main JavaScript bundle remains about 670 kB before compression.

## Verification and remaining limits

- All six required checks ran before every commit. Final results on the combined branch were 109 Bun tests and 94 Rust tests passed. Two explicitly real-account IMAP tests were skipped. The frontend typecheck, Vite build, site build, formatting and Clippy passed.
- The native demo smoke test passed on the combined branch (1,000-row redraw median 7 ms). Run `bun run test:demo` with port 1420 free for the reproducible native smoke test. It checks reading, composing, replying, archiving and undoing, settings, RSVP, one-time codes, demo isolation and large-list redraws.
- Live Gmail sign-in and delivery, IMAP/SMTP provider interoperability, a configured AI provider, OS notification delivery and a signed updater installation were outside the fixture run. Google verification status was not independently confirmed.
- IMAP initially retrieves the newest 200 messages per folder and searches cached mail. Send later needs Shift running and catches up at the next launch. SMTP delivery after a crash can be ambiguous. A populated multi-account cache and attachment-heavy long-running sessions still need release profiling.
