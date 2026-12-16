import { expect, test } from "bun:test";
import { createComposer } from "./composer";
import { createMailCore, type Fields, type Invoke, type Message } from "./mail";

const first = "first@example.test";
const second = "second@example.test";

function mailbox(draft = false) {
  const message: Message = {
    id: "m1",
    subject: "Meeting",
    sender: "person@example.test",
    recipients: second,
    date: 1,
    cc: "",
    reply_to: "",
    message_id: "<ref@example.test>",
    refs: "",
    html: null,
    text: "Test message",
    attachments: [],
    invite: null,
    draft,
  };
  const calls: { cmd: string; args: Record<string, unknown> }[] = [];
  const invoke = (async (cmd: string, args: Record<string, unknown> = {}) => {
    calls.push({ cmd, args: structuredClone(args) });
    switch (cmd) {
      case "thread":
        return [{ ...message, recipients: args.account }];
      case "find_draft":
        return ["d1", message.id, ""];
      case "scheduled":
        return [];
      case "save_draft":
        return [args.draftId ?? "new-draft", "same"];
      case "attachment_data":
        throw new Error("Offline");
      case "modify":
      case "sync_now":
      case "delete_draft":
        return;
      default:
        throw new Error(cmd);
    }
  }) as Invoke;
  const mail = createMailCore(invoke, () => {});
  mail.setAccounts([first, second]);
  mail.threads = [first, second].map((account) => ({
    account,
    id: "same",
    subject: message.subject,
    sender: message.sender,
    snippet: "Example",
    date: 1,
    count: 1,
    unread: false,
    primary: true,
    starred: false,
    labels: draft ? "DRAFT" : "INBOX",
  }));
  let fields: Fields = {};
  const discarded: string[] = [];
  const composer = createComposer(
    mail,
    {
      show(value) {
        fields = { ...value };
      },
      read: () => ({ fields, text: fields.body ?? "", html: fields.body ?? "", written: 20 }),
      hide() {},
      status() {},
      error() {},
      files() {},
      discarded(key) {
        discarded.push(key);
      },
      quote: () => "",
      toast: () => ({ open: true, close() {}, setMessage() {} }),
      where: () => "in fixtures",
    },
    invoke,
  );
  const key = mail.rowKey(mail.threads[1]);
  const argsFor = (cmd: string) => calls.filter((call) => call.cmd === cmd).map((call) => call.args);
  return { mail, composer, key, message, argsFor, discarded };
}

test("reply, draft save and archive use the selected account when thread IDs match", async () => {
  const { mail, composer, key, argsFor } = mailbox();
  await mail.openThread(key);
  expect(mail.messages[0].recipients).toBe(second);
  await composer.reply("reply");
  expect(composer.state?.account).toBe(second);
  composer.touch();
  await composer.close();
  expect(argsFor("save_draft")).toMatchObject([{ account: second, draft: { thread_id: "same" } }]);
  await mail.undoable(mail.byKey(key)!, [], ["INBOX"]);
  expect(argsFor("modify")).toMatchObject([{ account: second, id: "same" }]);
  expect(mail.threads[0].labels).toBe("INBOX");
});

test("discard deletes the selected account's draft and reports its row key", async () => {
  const { composer, key, argsFor, discarded } = mailbox(true);
  expect(await composer.openDraft(key, () => {})).toBe(true);
  await composer.close(true);
  expect(argsFor("delete_draft")).toEqual([{ account: second, draftId: "d1" }]);
  expect(discarded).toEqual([key]);
});

test("changing From keeps the original draft intact when an attachment cannot load", async () => {
  const { composer, key, message, argsFor } = mailbox(true);
  message.attachments.push({ idx: 1, filename: "fixture.txt", size: 12, mime: "text/plain", content_id: null });
  expect(await composer.openDraft(key, () => {})).toBe(true);
  composer.setAccount(first);
  composer.touch();
  await composer.close();
  expect(argsFor("attachment_data")).toMatchObject([{ account: second }]);
  expect(composer.state?.account).toBe(first);
  for (const cmd of ["save_draft", "delete_draft", "send", "schedule_send"]) expect(argsFor(cmd)).toEqual([]);
});
