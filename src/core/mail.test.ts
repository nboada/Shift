import { afterEach, expect, test } from "bun:test";
import { settings } from "../settings";
import {
  type CoreEvent,
  type Label,
  type Message,
  type Thread,
  createMailCore,
  labelToggle,
  moveChanges,
  relabel,
} from "./mail";

const ANA = "ana@example.com";
const WORK = "ops@example.org";

type Stored = {
  id: string;
  account: string;
  subject: string;
  from: string;
  date: number;
  labels: Set<string>;
  /** Its newest email is an unsent draft. */
  draft?: boolean;
  /** The draft's message id, which Gmail changes on every save. */
  draftId?: string;
};

/** Gmail-like mailboxes in memory, answering the Tauri commands the core uses, with events like the real backend's. */
function fakeBackend(mail: Stored[], { listed = Infinity, page = 2 } = {}) {
  const handlers = new Map<string, ((e: { payload: unknown }) => void)[]>();
  const emit = (event: string, payload: unknown = null) => handlers.get(event)?.forEach((h) => h({ payload }));
  const calls: string[] = [];
  const failing = new Set<string>();
  const delays = new Map<string, number>();
  // How many of each account's newest threads have been synced into the cache; load_more fetches older ones.
  const shown = new Map<string, number>();
  const synced = (s: Stored) => {
    const own = mail.filter((x) => x.account === s.account).sort((a, b) => b.date - a.date);
    return own.indexOf(s) < (shown.get(s.account) ?? listed);
  };
  const inScope = (s: Stored, accounts: string[] | null) => !accounts || accounts.includes(s.account);
  const row = (s: Stored): Thread => ({
    id: s.id,
    account: s.account,
    subject: s.subject,
    sender: s.from,
    snippet: `About ${s.subject}`,
    date: s.date,
    count: 1,
    unread: s.labels.has("UNREAD"),
    starred: s.labels.has("STARRED"),
    primary: true,
    labels: [...s.labels].join(" "),
  });
  const find = (account: string, id: string) => mail.find((s) => s.account === account && s.id === id)!;
  const change = (s: Stored, add: string[], remove: string[]) => {
    remove.forEach((l) => s.labels.delete(l));
    add.forEach((l) => s.labels.add(l));
  };
  // Like the Rust commands: change the cache, tell the UI, ask Gmail; if Gmail refuses, re-fetch (undo) and tell again.
  const labelChange = async (cmd: string, targets: Stored[], add: string[], remove: string[]) => {
    const before = targets.map((s) => new Set(s.labels));
    targets.forEach((s) => change(s, add, remove));
    emit("mail-changed");
    if (failing.has(cmd)) {
      targets.forEach((s, i) => (s.labels = before[i]));
      emit("mail-changed");
      throw "Gmail said no";
    }
  };

  const commands: Record<string, (a: any) => unknown> = {
    status: () => ({ accounts: [ANA, WORK], imap: [WORK], broken: [], demo: false }),
    labels: ({ accounts }) => {
      const inbox = mail.filter((s) => inScope(s, accounts) && synced(s) && s.labels.has("INBOX"));
      return [
        { id: "INBOX", name: "INBOX", kind: "system", unread: inbox.filter((s) => s.labels.has("UNREAD")).length },
        { id: "Label_1", name: "Receipts", kind: "user", unread: 0, color: null },
      ] as Label[];
    },
    threads: ({ label, accounts }) =>
      mail
        .filter((s) => inScope(s, accounts) && synced(s) && (label === null || s.labels.has(label)))
        .sort((a, b) => b.date - a.date)
        .map(row),
    scheduled: () => [],
    load_more: ({ accounts }) => {
      let added = 0;
      let more = false;
      for (const account of accounts ?? [ANA, WORK]) {
        const total = mail.filter((s) => s.account === account).length;
        const now = Math.min(shown.get(account) ?? listed, total);
        shown.set(account, Math.min(now + page, total));
        added += shown.get(account)! - now;
        more ||= shown.get(account)! < total;
      }
      return [added, more];
    },
    search_local: ({ query, accounts }) =>
      mail
        .filter((s) => inScope(s, accounts) && synced(s) && s.subject.toLowerCase().includes(query))
        .slice(0, 100)
        .map(row),
    search_page: ({ query, account, cursor }) => {
      const hits = mail.filter((s) => s.account === account && s.subject.toLowerCase().includes(query));
      const offset = Number(cursor);
      return {
        rows: hits.slice(offset, offset + page).map(row),
        next: hits.length > offset + page ? String(offset + page) : null,
        local: false,
      };
    },
    thread: ({ account, id }): Message[] => {
      const s = find(account, id);
      return [
        {
          // A draft and the email it's sent as are different messages, as in Gmail.
          id: s.draft ? (s.draftId ?? `${id}-draft`) : `${id}-0`,
          draft: s.draft,
          sender: s.from,
          recipients: account,
          cc: "",
          date: s.date,
          subject: s.subject,
          message_id: `<${id}@example.com>`,
          refs: "",
          html: null,
          text: `About ${s.subject}`,
          attachments: [],
          reply_to: "",
          invite: null,
        },
      ];
    },
    modify: ({ account, id, add, remove }) => labelChange("modify", [find(account, id)], add, remove),
    modify_many: ({ account, ids, add, remove }) =>
      labelChange(
        "modify_many",
        ids.map((id: string) => find(account, id)),
        add,
        remove,
      ),
    delete_forever: ({ account, ids }) => {
      if (failing.has("delete_forever")) throw "offline";
      for (const id of ids) mail.splice(mail.indexOf(find(account, id)), 1);
      emit("mail-changed");
    },
  };

  async function invoke<T>(cmd: string, args: Record<string, unknown> = {}): Promise<T> {
    calls.push(cmd);
    const wait = delays.get(`${cmd} ${args.account ?? (args.accounts as string[] | undefined)?.join(",")}`);
    if (wait) await new Promise((r) => setTimeout(r, wait));
    if (failing.has(cmd) && cmd !== "modify" && cmd !== "modify_many" && cmd !== "delete_forever")
      throw `${cmd} failed`;
    return commands[cmd](args) as T;
  }
  const listen = <T>(event: string, handler: (e: { payload: T }) => void) => {
    handlers.set(event, [...(handlers.get(event) ?? []), handler as (e: { payload: unknown }) => void]);
  };
  return { invoke, listen, emit, calls, failing, delays, mail };
}

