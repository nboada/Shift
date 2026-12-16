import { invoke as tauriInvoke } from "@tauri-apps/api/core";
import { listen as tauriListen } from "@tauri-apps/api/event";
import type { Attachment } from "../attachments";
import type { Invite } from "../invite";
import { parseAddress, splitList } from "../recipients";
import { formatWhen } from "../schedule";
import { accountSettings, orderAccounts, settings } from "../settings";

export type Label = { id: string; name: string; kind: string; unread: number; color: string | null };
export type Thread = {
  id: string;
  subject: string;
  sender: string;
  snippet: string;
  date: number;
  count: number;
  unread: boolean;
  starred: boolean;
  primary: boolean;
  labels: string;
  /** Address of the account the thread belongs to. */
  account: string;
  /** The one-time code in the newest email, while it's fresh (under an hour old). */
  code?: string | null;
};
export type Message = {
  id: string;
  sender: string;
  recipients: string;
  cc: string;
  date: number;
  subject: string;
  message_id: string;
  refs: string;
  html: string | null;
  text: string | null;
  attachments: Attachment[];
  /** Where replies go when the sender set Reply-To (mailing lists, help desks); empty otherwise. */
  reply_to: string;
  /** The calendar event when the email is an invite, or an answer to one. */
  invite: Invite | null;
  /** An unsent draft of the user's in this conversation. */
  draft?: boolean;
  /** The one-time code in the email, while it's fresh. */
  code?: string | null;
  /** The sender is a mailing list that offers a way to unsubscribe (the `unsubscribe` command). */
  unsubscribe?: boolean;
};
export type Fields = { to?: string; cc?: string; bcc?: string; subject?: string; body?: string };
export type Scheduled = {
  id: number;
  account: string;
  draft_id: string | null;
  send_at: number;
  sending: boolean;
  error: string | null;
  draft: { to: string };
  /** The composer's own data for reopening it; only the UI reads `opts`. */
  ui: { fields: Fields; opts: unknown; thread?: string };
};
export type Status = { accounts: string[]; imap: string[]; broken: string[]; demo: boolean };
export type Change = { t: Thread; add: string[]; remove: string[] };

export type CoreEvent =
  /** Labels and unread counts were reloaded. */
  | { type: "labels" }
  /** The list, the selection or a thread's flags changed. */
  | { type: "threads" }
  /** A mailbox list (not a search) finished loading. */
  | { type: "loaded" }
  /** Search results arrived from some accounts; others are still searching. */
  | { type: "searching"; query: string }
  /** A refresh after a change in the cache finished. */
  | { type: "refreshed" }
  | { type: "error"; message: string }
  | { type: "sync-error"; message: string };

export type Invoke = <T>(cmd: string, args?: Record<string, unknown>) => Promise<T>;
export type Listen = <T>(event: string, handler: (e: { payload: T }) => void) => unknown;

export const SYSTEM: [string | null, string, string][] = [
  ["INBOX", "Inbox", "inbox"],
  ["STARRED", "Starred", "star"],
  ["IMPORTANT", "Important", "bookmark"],
  ["SENT", "Sent", "send"],
  ["DRAFT", "Drafts", "file"],
  ["SCHEDULED", "Scheduled", "clock"],
  ["ARCHIVE", "Archive", "archive"],
  [null, "All Mail", "mail"],
  ["SPAM", "Spam", "alert-octagon"],
  ["TRASH", "Trash", "trash"],
];

export type Section = "pinned" | "new" | "people" | "notifications" | "seen";
export const SECTIONS: [Section, string, string][] = [
  ["pinned", "Pinned", "push-pin"],
  ["new", "New", "envelope-simple"],
  ["people", "People", "user"],
  ["notifications", "Notifications", "bell"],
  ["seen", "Seen", "eye"],
];

/** Gmail labels that act as folders: mail sits in at most one, and Archive is none of them. */
export const FOLDERS = ["INBOX", "SPAM", "TRASH"];

