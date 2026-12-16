import { afterEach, beforeEach, expect, jest, test } from "bun:test";
import type { OutFile } from "../attachments";
import { settings } from "../settings";
import { type ComposeState, type ComposeView, createComposer, messageText, sendWarning } from "./composer";
import type { Fields, MailCore, Message, Scheduled } from "./mail";
import type { Recovery, RecoveryStore } from "./recovery";

const ME = "ana@example.com";
const WORK = "ops@example.org";

const message = (over: Partial<Message> = {}): Message => ({
  id: "m1",
  sender: "Ben Ito <ben@example.net>",
  recipients: `Ana <${ME}>, Cleo <cleo@example.net>`,
  cc: `Dev <dev@example.net>, ${WORK}`,
  date: Date.UTC(2026, 10, 20),
  subject: "Lunch",
  message_id: "<m1@example.net>",
  refs: "",
  html: null,
  text: "Shall we?",
  attachments: [],
  reply_to: "",
  invite: null,
  ...over,
});

type Call = { cmd: string; args: Record<string, any> };

/** The backend's compose commands in memory: drafts, scheduled sends and attachments, with failures and slow calls. */
function fakeBackend() {
  const calls: Call[] = [];
  const failing = new Set<string>();
  const delays = new Map<string, number>();
  const drafts = new Map<string, unknown>();
  const scheduled = new Map<number, { draftId: string | null; sendAt: number | null }>();
  const threads = new Map<string, Message[]>();
  const found = new Map<string, [string, string, string]>();
  let nextDraft = 1;
  let nextScheduled = 1;
  const commands: Record<string, (a: any) => unknown> = {
    save_draft: ({ draft, draftId }) => {
      const id = draftId ?? `d${nextDraft++}`;
      drafts.set(id, draft);
      return [id, draft.thread_id ?? `thread-${id}`];
    },
    delete_draft: ({ draftId }) => void drafts.delete(draftId),
    send: () => null,
    schedule_send: ({ draftId, sendAt }) => {
      if (!draftId) throw "Save the draft first";
      const id = nextScheduled++;
      scheduled.set(id, { draftId, sendAt });
      return id;
    },
    reschedule: ({ id, sendAt }) => {
      if (sendAt === null) scheduled.delete(id);
      else scheduled.get(id)!.sendAt = sendAt;
    },
    attachment_data: ({ idx }) => `data${idx}`,
    scheduled: () => [],
    thread: ({ id }) => threads.get(id) ?? [],
    find_draft: ({ thread }) => found.get(thread) ?? null,
    ai_draft_reply: () => "A draft",
    take_scheduled: ({ id }) => {
      scheduled.delete(Number(id));
      return [];
    },
  };
  const invoke = async <T>(cmd: string, args: Record<string, unknown> = {}): Promise<T> => {
    calls.push({ cmd, args: structuredClone(args) });
    const wait = delays.get(cmd);
    if (wait) await new Promise((r) => setTimeout(r, wait));
    if (failing.has(cmd)) throw `${cmd} failed`;
    return commands[cmd](args) as T;
  };
  return {
    invoke,
    calls,
    failing,
    delays,
    drafts,
    scheduled,
    threads,
    found,
    of: (cmd: string) => calls.filter((c) => c.cmd === cmd),
  };
}

/** A composer on screen: what's typed lives here, and toasts are recorded with their actions. */
function fakeView() {
  const typed: Fields = {};
  const shown: { fields: Fields; state: ComposeState }[] = [];
  const toasts: { msg: string; expiresAt?: number; action?: { run: () => void } }[] = [];
  const errors: string[] = [];
  const kept: Fields[] = [];
  let open = false;
  const view: ComposeView = {
    show(fields, state) {
      Object.assign(typed, { to: "", cc: "", bcc: "", subject: "", body: "" }, fields);
      shown.push({ fields: { ...fields }, state });
      open = true;
    },
    hide: () => void (open = false),
    read: () => ({
      fields: { ...typed },
      text: typed.body ?? "",
      html: typed.body ?? "",
      written: (typed.body ?? "").replace(/<[^>]*>/g, "").trim().length,
    }),
    status: () => {},
    error: (text) => void (text && errors.push(text)),
    files: () => {},
    kept: (f) => void kept.push(f),
    quote: (m, header) => `${header}<div data-quote="${m.id}"></div>`,
    toast(msg, opts) {
      toasts.push({ msg, expiresAt: opts?.expiresAt, action: opts?.action });
      return { setMessage: () => {}, close: () => {}, open: true };
    },
    where: () => "in Gmail",
    sendAt: () => {},
  };
  return {
    view,
    shown,
    toasts,
    errors,
    kept,
    isOpen: () => open,
    type(f: Fields) {
      Object.assign(typed, f);
    },
  };
}

const rowKey = (id: string, account = ME) => JSON.stringify([account, id]);

function fakeMail(over: Partial<MailCore> = {}) {
  return {
    accounts: [ME, WORK],
    threads: [],
    selected: null,
    messages: [],
    mailbox: "INBOX",
    rowKey: (t: { account: string; id: string }) => JSON.stringify([t.account, t.id]),
    byKey(this: MailCore, key: string | null) {
      return this.threads.find((t) => this.rowKey(t) === key);
    },
    scheduledRows: new Map<string, Scheduled>(),
    onAccountRemoved: () => {},
    defaultAccount: () => ME,
    loadMessages: async () => over.messages ?? [],
    refresh: () => {},
    ...over,
  } as unknown as MailCore;
}

function setup(mail = fakeMail()) {
  const backend = fakeBackend();
  const ui = fakeView();
  const compose = createComposer(mail, ui.view, backend.invoke);
  return { backend, ui, compose, mail };
}

const flush = async () => {
  for (let i = 0; i < 20; i++) await Promise.resolve();
};

