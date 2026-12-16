// Writing email, shared by the Mac's composer and the phone's compose sheet: the open email's state, drafts saved to
// Gmail as you type, sending (with Undo send), Send later, replies and forwards, signatures, attachments, reopening
// drafts and scheduled emails. It reaches the backend through `invoke` and the screen through the UI's `ComposeView`.
import { invoke as tauriInvoke } from "@tauri-apps/api/core";
import { type Editor, generateHTML, generateJSON } from "@tiptap/core";
import { type OutFile, checkSize, readFile } from "../attachments";
import { docToText, emailHtml, messageEnd, textToHtml } from "../compose";
import { bareEmail, displayName, isValidAddress, splitAddresses, splitList } from "../recipients";
import { formatWhen } from "../schedule";
import { accountSettings, settings, signatureFor } from "../settings";
import type { Toast, ToastOptions } from "../toast";
import type { ReplyKind } from "../email-view";
import type { Fields, Invoke, MailCore, Message } from "./mail";

export type ReplyContext = { thread_id: string; in_reply_to: string; references: string };

export type ComposeOptions = {
  title?: string;
  context?: ReplyContext | null;
  inline?: boolean;
  draftId?: string | null;
  touched?: boolean;
  /** Which account sends it. Replies use the thread's account. */
  account?: string;
  /** Which saved signature it carries: an account's address (its own, else the default) or `DEFAULT_SIGNATURE`. */
  signature?: string;
  attachments?: OutFile[];
  /** A scheduled email being edited: its send time, which closing the composer keeps. */
  resumeAt?: number | null;
  /** The Drafts row it was opened from, dropped from the list when the draft is discarded. */
  thread?: string | null;
};
export type ComposeState = Required<ComposeOptions>;

/** What the open composer holds: the fields as typed (`body` is the editor's HTML), the email as sent, and how many
 * characters the user wrote above the signature and the quote. */
export type Content = { fields: Fields; text: string; html: string; written: number; own?: string };

/** A new email becomes a draft once this much is written (body plus a subject of its own), so a stray keystroke or a
 * From switch doesn't leave a draft holding only the signature. Recipients or files make one at once. */
export const MIN_DRAFT_CHARS = 10;

/** The screen a composer core draws on: the Mac's dialog or the phone's sheet. */
export type ComposeView = {
  /** An email is about to open (before the one open now is closed). */
  opening?(): void;
  /** Shows the composer for `state`, filled with `fields`. */
  show(fields: Fields, state: ComposeState): void | Promise<void>;
  /** Takes it off screen. */
  hide(): void;
  read(): Content;
  status(text: string): void;
  error(text: string): void;
  /** The open email's files changed. */
  files(): void;
  /** Send is under way (true) or over. */
  busy?(on: boolean): void;
  /** A draft was closed and kept. */
  kept?(fields: Fields, state: ComposeState): void;
  /** A draft opened from the Drafts list was discarded. */
  discarded?(thread: string): void;
  /** The quoted original for a reply or forward, under `header`. */
  quote(m: Message, header: string): string;
  toast(msg: string, opts?: ToastOptions): Toast;
  /** Asks a yes/no question (Check before sending); without it the composer doesn't ask. */
  confirm?(title: string, message: string, yes: string): Promise<boolean>;
  /** Where drafts are kept, for messages: "in Gmail" or "on your mail server". */
  where(): string;
  /** When the open email is set to send (null: on Send), so it can show beside Send. */
  sendAt?(at: number | null): void;
};

/** Picks the default signature from Settings → Composer, whatever the account. No address is spelled like this. */
export const DEFAULT_SIGNATURE = "default";

/** The signature block for `key` (an account's address or `DEFAULT_SIGNATURE`; "-- " separator for text, the email
 * convention), or "" if it's empty. */
export function signatureBlock(key: string) {
  const sig = signatureFor(key);
  if (sig.mode === "html") return sig.html.trim() ? `<p></p><div data-signature="${key.replace(/"/g, "&quot;")}"></div>` : "";
  return sig.text.trim() ? `<p></p>${textToHtml(`-- \n${sig.text.trim()}`)}` : "";
}

/** An empty line to write on, then the account's signature. */
export const signature = (account: string) => "<p></p>" + signatureBlock(account);