const at = (day: number) => Date.UTC(2026, 10, day, 9);
const stored = (account: string, id: string, subject: string, day: number, ...labels: string[]): Stored => ({
  id,
  account,
  subject,
  from: `Sender ${id} <${id}@example.net>`,
  date: at(day),
  labels: new Set(labels),
});

function setup(mail = defaultMail(), opts?: { listed?: number; page?: number }) {
  const backend = fakeBackend(mail, opts);
  const core = createMailCore(backend.invoke, backend.listen);
  core.setAccounts([ANA, WORK]);
  const events: CoreEvent[] = [];
  core.subscribe((e) => events.push(e));
  /** Resolves on the next event of this type. */
  const next = (type: CoreEvent["type"]) =>
    new Promise<CoreEvent>((done) => {
      const off = core.subscribe((e) => e.type === type && (off(), done(e)));
    });
  return { backend, core, events, next };
}

const defaultMail = () => [
  stored(ANA, "t1", "Lunch on Friday", 20, "INBOX", "UNREAD"),
  stored(ANA, "t2", "Invoice 1042", 19, "INBOX"),
  stored(WORK, "w1", "Deploy notes", 18, "INBOX", "UNREAD"),
  stored(WORK, "w2", "Old invoice", 10, "SENT"),
];

const ids = (list: Thread[]) => list.map((t) => t.id).sort();

afterEach(() => {
  settings.general.markReadOnOpen = true;
  settings.accountOrder = [];
});

test("accounts follow the user's order, then the order they came in", () => {
  const { core } = setup();
  expect(core.accounts).toEqual([ANA, WORK]);
  settings.accountOrder = [WORK, "gone@example.com"];
  core.setAccounts([ANA, WORK]);
  expect(core.accounts).toEqual([WORK, ANA]);
  // With one account in view, a new email still goes from it; with all of them, from the first.
  expect(core.defaultAccount()).toBe(WORK);
});

test("archiving removes the thread from the Inbox, and undo puts it back", async () => {
  const { core, next } = setup();
  await core.loadThreads();
  const t = core.threads.find((x) => x.id === "t2")!;

  let refreshed = next("refreshed");
  await core.undoable(t, [], ["INBOX"]);
  await refreshed;
  expect(ids(core.threads)).toEqual(["t1", "w1"]);

  refreshed = next("refreshed");
  await core.undo();
  await refreshed;
  expect(ids(core.threads)).toEqual(["t1", "t2", "w1"]);
  expect(core.undo()).toBeNull();
});

