import { expect, test } from "bun:test";
import { createMailCore, type Label } from "./mail";
import { settings, accountSettings } from "../settings";

test("unified labels reuse account results and keep account-specific IDs and counts intact", async () => {
  const calls: string[][] = [];
  const accounts = ["one@example.org", "two@example.org", "excluded@example.org"];
  const core = createMailCore(
    async <T>(cmd: string, args?: Record<string, unknown>) => {
      expect(cmd).toBe("labels");
      const scope = args!.accounts as string[];
      calls.push(scope);
      const n = accounts.indexOf(scope[0]) + 1;
      const rows: Label[] = [
        { id: "INBOX", kind: "system", name: "Inbox", unread: n, color: null },
        { id: "L" + n, kind: "user", name: "Invoices", unread: n, color: n === 1 ? null : "#abcdef" },
      ];
      return rows as T;
    },
    () => {},
  );
  core.accounts = accounts;
  const original = settings.accounts;
  try {
    settings.accounts = { ...original, [accounts[2]]: { ...accountSettings(accounts[2]), unified: false } };
    await core.loadLabels();
    expect(calls).toEqual(accounts.map((a) => [a]));
    expect(core.labels.map((l) => [l.id, l.unread, l.color])).toEqual([
      ["INBOX", 3, null],
      ["name:Invoices", 3, "#abcdef"],
    ]);
    expect(core.accountLabels.get(accounts[0])![0]).toMatchObject({ id: "L1", unread: 1, color: null });
    expect(core.accountUnread.get(accounts[2])!.get("L3")).toBe(3);
    settings.accounts[accounts[1]] = { ...accountSettings(accounts[1]), unified: false };
    await core.loadLabels();
    expect(core.userLabels[0].id).toBe("L1");
    core.scope = [accounts[2]];
    await core.loadLabels();
    expect(core.userLabels[0].id).toBe("L3");
    core.scope = accounts.slice(1);
    await core.loadLabels();
    expect(core.userLabels[0]).toMatchObject({ id: "name:Invoices", unread: 5 });
    expect(calls.length).toBe(12);
  } finally {
    settings.accounts = original;
  }
});