const undoSeconds = settings.composer.undoSendSeconds;
beforeEach(() => {
  settings.composer.undoSendSeconds = 0;
  settings.composer.quoteOriginal = true;
});
afterEach(() => {
  settings.composer.undoSendSeconds = undoSeconds;
  jest.useRealTimers();
});

test("a draft saves a moment after typing stops, and later edits update the same draft", async () => {
  jest.useFakeTimers();
  const { backend, ui, compose } = setup();
  await compose.write();
  ui.type({ to: "ben@example.net", body: "Hello" });
  compose.touch();
  jest.advanceTimersByTime(1000);
  expect(backend.of("save_draft")).toHaveLength(0);
  jest.advanceTimersByTime(600);
  await flush();
  expect(backend.of("save_draft")).toHaveLength(1);
  ui.type({ body: "Hello again" });
  compose.touch();
  jest.advanceTimersByTime(1600);
  await flush();
  const saves = backend.of("save_draft");
  expect(saves).toHaveLength(2);
  expect(saves[1].args.draftId).toBe("d1");
  expect(backend.drafts.size).toBe(1);
});

test("an edit saved behind a slow save waits for it and updates that draft instead of making another", async () => {
  const { backend, ui, compose } = setup();
  await compose.write();
  backend.delays.set("save_draft", 30);
  ui.type({ to: "ben@example.net", body: "One" });
  compose.touch();
  const first = compose.save();
  ui.type({ body: "Two" });
  compose.touch();
  const second = compose.save();
  expect(await first).toBe(true);
  expect(await second).toBe(true);
  const saves = backend.of("save_draft");
  expect(saves.map((c) => [c.args.draft.body, c.args.draftId])).toEqual([
    ["One", null],
    ["Two", "d1"],
  ]);
  expect(backend.drafts.size).toBe(1);
});

test("files over 1 MB save less often", async () => {
  jest.useFakeTimers();
  const { backend, compose } = setup();
  const big: OutFile = { name: "plan.pdf", mime: "application/pdf", data: "", size: 2_000_000 };
  await compose.open({ to: "ben@example.net" }, { attachments: [big] });
  compose.touch();
  jest.advanceTimersByTime(5000);
  await flush();
  expect(backend.of("save_draft")).toHaveLength(0);
  jest.advanceTimersByTime(10_500);
  await flush();
  expect(backend.of("save_draft")).toHaveLength(1);
});

test("sending a saved draft sends that draft; a new email sends without one", async () => {
  const { backend, ui, compose } = setup();
  await compose.write();
  ui.type({ to: "ben@example.net", body: "Saved first" });
  compose.touch();
  await compose.save();
  await compose.send();
  expect(backend.of("send")[0].args.draftId).toBe("d1");
  expect(ui.isOpen()).toBe(false);

  await compose.write();
  ui.type({ to: "ben@example.net", body: "Straight out" });
  await compose.send();
  expect(backend.of("send")[1].args.draftId).toBeNull();
  expect(ui.toasts.at(-1)?.msg).toBe("Message sent");
});

test("send refuses without a valid recipient and stays open", async () => {
  const { backend, ui, compose } = setup();
  await compose.write();
  ui.type({ body: "Hi" });
  await compose.send();
  ui.type({ to: "not an address" });
  await compose.send();
  expect(backend.of("send")).toHaveLength(0);
  expect(ui.errors).toEqual(["Add at least one recipient", "Check this address: not an address"]);
  expect(ui.isOpen()).toBe(true);
});

test("Undo send cancels the scheduled send and reopens the email", async () => {
  settings.composer.undoSendSeconds = 5;
  const { backend, ui, compose } = setup();
  await compose.write();
  ui.type({ to: "ben@example.net", subject: "Oops", body: "Wrong person" });
  await compose.send();
  expect(backend.of("send")).toHaveLength(0);
  const [{ args }] = backend.of("schedule_send");
  expect(args.draftId).toBe("d1");
  expect(ui.toasts.at(-1)?.expiresAt).toBe(args.sendAt);
  expect(args.sendAt).toBeGreaterThan(Date.now() + 4000);
  expect(backend.scheduled.size).toBe(1);
  expect(ui.isOpen()).toBe(false);

  ui.toasts.find((t) => t.msg === "Sending in 5s…")!.action!.run();
  await flush();
  expect(backend.scheduled.size).toBe(0);
  expect(ui.isOpen()).toBe(true);
  expect(ui.shown.at(-1)?.fields.subject).toBe("Oops");
  expect(compose.state?.draftId).toBe("d1");
});