test("undo only restores labels the thread had", async () => {
  const { core, backend } = setup();
  core.mailbox = "SENT";
  await core.loadThreads();
  const sent = core.threads[0];
  await core.undoable(sent, ["TRASH"], ["INBOX", "SPAM"], true);
  await core.undo();
  expect([...backend.mail.find((s) => s.id === "w2")!.labels]).toEqual(["SENT"]);
});

test("a refused change is rolled back and reported", async () => {
  const { core, backend, events, next } = setup();
  await core.loadThreads();
  backend.failing.add("modify");
  const t = core.threads.find((x) => x.id === "t1")!;

  const refreshed = next("refreshed");
  const done = core.modify(t, [], ["UNREAD"]);
  expect(t.unread).toBe(false);
  await done;
  await refreshed;
  expect(events).toContainEqual({ type: "error", message: "Couldn't update message: Gmail said no" });
  expect(core.threads.find((x) => x.id === "t1")!.unread).toBe(true);
});

test("a change to several threads is one batch call per account", async () => {
  const { core, backend } = setup();
  await core.loadThreads();
  const [a, b, w] = ["t1", "t2", "w1"].map((id) => core.threads.find((t) => t.id === id)!);
  await core.undoableAll([a, b, w], [], ["INBOX"]);
  expect(backend.calls.filter((c) => c === "modify_many" || c === "modify")).toEqual(["modify_many", "modify"]);
});

test("opening a thread loads its messages and marks it read", async () => {
  const { core, backend } = setup();
  await core.loadThreads();
  let shown: Message[] = [];
  expect(await core.openThread(core.rowKey({ account: ANA, id: "t1" }), (m) => (shown = m))).toBe(true);
  expect(core.selected).toBe(core.rowKey({ account: ANA, id: "t1" }));
  expect(shown.map((m) => m.subject)).toEqual(["Lunch on Friday"]);
  expect(core.messages).toBe(shown);
  expect(backend.mail.find((s) => s.id === "t1")!.labels.has("UNREAD")).toBe(false);
  // It keeps its place among the new mail until the mailbox is left.
  expect(core.sectionOf(core.threads.find((t) => t.id === "t1")!)).toBe("people");
});

test("opening leaves mail unread when Settings say so, and a late answer doesn't replace a newer one", async () => {
  settings.general.markReadOnOpen = false;
  const { core, backend } = setup();
  await core.loadThreads();
  backend.delays.set("thread undefined", 30);
  const first = core.openThread(core.rowKey({ account: ANA, id: "t1" }));
  const second = core.openThread(core.rowKey({ account: WORK, id: "w1" }));
  expect(await first).toBe(false);
  expect(await second).toBe(true);
  expect(core.messages[0].subject).toBe("Deploy notes");
  expect(backend.mail.find((s) => s.id === "w1")!.labels.has("UNREAD")).toBe(true);
});

test("loadMore appends the next page and stops at the end", async () => {
  const mail = [1, 2, 3, 4, 5].map((n) => stored(ANA, `a${n}`, `Note ${n}`, 20 - n, "INBOX"));
  const { core, backend, next } = setup(mail, { listed: 2, page: 2 });
  core.setScope([ANA]);
  await core.loadThreads();
  expect(core.threads.map((t) => t.id)).toEqual(["a1", "a2"]);

  let refreshed = next("refreshed");
  await core.loadMore();
  await refreshed;
  expect(core.threads.map((t) => t.id)).toEqual(["a1", "a2", "a3", "a4"]);

  refreshed = next("refreshed");
  await core.loadMore();
  await refreshed;
  expect(core.threads.map((t) => t.id)).toEqual(["a1", "a2", "a3", "a4", "a5"]);

  await core.loadMore();
  expect(backend.calls.filter((c) => c === "load_more")).toHaveLength(2);
});

