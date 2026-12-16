// The open email, kept in IndexedDB until the server has it, so a crash or quit doesn't lose it (files included).
import type { Fields } from "./mail";
import type { ComposeOptions } from "./composer";

export type Recovery = {
  recovery: string;
  account: string;
  fields: Fields;
  options: ComposeOptions;
  sending?: boolean;
  /** The copy still in the account the email was moved from. */
  previous?: { account: string; draftId: string };
};

export type RecoveryStore = {
  all(): Promise<Recovery[]>;
  put(record: Recovery): Promise<unknown>;
  delete(id: string): Promise<unknown>;
};

export function recoveryStore(): RecoveryStore | null {
  if (typeof indexedDB === "undefined") return null;
  const run = <T>(mode: IDBTransactionMode, op: (store: IDBObjectStore) => IDBRequest<T>) =>
    new Promise<T>((resolve, reject) => {
      const open = indexedDB.open("shift-recovery", 1);
      open.onupgradeneeded = () => void open.result.createObjectStore("drafts", { keyPath: "recovery" });
      open.onerror = () => reject(open.error);
      open.onsuccess = () => {
        const tx = open.result.transaction("drafts", mode);
        const request = op(tx.objectStore("drafts"));
        tx.oncomplete = () => (open.result.close(), resolve(request.result));
        tx.onabort = () => (open.result.close(), reject(tx.error));
      };
    });
  return {
    all: () => run<Recovery[]>("readonly", (s) => s.getAll()),
    put: (record) => run("readwrite", (s) => s.put(record)),
    delete: (id) => run("readwrite", (s) => s.delete(id)),
  };
}