test("a send with Undo isn't scheduled when its draft can't be saved", async () => {
  settings.composer.undoSendSeconds = 5;
  const { backend, ui, compose } = setup();
  await compose.write();
  backend.failing.add("save_draft");
  ui.type({ to: "ben@example.net", body: "Offline" });
  await compose.send();
  expect(backend.of("schedule_send")).toHaveLength(0);
  expect(ui.isOpen()).toBe(true);
  expect(ui.errors.at(-1)).toMatch(/wasn't sent/);
});

test("Send later keeps the composer open if the latest edit to a saved draft cannot be saved", async () => {
  const at = new Date(Date.now() + 3_600_000);
  const { backend, ui, compose } = setup();
  await compose.write();
  ui.type({ to: "ben@example.net", body: "Before editing" });
  await compose.save();
  backend.failing.add("save_draft");
  ui.type({ body: "Later" });
  expect(await compose.schedule(at)).toBe(false);
  expect(backend.of("schedule_send")).toHaveLength(0);
  expect(backend.scheduled.size).toBe(0);
  expect(ui.isOpen()).toBe(true);

  backend.failing.delete("save_draft");
  expect(await compose.schedule(at)).toBe(true);
  expect(backend.scheduled.get(1)).toEqual({ draftId: "d1", sendAt: at.getTime() });
  expect(ui.toasts.at(-1)?.msg).toMatch(/^Scheduled for/);
});

test("Send later refuses a time in the past", async () => {
  const { backend, ui, compose } = setup();
  await compose.write();
  ui.type({ to: "ben@example.net" });
  expect(await compose.schedule(new Date(NaN))).toBe(false);
  expect(await compose.schedule(new Date(Date.now() - 1000))).toBe(false);
  expect(ui.errors).toEqual(["Pick a time in the future", "Pick a time in the future"]);
  expect(backend.of("save_draft")).toHaveLength(0);
});

test("reply all answers the sender, keeps Cc and leaves out your own addresses", async () => {
  const last = message();
  const { ui, compose } = setup(fakeMail({ selected: rowKey("t1"), messages: [last] }));
  await compose.reply("all");
  const { fields, state } = ui.shown[0];
  expect(fields.to).toBe("Ben Ito <ben@example.net>");
  expect(fields.cc).toBe("Cleo <cleo@example.net>, Dev <dev@example.net>");
  expect(fields.subject).toBe("Re: Lunch");
  expect(fields.body).toContain('data-quote="m1"');
  expect(state.context).toEqual({ thread_id: "t1", in_reply_to: "<m1@example.net>", references: "" });

  await compose.reply("reply", message({ reply_to: "List <list@example.net>" }));
  expect(ui.shown[1].fields.to).toBe("List <list@example.net>");
  expect(ui.shown[1].fields.cc).toBe("");
});

test("a reply to your own email goes to its recipients again", async () => {
  const mine = message({ sender: `Ana <${ME}>`, recipients: "Ben Ito <ben@example.net>", cc: "" });
  const { ui, compose } = setup(fakeMail({ selected: rowKey("t1"), messages: [mine] }));
  await compose.reply("reply");
  expect(ui.shown[0].fields.to).toBe("Ben Ito <ben@example.net>");
});

test("a reply goes from the conversation's account", async () => {
  const thread = { id: "t1", account: WORK } as never;
  const { ui, compose } = setup(fakeMail({ selected: rowKey("t1", WORK), messages: [message()], threads: [thread] }));
  await compose.reply("reply");
  expect(ui.shown[0].state.account).toBe(WORK);
});

test("a reply sent from another account keeps its In-Reply-To but not the other mailbox's thread id", async () => {
  const { backend, ui, compose } = setup(fakeMail({ selected: rowKey("t1"), messages: [message()] }));
  await compose.reply("reply");
  ui.type({ body: "From work" });
  compose.touch();
  compose.setAccount(WORK);
  await compose.save();
  expect(backend.of("save_draft")[0].args).toMatchObject({
    account: WORK,
    draft: { thread_id: null, in_reply_to: "<m1@example.net>" },
  });
  compose.setAccount(ME);
  await compose.save();
  expect(backend.of("save_draft")[1].args).toMatchObject({ account: ME, draft: { thread_id: "t1" } });
});

test("a forward carries the original's attachments, and Send waits for them", async () => {
  const last = message({
    attachments: [
      { idx: 0, filename: "menu.pdf", mime: "application/pdf", size: 1000, content_id: null },
      { idx: 1, filename: "map.png", mime: "image/png", size: 2000, content_id: null },
    ],
  });
  const { backend, ui, compose } = setup(fakeMail({ selected: rowKey("t1"), messages: [last] }));
  backend.delays.set("attachment_data", 10);
  const forwarding = compose.reply("forward");
  await flush();
  expect(ui.shown[0].fields.subject).toBe("Fwd: Lunch");
  expect(ui.shown[0].fields.to).toBeUndefined();
  ui.type({ to: "cleo@example.net" });
  await compose.send();
  await forwarding;
  const sent = backend.of("send")[0].args.draft;
  expect(sent.attachments.map((f: OutFile) => [f.name, f.data])).toEqual([
    ["menu.pdf", "data0"],
    ["map.png", "data1"],
  ]);
});

test("Discard while a closing forward still waits on its files discards it", async () => {
  const last = message({
    attachments: [{ idx: 0, filename: "menu.pdf", mime: "application/pdf", size: 1000, content_id: null }],
  });
  const { backend, ui, compose } = setup(fakeMail({ selected: rowKey("t1"), messages: [last] }));
  backend.delays.set("attachment_data", 20);
  const forwarding = compose.reply("forward");
  await flush();
  ui.type({ to: "cleo@example.net", body: "See attached" });
  compose.touch();
  const keeping = compose.close();
  const discarding = compose.close(true);
  await Promise.all([keeping, discarding, forwarding]);
  expect(backend.of("save_draft")).toHaveLength(0);
  expect(compose.state).toBeNull();
});

test("attachments stop at Gmail's 25 MB", async () => {
  const { ui, compose } = setup();
  await compose.write();
  const file = (name: string, size: number) => ({ name, size }) as File;
  const read = async (f: File): Promise<OutFile> => ({ name: f.name, mime: "image/jpeg", data: "", size: f.size });
  await compose.addFiles([file("a.jpg", 20_000_000), file("b.jpg", 7_000_000), file("c.jpg", 1000)], read);
  expect(compose.state!.attachments.map((f) => f.name)).toEqual(["a.jpg"]);
  expect(ui.errors.at(-1)).toMatch(/25\.0 MB/);

  const big = message({
    attachments: [{ idx: 0, filename: "video.mov", mime: "video/quicktime", size: 10_000_000, content_id: null }],
  });
  await compose.attachFrom(big, ME);
  expect(compose.state!.attachments).toHaveLength(1);
  expect(ui.errors.at(-1)).toMatch(/^video\.mov wasn't attached/);
});

test("closing a draft that can't be saved reopens it instead of dropping it", async () => {
  const { backend, ui, compose } = setup();
  await compose.write();
  backend.failing.add("save_draft");
  ui.type({ to: "ben@example.net", subject: "Important", body: "Don't lose me" });
  compose.touch();
  await compose.close();
  expect(ui.isOpen()).toBe(true);
  expect(ui.shown.at(-1)?.fields.subject).toBe("Important");
  expect(ui.errors.at(-1)).toMatch(/still open/);
  expect(ui.kept).toHaveLength(0);

  backend.failing.delete("save_draft");
  await compose.close();
  expect(ui.isOpen()).toBe(false);
  expect(ui.kept.map((f) => f.subject)).toEqual(["Important"]);
});

test("opening another email while a draft can't be saved keeps the first one open", async () => {
  const { backend, ui, compose } = setup();
  await compose.write();
  backend.failing.add("save_draft");
  ui.type({ to: "ben@example.net", body: "First" });
  compose.touch();
  await compose.open({ subject: "Second" });
  expect(ui.shown.at(-1)?.fields.body).toBe("First");
});

test("an untouched or empty composer closes without saving", async () => {
  const { backend, compose } = setup();
  await compose.write();
  await compose.close();
  expect(backend.of("save_draft")).toHaveLength(0);
});

test("a new email becomes a draft only once enough is written", async () => {
  jest.useFakeTimers();
  const { backend, ui, compose } = setup();
  await compose.write();
  ui.type({ body: "Hi" });
  compose.touch();
  jest.advanceTimersByTime(2000);
  expect(backend.of("save_draft")).toHaveLength(0);
  ui.type({ body: "Hi Ben, quick one" });
  compose.touch();
  jest.advanceTimersByTime(2000);
  await flush();
  expect(backend.of("save_draft")).toHaveLength(1);
});

test("a short new email closes without a draft, unless it has recipients", async () => {
  const { backend, ui, compose } = setup();
  await compose.write();
  ui.type({ subject: "Hey", body: "ok" });
  compose.touch();
  await compose.close();
  expect(backend.of("save_draft")).toHaveLength(0);
  await compose.write();
  ui.type({ to: "ben@example.net" });
  compose.touch();
  await compose.close();
  expect(backend.of("save_draft")).toHaveLength(1);
});

test("a reply's own recipients and subject don't make it a draft; what's written does", async () => {
  const { backend, ui, compose } = setup(fakeMail({ selected: rowKey("t1"), messages: [message()] }));
  await compose.reply("reply");
  expect(ui.shown[0].fields.to).toBeTruthy();
  ui.type({ body: "ok" });
  compose.touch();
  await compose.close();
  expect(backend.of("save_draft")).toHaveLength(0);
  await compose.reply("reply");
  ui.type({ body: "Sounds good, see you then" });
  compose.touch();
  await compose.close();
  expect(backend.of("save_draft")).toHaveLength(1);
});

test("an existing draft saves even a short edit", async () => {
  const { backend, ui, compose } = setup();
  await compose.open({ body: "Hello there" }, { draftId: "d7" });
  ui.type({ body: "Hi" });
  compose.touch();
  await compose.close();
  expect(backend.of("save_draft")[0].args.draftId).toBe("d7");
});

test("discarding deletes the saved draft after any save under way", async () => {
  const { backend, ui, compose } = setup();
  await compose.write();
  backend.delays.set("save_draft", 20);
  ui.type({ to: "ben@example.net", body: "Never mind" });
  compose.touch();
  void compose.save();
  await compose.close(true);
  await flush();
  expect(backend.of("delete_draft")[0].args).toEqual({ account: ME, draftId: "d1" });
  expect(backend.drafts.size).toBe(0);
});

test("a reopened draft waits for its Gmail draft id before saving, and picks up its Bcc", async () => {
  const { backend, ui, compose } = setup(fakeMail({ threads: [{ id: "t9", account: ME } as never] }));
  backend.threads.set("t9", [
    message({ id: "m9", draft: true, sender: ME, recipients: "ben@example.net", cc: "", subject: "Plan" }),
    message({ id: "newer", subject: "Received later" }),
  ]);
  backend.found.set("t9", ["r-42", "m9", "boss@example.net"]);
  backend.delays.set("find_draft", 30);
  let bcc = "";
  expect(
    await compose.openDraft(rowKey("t9"), (b) => {
      bcc = b;
      ui.type({ bcc: b });
    }),
  ).toBe(true);
  expect(ui.shown[0].fields.subject).toBe("Plan");
  ui.type({ body: "Edited right away" });
  compose.touch();
  await compose.save();
  expect(backend.of("save_draft")[0].args.draftId).toBe("r-42");
  expect(backend.of("save_draft")[0].args.draft.bcc).toBe("boss@example.net");
  expect(bcc).toBe("boss@example.net");
});

test("a thread's only draft keeps its Gmail draft id after the message id changes", async () => {
  const { backend, ui, compose } = setup(fakeMail({ threads: [{ id: "t9", account: ME } as never] }));
  backend.threads.set("t9", [message({ id: "stale", draft: true, sender: ME, recipients: "ben@example.net" })]);
  backend.found.set("t9", ["r-42", "fresh", ""]);
  await compose.openDraft(rowKey("t9"), () => {});
  ui.type({ body: "Edited" });
  compose.touch();
  await compose.save();
  expect(backend.of("save_draft")[0].args.draftId).toBe("r-42");
});

test("changing the From account moves the draft to that account", async () => {
  const { backend, ui, compose } = setup();
  await compose.write();
  ui.type({ to: "ben@example.net", body: "Hi" });
  compose.touch();
  await compose.save();
  compose.setAccount(WORK);
  await compose.save();
  expect(backend.of("delete_draft")[0].args).toEqual({ account: ME, draftId: "d1" });
  expect(backend.of("save_draft")[1].args).toMatchObject({ account: WORK, draftId: null });
});

test("editing a scheduled email puts it back on its schedule when closed", async () => {
  const sendAt = Date.now() + 86_400_000;
  const row: Scheduled = {
    id: 7,
    account: ME,
    draft_id: "d7",
    send_at: sendAt,
    sending: false,
    error: null,
    draft: { to: "ben@example.net" },
    ui: { fields: { to: "ben@example.net", subject: "Later", body: "Hi" }, opts: { title: "New Email" } },
  };
  const { backend, ui, compose } = setup(fakeMail({ scheduledRows: new Map([["s7", row]]) }));
  await compose.editScheduled("s7");
  expect(backend.of("take_scheduled")).toHaveLength(1);
  ui.type({ body: "Hi, edited" });
  await compose.close();
  const resumed = backend.of("schedule_send")[0].args;
  expect(resumed).toMatchObject({ draftId: "d7", sendAt });
  expect(resumed.draft.body).toBe("Hi, edited");
  expect(ui.toasts.at(-1)?.msg).toMatch(/^Scheduled for/);
});

test("a picked send time stays on the open email and is scheduled when it closes", async () => {
  const at = new Date(Date.now() + 3_600_000);
  const { backend, ui, compose } = setup();
  await compose.write();
  ui.type({ to: "ben@example.net", subject: "Later", body: "See you then" });
  expect(await compose.setSendAt(at)).toBe(true);
  expect(ui.isOpen()).toBe(true);
  expect(backend.of("schedule_send")).toHaveLength(0);

  ui.type({ body: "See you then, edited" });
  await compose.close();
  const [{ args }] = backend.of("schedule_send");
  expect(args).toMatchObject({ sendAt: at.getTime() });
  expect(args.draft.body).toBe("See you then, edited");
  expect(ui.isOpen()).toBe(false);
  expect(ui.toasts.at(-1)?.msg).toMatch(/^Scheduled for/);
});

test("Send with a send time set schedules it instead of sending now", async () => {
  const { backend, ui, compose } = setup();
  await compose.write();
  ui.type({ to: "ben@example.net", subject: "Later", body: "Hi" });
  await compose.setSendAt(new Date(Date.now() + 3_600_000));
  await compose.send();
  expect(backend.of("send")).toHaveLength(0);
  expect(backend.of("schedule_send")).toHaveLength(1);
});

test("Send with a send time that has passed keeps the email open to pick another", async () => {
  jest.useFakeTimers();
  const { backend, ui, compose } = setup();
  await compose.write();
  ui.type({ to: "ben@example.net", subject: "Later", body: "Hi" });
  await compose.setSendAt(new Date(Date.now() + 60_000));
  jest.advanceTimersByTime(120_000);
  await compose.send();
  expect(ui.isOpen()).toBe(true);
  expect(ui.errors.at(-1)).toMatch(/^That send time has passed/);
  expect(backend.of("schedule_send")).toHaveLength(0);
});

test("clearing the send time closes the email as a draft, and a bad address keeps a timed one open", async () => {
  const { backend, ui, compose } = setup();
  await compose.write();
  ui.type({ to: "ben@example.net", subject: "Later", body: "Hi there, a draft" });
  compose.touch();
  await compose.setSendAt(new Date(Date.now() + 3_600_000));
  ui.type({ to: "not an address" });
  await compose.close();
  expect(ui.isOpen()).toBe(true);
  expect(ui.errors.at(-1)).toMatch(/^Check this address/);

  await compose.setSendAt(null);
  await compose.close();
  expect(backend.of("schedule_send")).toHaveLength(0);
  expect(ui.kept).toHaveLength(1);
});

test("an AI reply gets each email's own words, not the quoted history under it", async () => {
  const quote = `On Mon, 23 Nov 2026 at 09:00, Ana <${ME}> wrote:\n> ${"Earlier text. ".repeat(400)}`;
  const latest = message({ id: "m2", text: `Here is our feedback on the wireframes.\n\n${quote}` });
  const { backend, compose, mail } = setup(fakeMail({ selected: rowKey("t1"), messages: [message(), latest] }));
  await compose.reply("reply", latest);
  mail.selected = rowKey("other");
  mail.messages = [message({ text: "Another account's conversation" })];
  await compose.aiReply("");
  const { conversation } = backend.of("ai_draft_reply")[0].args;
  expect(conversation).toContain("Here is our feedback on the wireframes.");
  expect(conversation).not.toContain("Earlier text.");
  expect(conversation).not.toContain("Another account");
});

test("an email's own text stops where its quoted history starts, and one that's all quote keeps it", () => {
  expect(
    messageText({ text: "Sounds good.\n\nOn Tue, 24 Nov 2026, Ben <b@x.net>\nwrote:\n> Lunch?", html: null }),
  ).toBe("Sounds good.");
  expect(messageText({ text: "Done.\n\n-----Original Message-----\nFrom: Ben", html: null })).toBe("Done.");
  expect(messageText({ text: "Thanks!\n\nFrom: Ben Ito\nSent: Monday\nHi", html: null })).toBe("Thanks!");
  expect(messageText({ text: "> only a quote", html: null })).toBe("> only a quote");
});

test("sending immediately after picking a file waits for its contents", async () => {
  const { compose, backend, ui } = setup();
  await compose.write();
  ui.type({ to: "ben@example.net" });
  let release!: () => void;
  const waiting = new Promise<void>((r) => (release = r));
  const picking = compose.addFiles([{ name: "map.pdf", size: 1 } as File], async (f) => {
    await waiting;
    return { name: f.name, size: 1, mime: "application/pdf", data: "YQ==" };
  });
  const sending = compose.send();
  await flush();
  expect(backend.of("send")).toHaveLength(0);
  release();
  await Promise.all([picking, sending]);
  expect(backend.of("send")[0].args.draft.attachments[0].name).toBe("map.pdf");
});

test("opening another composer waits for a close that is saving in the background", async () => {
  const { backend, ui, compose } = setup();
  await compose.write();
  backend.failing.add("save_draft");
  backend.delays.set("save_draft", 10);
  ui.type({ to: "ben@example.net", body: "Keep this draft" });
  compose.touch();
  await Promise.all([compose.close(), compose.open({ subject: "Second" })]);
  expect(ui.shown.at(-1)?.fields.body).toBe("Keep this draft");
  expect(backend.of("save_draft")).toHaveLength(1);
});

test("quit and update restart wait for the draft to reach storage", async () => {
  const { backend, ui, compose } = setup();
  await compose.write();
  ui.type({ to: "ben@example.net", body: "A pending draft" });
  compose.touch();
  backend.failing.add("save_draft");
  await expect(compose.flush()).rejects.toThrow(/draft is still open/);
  expect(ui.isOpen()).toBe(true);
  backend.failing.clear();
  await compose.flush();
  expect(backend.drafts.size).toBe(1);
  expect(ui.isOpen()).toBe(false);
});

test("sendWarning: a mentioned file that isn't attached, then a missing subject", () => {
  expect(sendWarning("Report", "Please see the attached report", 0)?.title).toBe("Send without an attachment?");
  expect(sendWarning("Informe", "Te envío el informe adjunto", 0)?.title).toBe("Send without an attachment?");
  expect(sendWarning("Report", "Please see the attached report", 1)).toBeNull();
  expect(sendWarning("  ", "Hi", 0)?.title).toBe("Send without a subject?");
  expect(sendWarning("Lunch", "Detached house for sale? Shall we meet?", 0)).toBeNull();
});

test("Check before sending asks first, and going back keeps the email open", async () => {
  const { backend, ui, compose } = setup();
  const asked: string[] = [];
  let answer = false;
  ui.view.confirm = async (title) => (asked.push(title), answer);
  ui.view.read = () => ({
    fields: { to: "ben@example.net", subject: "" },
    text: "Hi",
    html: "Hi",
    written: 2,
    own: "Hi",
  });
  await compose.write();
  await compose.send();
  expect(asked).toEqual(["Send without a subject?"]);
  expect(backend.of("send")).toHaveLength(0);
  expect(ui.isOpen()).toBe(true);

  answer = true;
  await compose.send();
  expect(backend.of("send")).toHaveLength(1);

  settings.composer.checkBeforeSend = false;
  await compose.write();
  await compose.send();
  settings.composer.checkBeforeSend = true;
  expect(asked).toHaveLength(2);
  expect(backend.of("send")).toHaveLength(2);
});

test("a reopened draft is the message flagged as a draft, even when a reply came in after it", async () => {
  const { backend, ui, compose } = setup(fakeMail({ threads: [{ id: "t9", account: ME } as never] }));
  backend.threads.set("t9", [
    message({ id: "m1", message_id: "<m1@example.net>" }),
    message({
      id: "d",
      sender: ME,
      recipients: "ben@example.net",
      subject: "Re: Lunch",
      text: "My reply",
      draft: true,
    }),
    message({ id: "m2", message_id: "<m2@example.net>", text: "Also, Thursday?" }),
  ]);
  await compose.openDraft(rowKey("t9"), () => {});
  expect(ui.shown[0].fields.body).toContain("My reply");
  expect(compose.state?.context?.in_reply_to).toBe("<m1@example.net>");
});

test("Reply answers the newest sent or received email, not the user's own draft", async () => {
  const mail = fakeMail({
    selected: rowKey("t1"),
    threads: [{ id: "t1", account: ME } as never],
    messages: [message(), message({ id: "d", sender: ME, recipients: "zed@example.net", draft: true })],
  });
  const { ui, compose } = setup(mail);
  await compose.reply("reply");
  expect(ui.shown[0].fields.to).toBe("Ben Ito <ben@example.net>");
});

test("editing a scheduled email leaves it scheduled when the open draft can't be closed", async () => {
  const row = {
    id: 7,
    account: ME,
    draft_id: "d7",
    send_at: Date.now() + 86_400_000,
    sending: false,
    error: null,
    draft: {},
    ui: { fields: {}, opts: {} },
  };
  const { backend, ui, compose } = setup(fakeMail({ scheduledRows: new Map([["s7", row as unknown as Scheduled]]) }));
  await compose.write();
  backend.failing.add("save_draft");
  ui.type({ to: "ben@example.net", body: "Unsaved" });
  compose.touch();
  await compose.editScheduled("s7");
  expect(backend.of("take_scheduled")).toHaveLength(0);
  expect(ui.shown.at(-1)?.fields.body).toBe("Unsaved");
});

test("⌘Z takes back a send in its Undo countdown, until it's due", async () => {
  settings.composer.undoSendSeconds = 5;
  const { backend, ui, compose } = setup();
  await compose.write();
  ui.type({ to: "ben@example.net", subject: "Oops", body: "Wrong person" });
  await compose.send();
  expect(compose.undoSend()).toBe(true);
  await flush();
  expect(backend.scheduled.size).toBe(0);
  expect(ui.isOpen()).toBe(true);
  expect(compose.undoSend()).toBe(false);
});

test("closing the composer mid-send doesn't save a second copy of the draft", async () => {
  const { backend, ui, compose } = setup();
  await compose.write();
  ui.type({ to: "ben@example.net", subject: "Hi", body: "Sending now" });
  compose.touch();
  backend.delays.set("send", 20);
  const sending = compose.send();
  await flush();
  await compose.close();
  await sending;
  expect(backend.of("save_draft")).toHaveLength(0);
  expect(backend.of("send")).toHaveLength(1);
  expect(ui.isOpen()).toBe(false);
});

function fakeStore() {
  const records = new Map<string, Recovery>();
  const store: RecoveryStore = {
    all: async () => [...records.values()].map((r) => structuredClone(r)),
    put: async (r) => void records.set(r.recovery, structuredClone(r)),
    delete: async (id) => void records.delete(id),
  };
  return { records, store };
}

const stored = (mail = fakeMail(), saved = fakeStore(), backend = fakeBackend()) => {
  const ui = fakeView();
  return { ...saved, backend, ui, compose: createComposer(mail, ui.view, backend.invoke, saved.store) };
};

const tick = () => new Promise((r) => setTimeout(r, 0));
const file: OutFile = { name: "plan.pdf", mime: "application/pdf", data: "abc", size: 3 };

test("an unsaved email comes back after a restart with its files and account, until it's saved", async () => {
  const first = stored();
  first.backend.failing.add("save_draft");
  await first.compose.open({}, { account: WORK });
  first.ui.type({ to: "ben@example.net", body: "Not on the server yet" });
  await first.compose.addFiles([{ name: file.name } as File], async () => file);
  first.compose.touch();
  await first.compose.save();
  await tick();

  const next = stored(fakeMail(), first);
  await next.compose.recover();
  expect(next.ui.shown[0].fields.body).toBe("Not on the server yet");
  expect(next.compose.state).toMatchObject({ account: WORK, attachments: [file] });
  await next.compose.save();
  await tick();
  expect(next.records.size).toBe(0);
});

test("a From change keeps the old draft until the new account has a copy, even across a restart", async () => {
  const first = stored();
  await first.compose.write();
  first.ui.type({ to: "ben@example.net", body: "Moving accounts" });
  first.compose.touch();
  await first.compose.save();
  first.backend.failing.add("save_draft");
  first.compose.setAccount(WORK);
  expect(await first.compose.save()).toBe(false);
  await tick();
  expect(first.backend.of("delete_draft")).toEqual([]);

  const next = stored(fakeMail(), first);
  await next.compose.recover();
  await next.compose.save();
  await tick();
  expect(next.backend.of("save_draft")[0].args).toMatchObject({ account: WORK, draftId: null });
  expect(next.backend.of("delete_draft")[0].args).toEqual({ account: ME, draftId: "d1" });
});

test("a failed save retries on its own", async () => {
  jest.useFakeTimers();
  const { backend, ui, compose } = setup();
  await compose.write();
  ui.type({ to: "ben@example.net", body: "Offline" });
  backend.failing.add("save_draft");
  compose.touch();
  jest.advanceTimersByTime(1600);
  await flush();
  backend.failing.clear();
  jest.advanceTimersByTime(5000);
  await flush();
  expect(backend.drafts.size).toBe(1);
});

test("signing out drops that account's recovery copies and open email; the demo keeps none", async () => {
  const signed = stored();
  await signed.compose.open({}, { account: WORK });
  signed.compose.touch();
  await signed.compose.forgetAccount(WORK);
  expect(signed.records.size).toBe(0);
  expect(signed.compose.state).toBeNull();

  const demo = stored(fakeMail({ demo: true }));
  await demo.compose.open({}, { account: ME });
  demo.compose.touch();
  await tick();
  expect(demo.records.size).toBe(0);
  demo.records.set("real", { recovery: "real", account: ME, fields: {}, options: {} });
  await demo.compose.forgetAccount(ME);
  expect(demo.records.has("real")).toBe(true);
});

async function leftOver(options: Partial<Recovery["options"]>) {
  const saved = fakeStore();
  saved.records.set("r1", { recovery: "r1", account: ME, fields: { to: "ben@example.net" }, options });
  return saved;
}

test("a leftover copy of a scheduled email is dropped without pausing the send", async () => {
  const saved = await leftOver({ draftId: "d1", resumeAt: null });
  const backend = fakeBackend();
  const invoke = (async (cmd: string, args?: Record<string, unknown>) =>
    cmd === "scheduled"
      ? [{ id: 1, account: ME, draft_id: "d1" }]
      : backend.invoke(cmd, args)) as typeof backend.invoke;
  const ui = fakeView();
  await createComposer(fakeMail(), ui.view, invoke, saved.store).recover();
  await tick();
  expect(backend.of("take_scheduled")).toEqual([]);
  expect(ui.isOpen()).toBe(false);
  expect(saved.records.size).toBe(0);
});

test("a crash during delivery requires review before a copy can reopen", async () => {
  const saved = fakeStore();
  const first = fakeView();
  const invoke = async (cmd: string) => {
    expect(cmd).toBe("send");
    expect([...saved.records.values()][0]?.sending).toBe(true);
    first.type({ body: "Last edit" });
    compose.touch();
    await tick();
    expect([...saved.records.values()][0]?.sending).toBe(true);
    throw new Error("Lost connection");
  };
  const compose = createComposer(fakeMail(), first.view, invoke, saved.store);
  await compose.write({ to: "ben@example.net", subject: "Status" });
  await compose.send();
  expect(first.errors).toContain("Error: Lost connection");
  const next = stored(fakeMail(), saved);
  next.ui.view.confirm = async () => false;
  await next.compose.recover();
  expect(next.ui.isOpen()).toBe(false);
  expect(next.records.size).toBe(1);
  next.ui.view.confirm = async () => true;
  await next.compose.recover();
  expect(next.ui.shown[0].fields.subject).toBe("Status");
  expect(next.ui.shown[0].fields.body).toBe("Last edit");
  expect(next.backend.of("send")).toHaveLength(0);
  await next.compose.close(true);
});

test("a failed schedule restore blocks quit and keeps its send time for retry", async () => {
  const { compose, backend, records } = stored();
  const resumeAt = Date.now() + 3_600_000;
  await compose.open({ to: "ben@example.net", subject: "Later" }, { resumeAt });
  backend.failing.add("schedule_send");
  await expect(compose.flush()).rejects.toThrow("still open");
  await tick();
  expect(compose.state?.resumeAt).toBe(resumeAt);
  expect([...records.values()][0].options.resumeAt).toBe(resumeAt);
  backend.failing.clear();
  await compose.flush();
  await tick();
  expect(backend.scheduled.size).toBe(1);
  expect(records.size).toBe(0);
});

test("a failed close cannot reopen an email after its account was removed", async () => {
  const mail = fakeMail();
  const { compose, backend, ui } = stored(mail);
  await compose.write();
  ui.type({ body: "Unsaved" });
  compose.touch();
  backend.failing.add("save_draft");
  const closing = compose.close();
  mail.accounts = [WORK];
  await compose.forgetAccount(ME);
  await closing;
  expect(compose.state).toBeNull();
  expect(ui.isOpen()).toBe(false);
});

test("a Drafts row cut off before its id loaded is recovered only once the id and Bcc are known", async () => {
  const saved = await leftOver({ thread: "t1", draftId: null });
  const next = stored(fakeMail(), saved);
  next.backend.failing.add("find_draft");
  await next.compose.recover();
  expect(next.ui.isOpen()).toBe(false);
  expect(saved.records.size).toBe(1);

  next.backend.failing.clear();
  next.backend.found.set("t1", ["d9", "m1", "cleo@example.net"]);
  await next.compose.recover();
  expect(next.compose.state?.draftId).toBe("d9");
  expect(next.ui.shown[0].fields.bcc).toBe("cleo@example.net");
});

test("removing an account stops its Undo send countdown", async () => {
  settings.composer.undoSendSeconds = 5;
  const { ui, compose } = setup();
  await compose.write();
  ui.type({ to: "ben@example.net", subject: "Hi", body: "Bye" });
  await compose.send();
  await compose.forgetAccount(ME);
  expect(compose.undoSend()).toBe(false);
});

test("a failed attachment blocks every write until it's retried or removed", async () => {
  const { backend, ui, compose } = setup();
  await compose.open({ to: "ben@example.net", subject: "Files" }, { draftId: null });
  backend.failing.add("attachment_data");
  await compose.attachFrom(
    message({ attachments: [{ idx: 1, filename: "a.pdf", mime: "application/pdf", size: 3, content_id: null }] }),
    ME,
  );
  compose.touch();
  expect(await compose.save()).toBe(false);
  await compose.send();
  await compose.close();
  expect(backend.of("save_draft")).toEqual([]);
  expect(backend.of("send")).toEqual([]);
  expect(ui.isOpen()).toBe(true);
  backend.failing.clear();
  await compose.retryFile(0);
  expect(await compose.save()).toBe(true);
});

test("opening a scheduled email from Drafts takes it off the schedule first", async () => {
  const row = {
    id: 7,
    account: ME,
    draft_id: "r-7",
    send_at: Date.now() + 3_600_000,
    ui: { fields: { to: "ben@example.net" }, opts: {} },
  };
  const { backend, compose } = setup();
  const invoke = (async (cmd: string, args?: Record<string, unknown>) =>
    cmd === "scheduled" ? [row] : backend.invoke(cmd, args)) as typeof backend.invoke;
  const ui = fakeView();
  const composer = createComposer(fakeMail(), ui.view, invoke);
  backend.delays.set("take_scheduled", 10);
  const opening = composer.open({}, { draftId: "r-7" });
  await flush();
  expect(await composer.write()).toBeUndefined();
  await opening;
  expect(backend.of("take_scheduled")).toHaveLength(1);
  expect(composer.state?.resumeAt).toBe(row.send_at);
  expect(compose.state).toBeNull();
});

test("offline, a draft opens unless a schedule is, or could be, in its conversation", async () => {
  const later = Date.now() + 3_600_000;
  const row = (thread?: string) => ({
    id: 7,
    account: ME,
    draft_id: "r-7",
    send_at: later,
    ui: { fields: {}, opts: {}, thread },
  });
  async function attempt(thread?: string, multiple = false) {
    const { backend } = setup();
    backend.failing.add("find_draft");
    backend.threads.set("t9", [message({ id: "m9", draft: true })]);
    if (multiple) backend.threads.get("t9")!.push(message({ id: "m10", draft: true }));
    const invoke = (async (cmd: string, args?: Record<string, unknown>) =>
      cmd === "scheduled" ? [row(thread)] : backend.invoke(cmd, args)) as typeof backend.invoke;
    const composer = createComposer(
      fakeMail({ threads: [{ id: "t9", account: ME } as never] }),
      fakeView().view,
      invoke,
    );
    await composer.openDraft(rowKey("t9"), () => {});
    return { paused: backend.of("take_scheduled").length, open: !!composer.state };
  }
  expect(await attempt("other")).toEqual({ paused: 0, open: true });
  expect(await attempt("t9")).toEqual({ paused: 1, open: true });
  expect(await attempt("t9", true)).toEqual({ paused: 0, open: false });
  expect(await attempt(undefined)).toEqual({ paused: 0, open: false });
});

test("a schedule remembers its draft's conversation", async () => {
  const { backend, compose } = setup();
  await compose.open({ to: "ben@example.net", subject: "Later", body: "<p>A message long enough</p>" });
  expect(await compose.schedule(new Date(Date.now() + 3_600_000))).toBe(true);
  expect(backend.of("schedule_send")[0].args.ui).toMatchObject({ thread: "thread-d1" });
});