test("search results from several accounts arrive one account at a time and merge", async () => {
  const { core, backend, events } = setup();
  backend.delays.set(`search_page ${WORK}`, 30);
  core.search = "invoice";
  const done = core.loadThreads();
  await new Promise((r) => setTimeout(r, 10));
  expect(ids(core.threads)).toEqual(["t2"]);
  expect(events).toContainEqual({ type: "searching", query: "invoice" });
  await done;
  expect(core.threads.map((t) => t.id)).toEqual(["t2", "w2"]);
});

test("a failed account's search keeps the other account's results and reports the error", async () => {
  const { core, backend } = setup();
  const invoke = backend.invoke;
  const core2 = createMailCore(
    (<T>(cmd: string, args?: Record<string, unknown>) =>
      cmd === "search_page" && args?.account === WORK
        ? Promise.reject("offline")
        : invoke<T>(cmd, args)) as typeof invoke,
    backend.listen,
  );
  core2.setAccounts(core.accounts);
  core2.search = "invoice";
  await expect(core2.loadThreads()).rejects.toBe("offline");
  expect(ids(core2.threads)).toEqual(["t2"]);
});

test("older matches use only outstanding cursors, retry failed pages and merge duplicate preview hits", async () => {
  const rows = Array.from({ length: 101 }, (_, i) => stored(ANA, String(i), "Invoice", 101 - i, "INBOX"));
  rows.push(stored(WORK, "0", "Invoice", 102, "INBOX"));
  const { core, backend } = setup(rows, { page: 100 });
  await core.submitSearch("invoice");
  expect(core.threads).toHaveLength(101);
  expect(core.searchStatus().action).toBe("Load older matches");
  backend.failing.add("search_page");
  await expect(core.moreMatches()).rejects.toBe("search_page failed");
  expect(core.searchStatus().action).toBe("Retry failed searches");
  backend.failing.clear();
  await Promise.all([core.moreMatches(), core.moreMatches()]);
  expect(core.threads).toHaveLength(102);
  expect(core.threads.at(-1)?.id).toBe("100");
  expect(core.searchStatus().incomplete).toBe(false);
  await core.moreMatches();
  expect(backend.calls.filter((c) => c === "search_page")).toHaveLength(4);
});

test("typing again while previewing cancels the pending submission and reuses a preview", async () => {
  const { core, backend } = setup();
  core.beginSearch("invoice");
  const first = core.previewSearch("invoice");
  const submitted = core.submitSearch("invoice");
  core.beginSearch("lunch");
  await Promise.all([first, submitted]);
  expect(backend.calls).toEqual(["search_local"]);
  expect(core.threads).toEqual([]);
  await core.previewSearch("lunch");
  expect(ids(core.threads)).toEqual(["t1"]);
  expect(core.searchStatus().incomplete).toBe(true);
});

test("late pages cannot replace a new query or offer old cursors", async () => {
  const { core, backend } = setup(defaultMail(), { page: 1 });
  backend.delays.set(`search_page ${ANA}`, 20);
  core.search = "i";
  const pending = core.loadThreads();
  core.beginSearch("deploy");
  await core.previewSearch("deploy");
  await pending;
  expect(ids(core.threads)).toEqual(["w1"]);
  expect(core.searchStatus().action).toBe("");
});

test("empty cached results still report incomplete coverage and the oldest cached date", async () => {
  const { backend } = setup();
  const core = createMailCore(
    <T>(cmd: string, args?: Record<string, unknown>) =>
      cmd === "search_page"
        ? Promise.resolve({ rows: [], next: null, local: true, oldest: at(4) } as T)
        : backend.invoke<T>(cmd, args),
    backend.listen,
  );
  core.setAccounts([ANA]);
  await core.submitSearch("missing");
  const status = core.searchStatus();
  expect(status.incomplete).toBe(true);
  expect(status.details).toContain(ANA);
  expect(status.details).toContain(new Date(at(4)).toLocaleDateString());
});

test("a mail-changed event refreshes the labels and the current list, once per burst", async () => {
  const { core, backend, next } = setup();
  await core.loadThreads();
  backend.mail.push(stored(ANA, "t3", "New reply", 21, "INBOX", "UNREAD"));
  backend.calls.length = 0;
  const refreshed = next("refreshed");
  backend.emit("mail-changed");
  backend.emit("mail-changed");
  backend.emit("mail-changed");
  await refreshed;
  expect(core.threads[0].id).toBe("t3");
  expect(core.labels.find((l) => l.id === "INBOX")!.unread).toBe(3);
  expect(backend.calls.filter((c) => c === "threads")).toHaveLength(1);
});