/** The editor's email as sent, HTML plus a plain-text version, and how much the user wrote in it. */
export function editorContent(editor: Editor, signature: string | undefined) {
  const sigHtml = signatureFor(signature).html;
  const sigText =
    new DOMParser().parseFromString(sigHtml.replace(/<br\s*\/?>/gi, "\n"), "text/html").body.textContent ?? "";
  const own = editor.state.doc.textBetween(0, messageEnd(editor.state.doc), " ").replace(/\s+/g, " ").trim();
  return {
    text: docToText(editor.state.doc, sigText),
    html: emailHtml(editor.getHTML(), sigHtml),
    written: own.length,
    own,
  };
}

// "attached", "attachment", "enclosed", "adjunto", "pièce jointe", "anbei", "allegato": the words people write when
// they mean to add a file.
const MENTIONS_FILE =
  /\b(attach(ed|ing|ment|ments)?|enclosed|i'?ve included|adjunt[oa]s?|te env[ií]o|pi[eè]ces? jointes?|ci-joint|anbei|im anhang|allegat[oi])\b/i;

/** Why the email may not be ready to go: a missing subject, or a file mentioned (in what the user wrote) but not
 * attached. Null when it looks fine. */
export function sendWarning(subject: string, own: string, files: number): { title: string; message: string } | null {
  if (!files && MENTIONS_FILE.test(own))
    return { title: "Send without an attachment?", message: "Your email mentions an attachment, but there isn't one." };
  if (!subject.trim()) return { title: "Send without a subject?", message: "This email has no subject." };
  return null;
}

/** After a From change or a signature pick: the `to` signature replaces the `from` one, unless the old block no longer
 * appears as inserted (edited). */
export function swapSignature(editor: Editor, from: string, to: string) {
  const before = signatureBlock(from);
  const after = signatureBlock(to);
  if (!before) {
    if (after) editor.commands.insertContentAt(messageEnd(editor.state.doc), after, { updateSelection: false });
    return;
  }
  const exts = editor.extensionManager.extensions;
  const normal = (html: string) => (html ? generateHTML(generateJSON(html, exts), exts) : "");
  // A reopened draft's signature came back without its account.
  const body = editor.getHTML().replace('data-signature=""', `data-signature="${from.replace(/"/g, "&quot;")}"`);
  const previous = normal(before);
  if (!body.includes(previous)) return;
  const { from: start, to: end } = editor.state.selection;
  editor
    .chain()
    .setContent(
      body.replace(previous, () => normal(after)),
      { emitUpdate: false },
    )
    .setTextSelection({ from: start, to: end })
    .run();
}

/** The editing instructions in the Write with AI menu. */
export const AI_EDITS: [label: string, icon: string, instruction: string][] = [
  ["Improve writing", "wand", "Improve the writing: clearer and more natural, same meaning, roughly the same length."],
  ["Make shorter", "arrows-diagonal-minimize-2", "Make it shorter and more direct, keeping everything important."],
  ["Make friendlier", "mood-smile", "Make it warmer and friendlier."],
  ["Make more formal", "tie", "Make it more formal and professional."],
  ["Fix spelling & grammar", "text-spellcheck", "Fix spelling, grammar and punctuation only. Change nothing else."],
];

/** The selection, or everything above the signature and the quoted original (and its "On …, X wrote:" line). */
export function ownText(editor: Editor): { from: number; to: number; text: string } {
  const { doc, selection } = editor.state;
  if (!selection.empty)
    return { from: selection.from, to: selection.to, text: doc.textBetween(selection.from, selection.to, "\n\n") };
  const to = messageEnd(doc);
  return { from: 0, to, text: doc.textBetween(0, to, "\n\n").trim() };
}

/** Quoted history in an HTML email: Gmail, Apple Mail, Thunderbird, Yahoo and Outlook (as public/email-frame.js folds it). */
const QUOTE_HTML = ".gmail_quote, blockquote[type=cite], .moz-cite-prefix, .yahoo_quoted, #divRplyFwdMsg, #appendonsend";
/** Where quoted history starts in a plain-text email: "On … wrote:" (it can wrap onto a second line), Outlook's
 * "-----Original Message-----" or "From: … Sent:" header, or the first "> " line. */
const QUOTE_TEXT = [
  /^On [^\n]*(\n[^\n]*)?wrote:\s*$/m,
  /^-{2,}\s*Original Message\s*-{2,}/im,
  /^From: [^\n]*\n(Sent|Date): /m,
  /^>/m,
];

/** An email's own text for the AI, without the quoted history under a reply: the conversation's earlier emails are
 * sent separately, and the quote could crowd out what this one says. An email that's all quote keeps it. */
export function messageText(m: Pick<Message, "text" | "html">) {
  const tidy = (t: string) => t.replace(/\n{3,}/g, "\n\n").trim();
  let text: string;
  if (m.text != null) {
    const cut = Math.min(...QUOTE_TEXT.map((re) => m.text!.search(re)).filter((i) => i >= 0), m.text.length);
    text = m.text.slice(0, cut);
    if (!text.trim()) text = m.text;
  } else {
    const body = new DOMParser().parseFromString(m.html ?? "", "text/html").body;
    const full = body.textContent ?? "";
    for (const q of body.querySelectorAll(QUOTE_HTML)) {
      // The quote is that element and everything after it in its block (Outlook puts the header first).
      while (q.nextSibling) q.nextSibling.remove();
      q.remove();
    }
    text = body.textContent?.trim() ? body.textContent : full;
  }
  return tidy(text);
}

export type Composer = ReturnType<typeof createComposer>;

export function createComposer(mail: MailCore, view: ComposeView, invoke: Invoke = tauriInvoke as Invoke) {
  let state: ComposeState | null = null;
  let timer: ReturnType<typeof setTimeout> | undefined;
  let queue: Promise<unknown> = Promise.resolve();
  let closing: Promise<void> | null = null;
  /** Composers being sent or scheduled: a second ⌘↩ or tap during the first must not send the email twice. */
  const submitting = new WeakSet<ComposeState>();
  /** Attachment reads and reopened draft details must finish before saving or sending. */
  const pendingInputs = new WeakMap<ComposeState, Promise<void>>();
  /** The send still in its Undo countdown, so ⌘Z can take it back after another toast replaced its own. */
  let undoable: { until: number; cancel: () => void } | null = null;

  /** Recipients and subject as each composer opened, so a reply's own don't count as written. */
  const openedWith = new WeakMap<ComposeState, Fields>();

  const fields = () => view.read().fields;

  /** The message as the backend expects it: HTML from the editor plus a plain-text version. */
  function payload(s: ComposeState): Record<string, unknown> {
    const c = view.read();
    return {
      to: c.fields.to ?? "",
      cc: c.fields.cc ?? "",
      bcc: c.fields.bcc ?? "",
      subject: c.fields.subject ?? "",
      body: c.text,
      html: c.html,
      from_name: accountSettings(s.account).name,
      ...(s.context ?? {}),
      thread_id: s.context?.thread_id || null,
      attachments: s.attachments,
    };
  }

  /** Whether the open email is worth a draft: an existing draft keeps anything left in it, a new one needs files,
   *  recipients added, or `MIN_DRAFT_CHARS` written. */
  function hasContent() {
    if (!state?.touched) return false;
    const c = view.read();
    const f = c.fields;
    if (state.attachments.length) return true;
    if (state.draftId || state.thread) return !!(c.written || f.subject?.trim() || f.to || f.cc || f.bcc);
    const was = openedWith.get(state) ?? {};
    if ((["to", "cc", "bcc"] as const).some((k) => f[k] && f[k] !== was[k])) return true;
    const subject = f.subject?.trim() ?? "";
    return c.written + (subject === (was.subject?.trim() ?? "") ? 0 : subject.length) >= MIN_DRAFT_CHARS;
  }

  function touch() {
    if (!state) return;
    state.touched = true;
    clearTimeout(timer);
    // drafts.update replaces the whole message, so every save re-uploads the files; with big ones, save less often.
    const bytes = state.attachments.reduce((n, f) => n + f.size, 0);
    timer = setTimeout(() => void (hasContent() && saveCurrent()), bytes > 1_000_000 ? 15_000 : 1500);
  }

  /**
   * Saves are queued, so a slow save can't race the next one into creating a duplicate draft. Resolves to whether this
   * save reached Gmail.
   */
  function save(s = state, draft = s && payload(s)): Promise<boolean> {
    clearTimeout(timer);
    if (!s || !draft) return queue.then(() => true);
    view.status("Saving…");
    // The account is fixed now; the draft id is read when the save runs, after the saves queued before it.
    const account = s.account;
    const saved = queue.then(() =>
      invoke<string>("save_draft", { account, draft, draftId: s.draftId })
        .then((id) => {
          s.draftId = id;
          if (state === s) view.status("Saved");
          return true;
        })
        .catch(() => {
          if (state === s) view.status("Not saved — will retry");
          return false;
        }),
    );
    queue = saved;
    return saved;
  }

  async function saveCurrent() {
    const s = state;
    if (!s) return false;
    if (pendingInputs.has(s)) await pendingInputs.get(s);
    return state === s && save(s);
  }

  const ui = (s: ComposeState, f: Fields) => ({ fields: f, opts: { title: s.title, context: s.context } });

  /** Schedules an edited scheduled email again for the time it had (`resumeAt`). */
  const resume = (s: ComposeState, draft: unknown, f: Fields) =>
    invoke<number>("schedule_send", { account: s.account, draft, draftId: s.draftId, sendAt: s.resumeAt, ui: ui(s, f) });

  /** Resolves to the new composer, or nothing when the email already open stayed open (its draft couldn't be saved). */
  async function open(f: Fields = {}, opts: ComposeOptions = {}) {
    view.opening?.();
    if (state || closing) {
      await close();
      // Its draft couldn't be saved, so it came back open: keep it rather than replace it.
      if (state) return;
    }
    return show(f, opts);
  }

  async function show(f: Fields, opts: ComposeOptions) {
    const inline = !!opts.inline && !!mail.selected && (!opts.context || opts.context.thread_id === mail.selected);
    state = {
      title: opts.title ?? "New Email",
      context: opts.context ?? null,
      inline,
      draftId: opts.draftId ?? null,
      touched: !!opts.touched,
      account: opts.account ?? mail.defaultAccount(),
      signature: "",
      attachments: opts.attachments ?? [],
      resumeAt: opts.resumeAt ?? null,
      thread: opts.thread ?? null,
    };
    state.signature = opts.signature ?? state.account;
    const s = state;
    await view.show(f, s);
    // One reopened after a failed save was already written in: nothing in it was there to begin with.
    if (state !== s) return;
    view.sendAt?.(s.resumeAt ?? null);
    if (!opts.touched) openedWith.set(s, fields());
    view.error("");
    view.status(s.draftId ? "Saved" : "");
    return s;
  }

  /** Closes the composer, keeping the draft (default) or deleting it. */
  // Discard chosen while a keep-close still waits on files: the composer is still on screen, so Discard wins.
  let discardWhileClosing = false;
  function close(discard = false) {
    if (closing) discardWhileClosing ||= discard;
    else
      closing = finishClose(discard).finally(() => {
        closing = null;
        discardWhileClosing = false;
      });
    return closing;
  }

  async function finishClose(discard: boolean) {
    const s = state;
    // Mid-send: the send closes it, and a save now would recreate the draft being sent.
    if (!s || submitting.has(s)) return;
    if (pendingInputs.has(s)) await pendingInputs.get(s);
    if (state !== s) return;
    discard ||= discardWhileClosing;
    const f = fields();
    if (!discard && s.resumeAt) {
      const problem = recipientProblem(f);
      if (problem) return view.error(`${problem}, or remove the send time to keep it as a draft.`);
    }
    const keep = !discard && (!!s.resumeAt || hasContent());
    const draft = keep ? payload(s) : null;
    state = null;
    clearTimeout(timer);
    view.hide();
    if (discard) {
      if (s.thread) view.discarded?.(s.thread);
      await queue;
      if (s.draftId) invoke("delete_draft", { account: s.account, draftId: s.draftId }).catch(() => {});
    } else if (keep) {
      if (await save(s, draft)) {
        // Saving only reaches Gmail; a sync brings the draft into its conversation (and Drafts) now rather than on
        // the next tick, so it shows in the open conversation as soon as the composer closes.
        void invoke("sync_now").catch(() => {});
        if (!s.resumeAt) return view.kept?.(f, s);
        if (s.resumeAt <= Date.now()) return void view.toast("Its send time passed while you edited, so it's in Drafts");
        return resume(s, draft, f).then(
          (id) =>
            void view.toast(`Scheduled for ${formatWhen(new Date(s.resumeAt!))}`, {
              action: {
                label: "Undo",
                run: () =>
                  void invoke("reschedule", { account: s.account, id, sendAt: null }).then(
                    () => open(f, { ...s, touched: true, resumeAt: null }),
                    (err) => void view.toast(String(err), { kind: "error" }),
                  ),
              },
            }),
          (err) => void view.toast(`Couldn't schedule it again, so it's in Drafts: ${err}`),
        );
      }
      await show(f, { ...s, touched: true });
      view.error(
        `Couldn't save this draft ${view.where()}, so it's still open. Check your connection and close it again.`,
      );
    }
  }

  const replyOrigin = new WeakMap<ComposeState, { account: string; thread_id: string }>();

  /** Sends from another account. A Gmail draft lives in one account, so it's deleted there (after any save already
   *  queued) and the next save creates it in the new one. */
  function setAccount(account: string) {
    const s = state;
    if (!s || s.account === account) return;
    const prev = s.account;
    queue = queue.then(() => {
      const id = s.draftId;
      s.draftId = null;
      if (id) return invoke("delete_draft", { account: prev, draftId: id }).catch(() => {});
    });
    // A thread id belongs to one mailbox: from another account the reply threads by In-Reply-To alone.
    if (s.context) {
      const o = replyOrigin.get(s) ?? { account: prev, thread_id: s.context.thread_id };
      replyOrigin.set(s, o);
      s.context = { ...s.context, thread_id: account === o.account ? o.thread_id : "" };
    }
    s.account = account;
    s.signature = account;
  }

  function recipientProblem(f: Fields) {
    const all = [f.to ?? "", f.cc ?? "", f.bcc ?? ""].flatMap(splitList);
    if (!all.length) return "Add at least one recipient";
    const bad = all.find((a) => !isValidAddress(a));
    return bad ? `Check this address: ${bad}` : "";
  }

  function prepare(s: ComposeState, work: () => Promise<void>) {
    const next = (pendingInputs.get(s) ?? Promise.resolve())
      .then(async () => {
        if (state === s) await work();
      })
      .finally(() => {
        if (pendingInputs.get(s) === next) pendingInputs.delete(s);
      });
    pendingInputs.set(s, next);
    return next;
  }

  /** Check before sending: false when the user chose to go back to the email. */
  async function readyToSend(s: ComposeState) {
    if (!settings.composer.checkBeforeSend || !view.confirm) return true;
    const c = view.read();
    const warning = sendWarning(c.fields.subject ?? "", c.own ?? "", s.attachments.length);
    if (!warning) return true;
    return (await view.confirm(warning.title, warning.message, "Send anyway")) && state === s;
  }

  async function send() {
    const s = state;
    // With a send time showing beside it, Send schedules it the way closing does.
    if (s?.resumeAt && view.sendAt) {
      if (s.resumeAt <= Date.now()) return view.error("That send time has passed. Pick a new one or remove it.");
      return void (await close());
    }
    if (!s || submitting.has(s)) return;
    submitting.add(s);
    await pendingInputs.get(s);
    if (state !== s) return void submitting.delete(s);
    const problem = recipientProblem(fields());
    if (problem) {
      submitting.delete(s);
      return view.error(problem);
    }
    if (!(await readyToSend(s))) return void submitting.delete(s);
    const draft = payload(s);
    const f = fields();
    // Let any pending save finish first, so it can't recreate the draft after it's been sent.
    clearTimeout(timer);
    await queue;
    const reopen = (msg = "") => open(f, { ...s, touched: true }).then(() => view.error(msg));
    const delay = settings.composer.undoSendSeconds;
    if (delay > 0) {
      // Undo send goes through the scheduled queue, due in `delay` seconds: it's saved in Drafts and on this device, so
      // quitting or restarting for an update during the countdown still sends it, and Undo cancels the schedule.
      let id: number;
      let sendAt: number;
      try {
        if (!(await save(s, draft)))
          throw new Error("Couldn't save it to Drafts, so it wasn't sent. Check your connection and try again");
        sendAt = Date.now() + delay * 1000;
        id = await invoke<number>("schedule_send", {
          account: s.account,
          draft,
          draftId: s.draftId,
          sendAt,
          ui: ui(s, f),
        });
      } catch (err) {
        submitting.delete(s);
        return view.error(err instanceof Error ? err.message : String(err));
      }
      state = null;
      view.hide();
      const cancel = () => {
        clearInterval(tick);
        sending.close();
        if (undoable?.cancel === cancel) undoable = null;
        invoke("reschedule", { account: s.account, id, sendAt: null }).then(
          () => reopen(),
          (err) => void view.toast(String(err)),
        );
      };
      undoable = { until: sendAt, cancel };
      const remaining = () => Math.ceil((sendAt - Date.now()) / 1000);
      if (remaining() <= 0) return;
      const sending = view.toast(`Sending in ${remaining()}s…`, {
        expiresAt: sendAt,
        action: { label: "Undo", run: cancel },
      });

      // open: another toast may have replaced this one mid-countdown.
      const tick = setInterval(() => {
        const left = remaining();
        if (!sending.open || left <= 0) return clearInterval(tick);
        sending.setMessage(`Sending in ${left}s…`);
      }, 1000);
      return;
    }
    view.busy?.(true);
    try {
      await invoke("send", { account: s.account, draft, draftId: s.draftId });
      state = null;
      view.hide();
      view.toast("Message sent", { kind: "success" });
    } catch (err) {
      // Still open: the user can fix the problem and send again.
      submitting.delete(s);
      view.error(String(err));
    } finally {
      view.busy?.(false);
    }
  }

  /** Send later. Resolves to whether it was scheduled. */
  async function schedule(at: Date): Promise<boolean> {
    const s = state;
    if (!s || submitting.has(s)) return false;
    submitting.add(s);
    await pendingInputs.get(s);
    if (state !== s) return (submitting.delete(s), false);
    const problem = recipientProblem(fields());
    if (problem) {
      submitting.delete(s);
      return (view.error(problem), false);
    }
    if (!(at.getTime() > Date.now())) {
      submitting.delete(s);
      return (view.error("Pick a time in the future"), false);
    }
    if (!(await readyToSend(s))) return (submitting.delete(s), false);
    const draft = payload(s);
    const f = fields();
    // Saved to Gmail Drafts first, so the email is safe there (and visible on other devices) until it goes out.
    try {
      if (!(await save(s, draft)))
        throw new Error("Couldn't save the latest draft. Check your connection and schedule it again.");
      const id = await invoke<number>("schedule_send", {
        account: s.account,
        draft,
        draftId: s.draftId,
        sendAt: at.getTime(),
        ui: ui(s, f),
      });
      state = null;
      view.hide();
      view.toast(`Scheduled for ${formatWhen(at)}`, {
        action: {
          label: "Undo",
          run: () =>
            void invoke("reschedule", { account: s.account, id, sendAt: null }).then(
              () => open(f, { ...s, touched: true, resumeAt: null }),
              (err) => void view.toast(String(err), { kind: "error" }),
            ),
        },
      });
      return true;
    } catch (err) {
      submitting.delete(s);
      view.error(String(err));
      return false;
    }
  }

  /** Sets when the open email goes out, or clears it (null). It's scheduled when the composer closes, so it can still
   *  be edited meanwhile. */
  async function setSendAt(at: Date | null): Promise<boolean> {
    const s = state;
    if (!s) return false;
    if (at) {
      const problem = recipientProblem(fields());
      if (problem) return (view.error(problem), false);
      if (!(at.getTime() > Date.now())) return (view.error("Pick a time in the future"), false);
      // Asked once, when it's first scheduled, not again on each change of time.
      if (!s.resumeAt && (!(await readyToSend(s)) || state !== s)) return false;
    }
    s.resumeAt = at?.getTime() ?? null;
    view.error("");
    view.sendAt?.(s.resumeAt);
    return true;
  }

  /** Adds files picked or dropped by the user, up to Gmail's limit. */
  async function addFiles(list: Iterable<File>, read: (f: File) => Promise<OutFile> = readFile) {
    const s = state;
    if (!s) return;
    const files = Array.from(list);
    return prepare(s, async () => {
      for (const file of files) {
        const tooBig = checkSize(s.attachments, file.size);
        if (tooBig) {
          view.error(tooBig);
          break;
        }
        const f = await read(file).catch(() => null);
        if (state !== s) return;
        if (!f) {
          view.error(`Couldn't attach ${file.name}`);
          continue;
        }
        s.attachments.push(f);
        view.files();
        touch();
      }
    });
  }

  function removeFile(i: number) {
    if (!state) return;
    state.attachments.splice(i, 1);
    view.files();
    touch();
  }

  async function downloadFiles(s: ComposeState, m: Message, account: string) {
    for (const a of m.attachments) {
      const name = a.filename || "attachment";
      // Same 25 MB limit as files added by hand, checked before downloading; smaller files after it can still fit.
      const tooBig = checkSize(s.attachments, a.size);
      if (tooBig) {
        view.error(`${name} wasn't attached. ${tooBig}`);
        continue;
      }
      const data = await invoke<string>("attachment_data", { account, message: m.id, idx: a.idx }).catch(() => null);
      if (state !== s) return;
      if (data === null) {
        view.toast(`Couldn't attach ${name}`, { kind: "error" });
        continue;
      }
      s.attachments.push({ name, mime: a.mime, data, size: a.size });
      view.files();
    }
  }

  /** Adds `m`'s files to the open composer (a forward, a reopened draft). Send waits for them (`pendingInputs`). */
  function attachFrom(m: Message, account: string) {
    const s = state;
    if (!s) return Promise.resolve();
    return prepare(s, () => downloadFiles(s, m, account));
  }

  /** Replies to or forwards `last`: the newest message, or the one whose own buttons were clicked. */
  function reply(kind: ReplyKind, last = mail.messages.findLast((m) => !m.draft) ?? mail.messages.at(-1)) {
    if (!last || !mail.selected) return;
    const thread = mail.threads.find((t) => t.id === mail.selected);
    const account = thread?.account ?? mail.defaultAccount();
    const notMe = (a: string) => !mail.accounts.includes(bareEmail(a));
    const when = new Date(last.date).toLocaleString();
    const inline = settings.composer.replyIn === "inline";
    if (kind === "forward") {
      const header = textToHtml(
        `---------- Forwarded message ----------\nFrom: ${last.sender}\nDate: ${when}\nSubject: ${last.subject}\nTo: ${last.recipients}`,
      );
      const opened = open(
        {
          subject: /^fwd?:/i.test(last.subject) ? last.subject : `Fwd: ${last.subject}`,
          body: signature(account) + view.quote(last, header),
        },
        { title: "Forward", inline, account },
      );
      return opened.then((s) => (s && state === s ? attachFrom(last, account) : undefined));
    }
    const mine = !notMe(last.sender);
    const primary = mine ? splitAddresses(last.recipients) : [last.reply_to || last.sender];
    const others = kind === "all" ? [...splitAddresses(last.recipients), ...splitAddresses(last.cc)] : [];
    const cc = [...new Set(others.filter((a) => notMe(a) && !primary.some((p) => bareEmail(p) === bareEmail(a))))];
    const header = textToHtml(`On ${when}, ${displayName(last.sender)} wrote:`);
    return open(
      {
        to: primary.join(", "),
        cc: cc.join(", "),
        subject: /^re:/i.test(last.subject) ? last.subject : `Re: ${last.subject}`,
        body: signature(account) + (settings.composer.quoteOriginal ? view.quote(last, header) : ""),
      },
      {
        title: kind === "all" ? "Reply all" : "Reply",
        context: { thread_id: mail.selected, in_reply_to: last.message_id, references: last.refs },
        inline,
        account,
      },
    );
  }

  /** A new email from the default account, with its signature. */
  const write = (f: Fields = {}) => {
    const account = mail.defaultAccount();
    return open({ body: signature(account), ...f }, { account });
  };

  /**
   * Opens a Drafts row in the composer straight from the cache; the Gmail draft id and Bcc (which the cache doesn't
   * keep) are looked up meanwhile, queued ahead of any save so an early save replaces this draft instead of adding one.
   * False when it isn't there, so the email opens read-only instead.
   */
  async function openDraft(id: string, setBcc: (bcc: string) => void): Promise<boolean> {
    const account = mail.threads.find((t) => t.id === id)?.account ?? mail.defaultAccount();
    const lookup = invoke<[string, string, string] | null>("find_draft", { account, thread: id }).catch(() => null);
    const msgs = await invoke<Message[]>("thread", { account, id }).catch(() => [] as Message[]);
    const drafts = msgs.filter((m) => m.draft);
    const foundMessage = drafts.length === 1 ? undefined : (await lookup)?.[1];
    const m = drafts.length === 1 ? drafts[0] : msgs.find((m) => m.id === foundMessage);
    if (!m) return false;
    const earlier = msgs
      .slice(0, msgs.indexOf(m))
      .filter((m) => !m.draft)
      .at(-1);
    const s = await open(
      { to: m.recipients, cc: m.cc, subject: m.subject, body: m.html ?? textToHtml(m.text ?? "") },
      {
        title: "Draft",
        account,
        inline: false,
        thread: id,
        context: earlier ? { thread_id: id, in_reply_to: earlier.message_id, references: m.refs } : null,
      },
    );
    if (!s) return true;
    void prepare(s, async () => {
      const found = await lookup;
      // Gmail gives a draft a new message id on every save, so the id only picks between several drafts in a thread.
      if (!found || (drafts.length !== 1 && found[1] !== m.id)) {
        if (state === s) view.error(`Couldn't find this draft ${view.where()}; saving makes a new one.`);
        return;
      }
      const [draftId, , bcc] = found;
      s.draftId = draftId;
      if (state !== s) return;
      view.status("Saved");
      if (bcc && !fields().bcc) {
        setBcc(bcc);
      }
    });
    void attachFrom(m, account);
    return true;
  }

  /** Opening a scheduled email pauses it while it's edited; closing the composer schedules it again for the same time. */
  async function editScheduled(id: string) {
    const r = mail.scheduledRows.get(id);
    if (!r) return;
    // Close what's open first: once taken off the schedule, it must open, not wait behind a draft that can't save.
    if (state) await close();
    if (state) return;
    // One step in the backend, so it can't be sent between reading it and taking it off the schedule.
    let attachments: OutFile[] | null;
    try {
      attachments = await invoke<OutFile[] | null>("take_scheduled", { account: r.account, id: r.id });
    } catch (err) {
      mail.refresh();
      return void view.toast(String(err), { kind: "error" });
    }
    await open(r.ui.fields, {
      ...(r.ui.opts as ComposeOptions),
      account: r.account,
      draftId: r.draft_id,
      attachments: attachments ?? [],
      touched: true,
      inline: false,
      resumeAt: r.send_at,
    });
    view.toast("Paused while you edit. Closing keeps it scheduled.");
  }

  function scheduledAction(action: string, id: string) {
    const r = mail.scheduledRows.get(id);
    if (!r) return;
    if (action === "edit") return editScheduled(id);
    if (action === "sendNow")
      return invoke("reschedule", { account: r.account, id: r.id, sendAt: Date.now() }).then(
        () => void view.toast("Sending now…"),
        (err) => void view.toast(String(err), { kind: "error" }),
      );
    if (action === "cancel" || action === "trash") {
      return invoke("reschedule", { account: r.account, id: r.id, sendAt: null }).then(
        () => void view.toast("Send cancelled. The email is in Drafts."),
      );
    }
  }

  /** Saves an open draft before the app quits, putting a scheduled email being edited back on its schedule. */
  async function flush() {
    await close();
    if (state) {
      throw new Error(
        submitting.has(state)
          ? "Wait for the current send to finish."
          : "Your draft is still open. Save it before quitting.",
      );
    }
  }

  /** Asks the AI to draft a reply to the open conversation, from the user's `notes`. */
  async function aiReply(notes: string) {
    const s = state;
    if (!s?.context) throw new Error("Open a reply first");
    const o = replyOrigin.get(s) ?? { account: s.account, thread_id: s.context.thread_id };
    const messages = await mail.loadMessages(o.account, o.thread_id);
    if (s !== state) throw new Error("The reply was closed");
    const name = accountSettings(s.account).name;
    // A draft already in the conversation isn't part of it yet: only what was sent and received.
    const conversation = messages
      .filter((m) => !m.draft)
      .slice(-8)
      .map((m) => `From: ${m.sender}\nDate: ${new Date(m.date).toLocaleString()}\n\n${messageText(m).slice(0, 4000)}`)
      .join("\n\n---\n\n");
    return invoke<string>("ai_draft_reply", {
      conversation,
      notes,
      me: name ? `${name} <${s.account}>` : s.account,
      rules: settings.ai.writingRules,
    });
  }

  const aiRewrite = (text: string, instruction: string) =>
    invoke<string>("ai_rewrite", { text, instruction, rules: settings.ai.writingRules });

  /** Takes back a send still in its Undo countdown; false when there's none. */
  function undoSend() {
    const u = undoable;
    undoable = null;
    if (!u || Date.now() >= u.until) return false;
    u.cancel();
    return true;
  }

  return {
    get state() {
      return state;
    },
    undoSend,
    open,
    close,
    write,
    touch,
    save: saveCurrent,
    hasContent,
    setAccount,
    send,
    schedule,
    setSendAt,
    addFiles,
    removeFile,
    attachFrom,
    reply,
    openDraft,
    editScheduled,
    scheduledAction,
    flush,
    aiReply,
    aiRewrite,
  };
}