function labelsInScope(lists: Label[][]) {
  if (lists.length === 1) return lists[0];
  const merged = new Map<string, Label>();
  for (const list of lists) {
    for (const label of list) {
      const id = label.kind === "user" ? `name:${label.name}` : label.id;
      const found = merged.get(id);
      if (found) {
        found.unread += label.unread;
        found.color ??= label.color;
      } else merged.set(id, { ...label, id });
    }
  }
  return [...merged.values()];
}

export type MailCore = ReturnType<typeof createMailCore>;

const rowKey = ({ account, id }: Pick<Thread, "account" | "id">) => JSON.stringify([account, id]);
export const parseRowKey = (key: string) => JSON.parse(key) as [string, string];

/**
 * The mail state and the actions on it, shared by every interface. It reaches the backend only through `invoke` and
 * `listen`, and tells interfaces what changed through `subscribe`; it never touches the DOM.
 */
export function createMailCore(
  invoke: Invoke = tauriInvoke as Invoke,
  listen: Listen = tauriListen as unknown as Listen,
) {
  const subscribers = new Set<(e: CoreEvent) => void>();
  const emit = (e: CoreEvent) => subscribers.forEach((fn) => fn(e));

  /** Bumped on every list load, so a slow result (a search, another mailbox) can't land after the user moved on. */
  let loadSeq = 0;
  type SearchPage = { rows: Thread[]; next: string | null; local: boolean; oldest?: number | null };
  type Coverage = Omit<SearchPage, "rows"> & { failed?: boolean; pending?: boolean };
  const coverage = new Map<string, Coverage>();
  const searchScope = (): string[] => mail.scope ?? mail.accounts.filter((a) => accountSettings(a).unified !== false);
  let preview: Promise<void> | undefined;
  let previewFailed = false;
  let previewPending = false;
  let labelSeq = 0;
  let refreshQueued = false;
  const removalHandlers = new Set<(account: string) => Promise<unknown>>();
  // Being deleted for good: the server goes first, so a refresh meanwhile would put these rows back for a moment.
  const deleting = new Set<string>();
  const emptying = new Set<string>();
  const loadingMore = new Set<string>();
  const listLimits = new Map<string, number>();
  const pageKey = () =>
    JSON.stringify([mail.mailbox, mail.scope ?? mail.accounts.filter((a) => accountSettings(a).unified)]);
  const pageSize = 1000;
  const loadMoreAfter = new Map<string, number>(); // after a failure (offline), wait a minute rather than retry on every scroll
  const noMore = new Set<string>();
  /** Messages of the open email and its neighbours, loaded ahead so moving on doesn't wait. */
  const nearby = new Map<string, Promise<Message[]>>();
  // Archive, delete, spam and move, newest last; one entry per action, so Undo reverts a whole multi-selection.
  const viewKey = () => JSON.stringify([pageKey(), mail.scope, mail.search]);
  const undoStack: { view: string | null; changes: Change[] }[] = [];

  const mail = {
    rowKey,
    byKey(key: string | null | undefined): Thread | undefined {
      return key ? mail.threads.find((t) => rowKey(t) === key) : undefined;
    },
    inMailbox(id: string): boolean {
      return !mail.search && mail.mailbox === id;
    },
    /** Signed-in accounts, in the user's order (`accountOrder`), then oldest first. */
    accounts: [] as string[],
    /** Accounts signed in with a password over IMAP rather than with Google. */
    imapAccounts: new Set<string>(),
    /** The fake mailbox (`SHIFT_DEMO`), as the backend reports it. */
    demo: false,
    /** Which accounts the sidebar and list show; null is "All accounts". */
    scope: null as string[] | null,
    mailbox: "INBOX" as string | null,
    search: null as string | null,
    threads: [] as Thread[],
    selected: null as string | null,
    messages: [] as Message[],
    /** Every label in scope, with unread counts. */
    labels: [] as Label[],
    userLabels: [] as Label[],
    /** Each account's own user labels, for the per-thread Label and Move menus (ids differ between accounts). */
    accountLabels: new Map<string, Label[]>(),
    /** Each account's unread count per label id, for the sidebar's per-account rows. */
    accountUnread: new Map<string, Map<string, number>>(),
    /** Rows of the Scheduled view by list id; they are emails waiting on this device, not Gmail threads. */
    scheduledRows: new Map<string, Scheduled>(),
    // Threads opened while this mailbox is showing keep their section, so reading one doesn't make the list jump.
    keptUnread: new Set<string>(),

    subscribe(fn: (e: CoreEvent) => void) {
      subscribers.add(fn);
      return () => void subscribers.delete(fn);
    },

    async loadStatus() {
      const s = await invoke<Status>("status");
      mail.imapAccounts = new Set(s.imap);
      mail.demo = s.demo;
      return s;
    },

    onAccountRemoved(fn: (account: string) => Promise<unknown>) {
      removalHandlers.add(fn);
    },

    /** Remove accounts from scope before waiting for their local data to be deleted. */
    async dropAccounts(left: string[]) {
      const gone = mail.accounts.filter((a) => !left.includes(a));
      mail.setAccounts(left);
      await Promise.all(gone.flatMap((a) => [...removalHandlers].map((fn) => fn(a))));
    },

    /** Takes the accounts in any order and keeps them in the user's (Settings → Accounts). */
    setAccounts(list: string[]) {
      mail.accounts = orderAccounts(list);
      mail.scope = mail.scope?.filter((a) => list.includes(a)) ?? null;
      if (!mail.scope?.length) mail.scope = null;
    },

    /** Where a new email is sent from: the account on screen when viewing one, else the default from Settings → Composer. */
    defaultAccount() {
      if (mail.scope?.length === 1) return mail.scope[0];
      const pick = settings.composer.defaultFrom;
      return pick && mail.accounts.includes(pick) && (!mail.scope || mail.scope.includes(pick))
        ? pick
        : (mail.scope?.[0] ?? mail.accounts[0]);
    },

    pinnedFirst: () => settings.inbox.pinnedOnTop && mail.mailbox === "INBOX" && !mail.search,
    // "smart" groups the Inbox into Pinned/People/Notifications/Seen; "list" is plain newest-first.
    smartInbox: () => settings.inbox.view === "smart" && mail.mailbox === "INBOX" && !mail.search,

    sectionOf(t: Thread): Section {
      if (t.starred && settings.inbox.pinnedOnTop) return "pinned";
      if (!t.unread && !mail.keptUnread.has(rowKey(t))) return "seen";
      if (!settings.inbox.splitUnread) return "new";
      return t.primary ? "people" : "notifications";
    },

    /** Smart Inbox order (pinned, unread people, unread notifications, seen) so j/k follows what's on screen. */
    sortForInbox(list: Thread[]) {
      const rank = (t: Thread) => {
        const section = mail.sectionOf(t);
        return SECTIONS.findIndex(([key]) => key === section);
      };
      if (mail.smartInbox()) return [...list].sort((a, b) => rank(a) - rank(b) || b.date - a.date);
      // The plain Inbox list also keeps pinned mail on top; sort is stable, so each part stays newest first.
      return mail.pinnedFirst() ? [...list].sort((a, b) => Number(b.starred) - Number(a.starred)) : list;
    },

    async loadLabels() {
      const seq = ++labelSeq;
      const scope = mail.scope;
      const perAccount = await Promise.all(
        mail.accounts.map(async (a) => [a, await invoke<Label[]>("labels", { accounts: [a] })] as const),
      );
      if (seq !== labelSeq || scope !== mail.scope) return;
      const included = perAccount.filter(([a]) =>
        scope?.length ? scope.includes(a) : accountSettings(a).unified !== false,
      );
      const labels = labelsInScope(included.map(([, list]) => list));
      mail.labels = labels;
      mail.userLabels = labels.filter((l) => l.kind === "user");
      mail.accountLabels = new Map(perAccount.map(([a, list]) => [a, list.filter((l) => l.kind === "user")]));
      mail.accountUnread = new Map(perAccount.map(([a, list]) => [a, new Map(list.map((l) => [l.id, l.unread]))]));
      emit({ type: "labels" });
    },

    async loadThreads(): Promise<void> {
      const seq = ++loadSeq;
      if (mail.inMailbox("SCHEDULED")) {
        const rows = await invoke<Scheduled[]>("scheduled", { accounts: mail.scope });
        if (seq !== loadSeq) return;
        mail.scheduledRows.clear();
        mail.threads = rows.map((r) => {
          // Row ids are numbered per account, so two accounts can both have row 1: the list id carries the account.
          const id = `${r.account}:${r.id}`;
          mail.scheduledRows.set(rowKey({ account: r.account, id }), r);
          return {
            id,
            account: r.account,
            subject: r.ui.fields.subject ?? "",
            // Names where the draft has them, else addresses: a bare "<a@b>" would otherwise show as just "To:".
            sender: `To: ${splitList(r.draft.to)
              .map((a) => parseAddress(a).find(Boolean))
              .join(", ")}`,
            snippet: r.sending
              ? "Sending…"
              : r.error
                ? `Couldn't send yet, trying again: ${r.error}`
                : `Sends ${formatWhen(new Date(r.send_at))}`,
            date: r.send_at,
            count: 1,
            unread: false,
            starred: false,
            primary: true,
            labels: "",
          };
        });
        emit({ type: "threads" });
        emit({ type: "loaded" });
        return;
      }
      if (mail.search) {
        if (!preview) mail.threads = [];
        coverage.clear();
        for (const account of searchScope()) coverage.set(account, { next: null, local: false });
        return searchAccounts(mail.search, seq, [...coverage.keys()]);
      }
      const list = await invoke<Thread[]>("threads", {
        label: mail.mailbox,
        accounts: mail.scope,
        limit: listLimits.get(pageKey()) ?? pageSize,
      });
      if (seq !== loadSeq) return;
      const shown = emptying.has(mail.mailbox ?? "") ? [] : list.filter((t) => !deleting.has(rowKey(t)));
      mail.threads = mail.sortForInbox(shown);
      emit({ type: "threads" });
      emit({ type: "loaded" });
    },

    beginSearch(query: string | null) {
      loadSeq++;
      coverage.clear();
      preview = undefined;
      previewFailed = false;
      previewPending = !!query;
      if (query || mail.search) mail.threads = [];
      mail.search = query;
    },

    showResults(query: string, rows: Thread[]) {
      mail.beginSearch(query);
      previewPending = false;
      preview = Promise.resolve();
      mail.threads = rows;
      emit({ type: "threads" });
    },

    previewSearch(query: string): Promise<void> {
      if (query !== mail.search) return Promise.resolve();
      const seq = loadSeq;
      const scope = JSON.stringify(searchScope());
      return (preview ??= invoke<Thread[]>("search_local", { query, accounts: mail.scope })
        .then(
          (rows) => {
            if (seq === loadSeq && scope === JSON.stringify(searchScope())) mail.threads = rows;
          },
          () => {
            if (seq === loadSeq) previewFailed = true;
          },
        )
        .finally(() => {
          if (seq !== loadSeq) return;
          previewPending = false;
          emit({ type: "threads" });
        }));
    },

    async submitSearch(query: string) {
      if (query !== mail.search) mail.beginSearch(query);
      const seq = loadSeq;
      const scope = JSON.stringify(searchScope());
      await mail.previewSearch(query);
      if (
        seq === loadSeq &&
        query === mail.search &&
        scope === JSON.stringify(searchScope()) &&
        !mail.searchStatus().busy
      )
        await mail.loadThreads();
    },

    searchStatus() {
      const pages = [...coverage.values()];
      const busy = previewPending || pages.some((p) => p.pending);
      const failed = pages.some((p) => p.failed);
      const more = pages.some((p) => !p.failed && p.next != null);
      const incomplete = busy || !pages.length || failed || more || pages.some((p) => p.local);
      const details = searchScope().map((account) => {
        const page = coverage.get(account);
        if (!page) return account;
        const oldest = page.oldest == null ? "" : ` (oldest cached: ${new Date(page.oldest).toLocaleDateString()})`;
        const source = page.local ? "cached mail only" + oldest : "Gmail";
        if (page.pending) return account + " · searching…";
        if (page.failed) return account + " · incomplete, search failed";
        return account + " · " + source + (page.next != null ? " · more matches possible" : "");
      });
      const summary = !details.length
        ? "No accounts in this view"
        : !pages.length
          ? previewPending
            ? "Searching cached mail…"
            : previewFailed
              ? "Cached search failed"
              : "Cached preview only"
          : busy
            ? "Searching…"
            : incomplete
              ? "Partial results"
              : "Search complete";
      return {
        busy,
        incomplete,
        details: [summary, ...details].join(" · "),
        action: busy
          ? ""
          : failed && more
            ? "Retry and load older matches"
            : failed
              ? "Retry failed searches"
              : more
                ? "Load older matches"
                : "",
      };
    },

    async moreMatches() {
      if (!mail.search || mail.searchStatus().busy) return;
      const accounts = searchScope().filter((account) => {
        const page = coverage.get(account);
        return page?.failed || page?.next != null;
      });
      if (accounts.length) await searchAccounts(mail.search, ++loadSeq, accounts);
    },

    /**
     * Older mail beyond what the first sync listed: fetched when the list is scrolled near its end, a page at a time per
     * account. Stops asking once the backend says there's nothing older for this mailbox and view.
     */
    async loadMore() {
      const key = pageKey();
      if (
        loadingMore.has(key) ||
        mail.search ||
        mail.mailbox === "SCHEDULED" ||
        Date.now() < (loadMoreAfter.get(key) ?? 0)
      )
        return;
      loadingMore.add(key);
      try {
        const limit = listLimits.get(key) ?? pageSize;
        if (mail.threads.length >= limit) {
          listLimits.set(key, limit + pageSize);
          await mail.loadThreads();
          if (pageKey() !== key || mail.search || mail.threads.length > limit) return;
        }
        if (noMore.has(key)) return;
        const [added, more] = await invoke<[number, boolean]>("load_more", {
          accounts: mail.scope,
          label: mail.mailbox,
        });
        if (!more) noMore.add(key);
        if (added) mail.refresh();
      } catch {
        loadMoreAfter.set(key, Date.now() + 60_000);
      } finally {
        loadingMore.delete(key);
      }
    },

    refresh() {
      if (refreshQueued) return;
      refreshQueued = true;
      // A short timer, not requestAnimationFrame: rAF is paused while the window is hidden, which left the list empty
      // when Shift started or reloaded in the background. The 60 ms gathers bursts (a bulk archive sends one
      // mail-changed per thread) into one repaint.
      setTimeout(async () => {
        refreshQueued = false;
        // Something changed in the cache, so messages loaded ahead may be out of date.
        nearby.clear();
        await mail.loadLabels();
        if (!mail.search) await mail.loadThreads();
        emit({ type: "refreshed" });
        if (mail.selected) mail.prefetchAround(mail.selected);
      }, 60);
    },

    loadMessages(account: string, id: string) {
      const key = rowKey({ account, id });
      const cached = nearby.get(key);
      if (cached) {
        nearby.delete(key);
        nearby.set(key, cached);
        return cached;
      }
      if (nearby.size >= 8) {
        const oldest = nearby.keys().next();
        if (!oldest.done) nearby.delete(oldest.value);
      }
      const request = invoke<Message[]>("thread", { account, id });
      nearby.set(key, request);
      request.catch(() => {
        if (nearby.get(key) === request) nearby.delete(key);
      });
      return request;
    },

    /**
     * Whether the open conversation's emails differ from what's on screen: one added or removed, or a draft that has
     * been sent (same count, different email). Checked after each refresh, so the reader catches up without a reload.
     * `ignoreDrafts` while a reply to it is being written: Gmail gives a draft a new id on every save.
     */
    async openChanged(ignoreDrafts = false) {
      const id = mail.selected;
      const t = mail.byKey(id);
      if (!id || !t) return false;
      const key = (list: Message[]) =>
        list
          .filter((m) => !(ignoreDrafts && m.draft))
          .map((m) => `${m.id}${m.draft ? "*" : ""}`)
          .join(" ");
      try {
        const fresh = await mail.loadMessages(t.account, t.id);
        return mail.selected === id && key(fresh) !== key(mail.messages);
      } catch {
        return false;
      }
    },

    prefetchAround(id: string) {
      const i = mail.threads.findIndex((t) => rowKey(t) === id);
      if (i < 0 || mail.inMailbox("SCHEDULED")) return;
      for (const t of [mail.threads[i + 1], mail.threads[i - 1]])
        if (t) mail.loadMessages(t.account, t.id).catch(() => {});
    },

    /**
     * Selects a thread and loads its messages. `show` runs once they're in `messages`, before neighbours are prefetched
     * and the thread is marked read. False when another thread was opened meanwhile; throws if loading failed.
     */
    async openThread(id: string, show: (messages: Message[]) => void = () => {}) {
      const thread = mail.byKey(id);
      if (!thread || mail.inMailbox("SCHEDULED")) return false;
      if (mail.selected !== id) mail.messages = [];
      mail.selected = id;
      emit({ type: "threads" });
      // Into a local first: if the user opened another email meanwhile, this late answer must not replace `messages`,
      // which Reply and Forward read.
      let loaded: Message[];
      try {
        loaded = await mail.loadMessages(thread.account, thread.id);
      } catch (e) {
        if (mail.selected === id) throw e;
        return false;
      }
      if (mail.selected !== id) return false;
      mail.messages = loaded;
      show(loaded);
      mail.prefetchAround(id);
      if (thread.unread && settings.general.markReadOnOpen) {
        mail.keptUnread.add(id);
        void mail.modify(thread, [], ["UNREAD"]);
      }
      return true;
    },

    closeThread() {
      mail.selected = null;
      mail.messages = [];
    },

    // Takes the thread itself, not its id: archive/trash drop it from `threads` first, and looking it up again
    // would fall back to the default account and change the wrong mailbox.
    async modify(t: Thread, add: string[], remove: string[], trash = false) {
      changeLocally(t, add, remove);
      emit({ type: "threads" });
      try {
        await invoke("modify", { account: t.account, id: t.id, add, remove, trash });
      } catch (e) {
        emit({ type: "error", message: `Couldn't update message: ${e}` });
      }
    },

    undoable(t: Thread, add: string[], remove: string[], trash = false) {
      return mail.undoableAll([t], add, remove, trash);
    },

    undoableAll(list: Thread[], add: string[], remove: string[], trash = false) {
      // Only labels the thread has are removed, so Undo after deleting from Sent doesn't put it in the Inbox.
      const changes = list.map((t) => ({ t, add, remove: remove.filter((l) => t.labels.split(" ").includes(l)) }));
      return mail.undoableChanges(changes, trash);
    },

    /** Changes that differ per thread (a move into a label whose id differs by account), undone together. */
    undoableChanges(changes: Change[], trash = false, restoreRows = true) {
      undoStack.push({
        view: restoreRows ? viewKey() : null,
        changes: changes.map(({ t, add, remove }) => {
          const labels = t.labels.split(" ");
          return { t, add: add.filter((l) => !labels.includes(l)), remove: remove.filter((l) => labels.includes(l)) };
        }),
      });
      if (undoStack.length > 50) undoStack.shift();
      return mail.applyChanges(changes, trash);
    },

    /** Reverts the last undoable action; null when there's nothing to undo. */
    undo() {
      const last = undoStack.pop();
      if (!last) return null;
      // The rows come back at once, and in search results too, which a refresh doesn't reload.
      const sameView = last.view === viewKey();
      if (sameView) {
        const shown = new Set(mail.threads.map(rowKey));
        const missing = last.changes.map((u) => u.t).filter((t) => !shown.has(rowKey(t)));
        if (missing.length)
          mail.threads = mail.sortForInbox([...mail.threads, ...missing].sort((a, b) => b.date - a.date));
      }
      const undone = mail.applyChanges(
        last.changes
          .filter((u) => u.add.length || u.remove.length)
          .map((u) => ({ t: u.t, add: u.remove, remove: u.add })),
      );
      // Elsewhere, a refresh leaves search results alone, so run the query on screen again.
      if (!sameView && mail.search) void undone.then(() => mail.loadThreads()).catch(() => {});
      return undone;
    },

    /** Label changes for several threads: one `modify_many` (Gmail's batch call) per account and change. */
    applyChanges(changes: Change[], trash = false) {
      const groups = new Map<string, Change[]>();
      for (const c of changes) {
        const key = JSON.stringify([c.t.account, c.add, c.remove]);
        const group = groups.get(key);
        if (group) group.push(c);
        else groups.set(key, [c]);
      }
      return Promise.all(
        [...groups.values()].map(async (group) => {
          const [{ t, add, remove }] = group;
          if (group.length === 1) return mail.modify(t, add, remove, trash);
          group.forEach((c) => changeLocally(c.t, add, remove));
          emit({ type: "threads" });
          try {
            await invoke("modify_many", { account: t.account, ids: group.map((c) => c.t.id), add, remove, trash });
          } catch (e) {
            emit({ type: "error", message: `Couldn't update ${group.length} emails: ${e}` });
          }
        }),
      );
    },

    /** Delete inside Trash: gone for good in Gmail too. The UI asks first and takes the threads off its list. */
    async deleteForever(list: Thread[]) {
      const byAccount = new Map<string, string[]>();
      for (const t of list) {
        const ids = byAccount.get(t.account);
        if (ids) ids.push(t.id);
        else byAccount.set(t.account, [t.id]);
      }
      const keys = list.map(rowKey);
      keys.forEach((k) => deleting.add(k));
      const results = await Promise.allSettled(
        [...byAccount].map(([account, ids]) => invoke("delete_forever", { account, ids })),
      );
      keys.forEach((k) => deleting.delete(k));
      const failures = results.filter((result) => result.status === "rejected");
      if (!failures.length) return true;
      mail.refresh();
      for (const failure of failures) emit({ type: "error", message: String(failure.reason) });
      return false;
    },

    async emptyMailbox(id: string) {
      emptying.add(id);
      if (mail.mailbox === id && !mail.search) {
        mail.threads = [];
        emit({ type: "threads" });
      }
      try {
        await invoke("empty_mailbox", { label: id, accounts: mail.scope });
      } finally {
        emptying.delete(id);
        mail.refresh();
      }
    },

    /** Shows some accounts (null: all of them); keeps the current mailbox when it exists there. */
    setScope(list: string[] | null) {
      mail.scope = list && list.length < mail.accounts.length ? mail.accounts.filter((a) => list.includes(a)) : null;
      // Label ids belong to one account and merged ones to several, so a label mailbox falls back to the Inbox.
      if (mail.mailbox && !SYSTEM.some(([id]) => id === mail.mailbox)) mail.mailbox = "INBOX";
    },

    openMailbox(id: string | null) {
      // Answers still on their way for the last list or search mustn't land in this one.
      mail.mailbox = id;
      mail.keptUnread.clear();
      mail.beginSearch(null);
      mail.refresh();
    },
  };

  async function searchAccounts(query: string, seq: number, accounts: string[]) {
    const errors: unknown[] = [];
    for (const account of accounts) coverage.get(account)!.pending = true;
    emit({ type: "threads" });
    const current = (account: string) => seq === loadSeq && mail.search === query && searchScope().includes(account);
    await Promise.all(
      accounts.map(async (account) => {
        if (!current(account)) return;
        const page = coverage.get(account)!;
        try {
          const { rows, next, local, oldest } = await invoke<SearchPage>("search_page", {
            query,
            account,
            cursor: page.next,
          });
          if (!current(account)) return;
          coverage.set(account, { next, local, oldest });
          const merged = new Map(mail.threads.map((t) => [rowKey(t), t]));
          for (const t of rows) merged.set(rowKey(t), t);
          mail.threads = [...merged.values()].sort((a, b) => b.date - a.date);
        } catch (e) {
          if (!current(account)) return;
          page.failed = true;
          errors.push(e);
        } finally {
          page.pending = false;
          if (current(account)) {
            emit({ type: "threads" });
            if (mail.searchStatus().busy) emit({ type: "searching", query });
          }
        }
      }),
    );
    if (seq === loadSeq && errors.length) throw errors[0];
  }

  void listen("mail-changed", () => mail.refresh());
  void listen<string>("sync-error", (e) => emit({ type: "sync-error", message: e.payload }));

  return mail;
}