test("sync errors are passed on to the interface", () => {
  const { backend, events } = setup();
  backend.emit("sync-error", "token expired");
  expect(events).toContainEqual({ type: "sync-error", message: "token expired" });
});

test("a slower, older list load doesn't replace the mailbox the user moved to", async () => {
  const { core, backend } = setup();
  const slow = createMailCore(
    (<T>(cmd: string, args?: Record<string, unknown>) =>
      cmd === "threads" && args?.label === "INBOX"
        ? new Promise<T>((r) => setTimeout(() => r(backend.invoke<T>(cmd, args)), 30))
        : backend.invoke<T>(cmd, args)) as typeof backend.invoke,
    backend.listen,
  );
  slow.setAccounts(core.accounts);
  const inbox = slow.loadThreads();
  slow.mailbox = "SENT";
  await slow.loadThreads();
  await inbox;
  expect(slow.threads.map((t) => t.id)).toEqual(["w2"]);
});

test("a single-account scope keeps system mailboxes and leaves labels for the Inbox", async () => {
  const { core } = setup();
  core.mailbox = "Label_1";
  core.setScope([WORK]);
  expect(core.scope).toEqual([WORK]);
  expect(core.mailbox).toBe("INBOX");
  await core.loadThreads();
  expect(ids(core.threads)).toEqual(["w1"]);
  core.setScope([ANA, WORK]);
  expect(core.scope).toBeNull();
});

test("delete forever goes to each account once and reports failures", async () => {
  const { core, backend, events } = setup();
  await core.loadThreads();
  expect(await core.deleteForever(core.threads.filter((t) => t.account === ANA))).toBe(true);
  expect(backend.mail.map((s) => s.id)).toEqual(["w1", "w2"]);
  backend.failing.add("delete_forever");
  expect(await core.deleteForever(core.threads.filter((t) => t.id === "w1"))).toBe(false);
  expect(events).toContainEqual({ type: "error", message: "offline" });
});

test("rows being deleted for good stay off the list while the server works", async () => {
  const { core, backend } = setup();
  await core.loadThreads();
  backend.delays.set("delete_forever undefined", 30);
  const deleting = core.deleteForever(core.threads.filter((t) => t.id === "w1"));
  await core.loadThreads();
  expect(ids(core.threads)).not.toContain("w1");
  await deleting;
});

// Label ids per account, as Gmail numbers them: the same name has a different id in each account.
const RECEIPTS: Record<string, string> = { [ANA]: "Label_1", [WORK]: "Label_9" };

test("moving several threads into a label uses each account's own id and is undone in one step", async () => {
  const { core, backend, next } = setup();
  await core.loadThreads();
  const changes = moveChanges(core.threads, "Receipts", (a) => RECEIPTS[a]);
  expect(changes.map((c) => [c.t.id, c.add, c.remove]).sort()).toEqual([
    ["t1", ["Label_1"], ["INBOX"]],
    ["t2", ["Label_1"], ["INBOX"]],
    ["w1", ["Label_9"], ["INBOX"]],
  ]);
  let refreshed = next("refreshed");
  await core.undoableChanges(changes);
  await refreshed;
  expect(core.threads).toEqual([]);
  expect([...backend.mail.find((s) => s.id === "w1")!.labels].sort()).toEqual(["Label_9", "UNREAD"]);

  refreshed = next("refreshed");
  await core.undo();
  await refreshed;
  expect(ids(core.threads)).toEqual(["t1", "t2", "w1"]);
  expect(core.undo()).toBeNull();
});

test("moving to Archive takes threads out of their folder, and skips accounts without the label", () => {
  const t = (id: string, account: string, labels: string) => ({ id, account, labels }) as Thread;
  const list = [t("a", ANA, "SPAM UNREAD"), t("b", WORK, "SENT")];
  expect(moveChanges(list, "ARCHIVE").map((c) => [c.add, c.remove])).toEqual([
    [[], ["SPAM"]],
    [[], []],
  ]);
  expect(moveChanges(list, "INBOX").map((c) => c.remove)).toEqual([["SPAM"], []]);
  expect(moveChanges(list, "Receipts", (a) => (a === ANA ? "Label_1" : undefined)).map((c) => c.t.id)).toEqual(["a"]);
});