/**
 * Moving threads into a mailbox: into `target`'s label (looked up per account, since ids differ; "ARCHIVE" is none)
 * and out of the folders they're in. Threads whose account lacks the label are left out.
 */
export function moveChanges(
  list: Thread[],
  target: string,
  labelId: (account: string) => string | undefined = () => target,
) {
  return list.flatMap((t): Change[] => {
    const id = target === "ARCHIVE" ? null : labelId(t.account);
    if (id === undefined) return [];
    const has = t.labels.split(" ");
    return [{ t, add: id ? [id] : [], remove: FOLDERS.filter((f) => f !== id && has.includes(f)) }];
  });
}

/**
 * A label for several threads at once: whether all, some or none of them have it (`labelId` finds it in each thread's
 * account), and the changes a tap makes: off for all when all have it, otherwise on for the ones without it.
 */
export function labelToggle(list: Thread[], labelId: (account: string) => string | undefined) {
  const own = list.flatMap((t) => {
    const id = labelId(t.account);
    return id ? [{ t, id, on: t.labels.split(" ").includes(id) }] : [];
  });
  const on = own.filter((x) => x.on).length;
  const state = !own.length || !on ? "none" : on === own.length ? "all" : "some";
  const changes: Change[] =
    state === "all"
      ? own.map(({ t, id }) => ({ t, add: [], remove: [id] }))
      : own.filter((x) => !x.on).map(({ t, id }) => ({ t, add: [id], remove: [] }));
  return { state, changes } as const;
}

/** A thread's label list after a change, so its chips and menus are right before the list reloads. */
export function relabel({ t, add, remove }: Change) {
  const has = new Set(t.labels.split(" ").filter(Boolean));
  remove.forEach((l) => has.delete(l));
  add.forEach((l) => has.add(l));
  t.labels = [...has].join(" ");
}

function changeLocally(t: Thread, add: string[], remove: string[]) {
  relabel({ t, add, remove });
  if (add.includes("UNREAD")) t.unread = true;
  if (remove.includes("UNREAD")) t.unread = false;
  if (add.includes("STARRED")) t.starred = true;
  if (remove.includes("STARRED")) t.starred = false;
}