test("a label on several threads: off for all when all have it, otherwise on for the rest", () => {
  const t = (id: string, account: string, labels: string) => ({ id, account, labels }) as Thread;
  const id = (a: string) => RECEIPTS[a];
  const some = [t("a", ANA, "INBOX Label_1"), t("b", WORK, "INBOX")];
  const toggle = labelToggle(some, id);
  expect(toggle.state).toBe("some");
  expect(toggle.changes.map((c) => [c.t.id, c.add, c.remove])).toEqual([["b", ["Label_9"], []]]);
  toggle.changes.forEach(relabel);
  expect(some[1].labels).toBe("INBOX Label_9");

  const all = labelToggle(some, id);
  expect(all.state).toBe("all");
  all.changes.forEach(relabel);
  expect(some.map((x) => x.labels)).toEqual(["INBOX", "INBOX"]);
  expect(labelToggle(some, id).state).toBe("none");
  expect(labelToggle(some, () => undefined)).toEqual({ state: "none", changes: [] });
});

test("a draft that's been sent counts as a change to the open conversation", async () => {
  const { core, backend, next } = setup();
  backend.mail.find((s) => s.id === "t2")!.draft = true;
  await core.loadThreads();
  await core.openThread(core.rowKey({ account: ANA, id: "t2" }));
  expect(await core.openChanged()).toBe(false);

  // Sent elsewhere (the send timer): same number of emails, but the draft is now the sent email.
  backend.mail.find((s) => s.id === "t2")!.draft = false;
  const refreshed = next("refreshed");
  backend.emit("mail-changed");
  await refreshed;
  expect(await core.openChanged()).toBe(true);
});

test("while replying, a saved draft isn't a change to the open conversation, but its sent email is", async () => {
  const { core, backend, next } = setup();
  const t2 = backend.mail.find((s) => s.id === "t2")!;
  t2.draft = true;
  await core.loadThreads();
  await core.openThread(core.rowKey({ account: ANA, id: "t2" }));

  const refresh = async () => {
    const refreshed = next("refreshed");
    backend.emit("mail-changed");
    await refreshed;
  };
  t2.draftId = "t2-draft-2";
  await refresh();
  expect(await core.openChanged(true)).toBe(false);
  expect(await core.openChanged()).toBe(true);

  t2.draft = false;
  await refresh();
  expect(await core.openChanged(true)).toBe(true);
});

test("switching threads clears the previous reply context even when the new thread fails to load", async () => {
  const { core, backend } = setup();
  core.mailbox = null;
  await core.loadThreads();
  await core.openThread(core.rowKey({ account: ANA, id: "t2" }));
  expect(core.messages).toHaveLength(1);
  backend.failing.add("thread");
  const opening = core.openThread(core.rowKey({ account: WORK, id: "w2" }));
  expect(core.messages).toEqual([]);
  await expect(opening).rejects.toBeDefined();
  expect(core.messages).toEqual([]);
});

test("scrolling beyond 1000 cached conversations expands the local list before fetching remotely", async () => {
  const row = { id: "t", labels: "INBOX", date: 0 } as Thread;
  const limits: number[] = [];
  const core = createMailCore(
    async <T>(cmd: string, args?: Record<string, unknown>) => {
      expect(cmd).toBe("threads");
      const limit = Number(args?.limit);
      limits.push(limit);
      return Array.from({ length: Math.min(limit, 1050) }, (_, i) => ({ ...row, id: String(i) })) as T;
    },
    () => {},
  );
  await core.loadThreads();
  await core.loadMore();
  expect(limits).toEqual([1000, 2000]);
  expect(core.threads.length).toBe(1050);
});

test("a slow label request from the last scope cannot replace the current counts", async () => {
  const { core, backend, events } = setup();
  backend.delays.set(`labels ${ANA}`, 30);
  core.setScope([ANA]);
  const first = core.loadLabels();
  backend.delays.clear();
  core.setScope([WORK]);
  await core.loadLabels();
  await first;
  expect(events.filter((e) => e.type === "labels")).toHaveLength(1);
  expect(backend.calls.filter((c) => c === "labels")).toHaveLength(4);
});

test("Undo of a move keeps a user label the thread already had", async () => {
  const { core, backend } = setup([stored(ANA, "t", "Demo", 1, "INBOX", "Label_1")]);
  await core.loadThreads();
  await core.undoableAll(core.threads, ["Label_1"], ["INBOX"]);
  await core.undo();
  expect([...backend.mail[0].labels].sort()).toEqual(["INBOX", "Label_1"]);
});

test("the reader reuses recent bodies and releases older conversations", async () => {
  const { core, backend } = setup(Array.from({ length: 9 }, (_, i) => stored(ANA, String(i), "Mail", 1)));
  for (let i = 0; i < 8; i++) await core.loadMessages(ANA, String(i));
  const first = core.loadMessages(ANA, "0");
  await core.loadMessages(ANA, "8");
  expect(core.loadMessages(ANA, "0")).toBe(first);
  expect(backend.calls.filter((cmd) => cmd === "thread")).toHaveLength(9);
  await core.loadMessages(ANA, "1");
  expect(backend.calls.filter((cmd) => cmd === "thread")).toHaveLength(10);
});

test("undo doesn't take off a label the thread already had", async () => {
  const { core, backend } = setup();
  await core.loadThreads();
  const t = core.threads.find((x) => x.id === "t1")!;
  await core.undoable(t, ["INBOX", "STARRED"], []);
  await core.undo();
  expect(backend.mail.find((s) => s.id === "t1")!.labels.has("INBOX")).toBe(true);
});

test("undo puts a row back in search results, which a refresh doesn't reload", async () => {
  const { core } = setup();
  core.showResults("invoice", [(await core.loadThreads(), core.threads.find((x) => x.id === "t2")!)]);
  const [t] = core.threads;
  core.threads = [];
  await core.undoable(t, [], ["INBOX"]);
  await core.undo();
  expect(ids(core.threads)).toEqual(["t2"]);
});

test("identical thread ids select, read and archive only the intended account", async () => {
  const { core, backend } = setup([
    stored(ANA, "same", "Personal", 20, "INBOX"),
    stored(WORK, "same", "Work", 19, "INBOX", "UNREAD"),
  ]);
  await core.loadThreads();
  const personal = core.threads.find((t) => t.account === ANA)!;
  const work = core.threads.find((t) => t.account === WORK)!;
  const key = core.rowKey(work);
  expect(core.byKey(key)).toBe(work);
  expect(await core.openThread(key)).toBe(true);
  expect(core.messages[0].subject).toBe("Work");
  expect(core.sectionOf(personal)).toBe("seen");
  expect(backend.mail[1].labels.has("UNREAD")).toBe(false);
  core.threads = [personal];
  await core.undoable(work, [], ["INBOX"]);
  expect(backend.mail[0].labels.has("INBOX")).toBe(true);
  expect(backend.mail[1].labels.has("INBOX")).toBe(false);
  await core.undo();
  expect(new Set(core.threads.map(core.rowKey))).toEqual(new Set([core.rowKey(personal), key]));
  expect(await core.openThread("same")).toBe(false);
});

test("search from Scheduled or Drafts opens ordinary mail and prefetches neighbours", async () => {
  for (const mailbox of ["SCHEDULED", "DRAFT"]) {
    const { core, backend } = setup();
    core.mailbox = null;
    await core.loadThreads();
    core.mailbox = mailbox;
    core.showResults(
      "invoice",
      core.threads.filter((t) => t.subject.toLowerCase().includes("invoice")),
    );
    expect(core.inMailbox(mailbox)).toBe(false);
    expect(await core.openThread(core.rowKey(core.threads[1]))).toBe(true);
    expect(core.messages[0].subject).toBe("Old invoice");
    expect(backend.calls.filter((c) => c === "thread")).toHaveLength(2);
  }
});

test("undo restores labels without inserting rows into another scope, mailbox or search", async () => {
  for (const change of ["account", "mailbox", "query"]) {
    const { core, backend } = setup();
    core.setScope([ANA]);
    await core.loadThreads();
    const [t] = core.threads;
    core.showResults("lunch", []);
    await core.undoable(t, [], ["INBOX"]);
    if (change === "account") core.setScope([WORK]);
    if (change === "mailbox") core.mailbox = "SENT";
    if (change === "query") core.showResults("invoice", []);
    const undone = core.undo();
    expect(core.threads).toEqual([]);
    await undone;
    // An active search is run again rather than patched.
    expect(backend.calls.includes("search_page")).toBe(true);
    expect(backend.mail[0].labels.has("INBOX")).toBe(true);
  }
});
