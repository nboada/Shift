import { getIdentifier } from "@tauri-apps/api/app";
import { invoke, isTauri } from "@tauri-apps/api/core";
import type { Composer } from "../src/core/composer";
import type { MailCore, Status, Thread } from "../src/core/mail";

export async function smoke(mail: MailCore, compose: Composer, draw: (size: number) => void) {
  if (!isTauri() || (await getIdentifier()) !== "au.com.talkk.shift.smoketest") return;
  try {
    const { accounts } = await invoke<Status>("status");
    if (accounts.length !== 2 || !accounts.every((a) => ["you@example.com", "alex@northwind.example"].includes(a)))
      throw Error("Expected only the fixture accounts");
    if (await invoke("has_ai_key", { provider: "anthropic" })) throw Error("Demo keychain isolation");
    const setupBlocked = await invoke("guess_imap", { email: "fixture@example.com" }).then(
      () => false,
      (e) => String(e).includes("demo"),
    );
    if (!setupBlocked) throw Error("Demo account isolation");
    const sleep = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));
    const wait = async <T extends HTMLElement = HTMLElement>(selector: string) => {
      for (let i = 0; i < 80; i++) {
        const el = document.querySelector<T>(selector);
        if (el) return el;
        await sleep(50);
      }
      throw Error("Demo missing " + selector);
    };
    const click = async (selector: string) => (await wait(selector)).click();
    await wait("#threads li[data-id]");
    document.querySelector<HTMLElement>("#onboarding [data-cmd=skip]")?.click();
    await click("#threads li[data-id]");
    await wait("#reader .message");
    await click("button[data-action=reply]");
    await wait("#composer[open]");
    await click("#compose-close");
    const original = mail.messages.at(-1);
    if (!original) throw Error("Missing fixture message");
    await compose.write({ to: "fixture@example.com", subject: "Attachment check" });
    await wait("#composer[open]");
    await compose.attachFrom(
      {
        ...original,
        id: "missing-fixture",
        attachments: [{ idx: 0, filename: "sample.txt", mime: "text/plain", size: 3, content_id: null }],
      },
      accounts[0],
    );
    await wait('#composer [data-missing="0"] .attachment-open');
    if (await compose.save()) throw Error("Saved a draft with a missing file");
    await compose.send();
    if (!compose.state?.missing.length || !document.querySelector("#compose-error")?.textContent?.includes("Retry"))
      throw Error("Missing file did not block sending");
    await click('#composer [data-missing="0"] .attachment-remove');
    if (compose.state.missing.length) throw Error("Could not remove missing file");
    await compose.close(true);
    await click("#compose-btn");
    await wait("#composer[open]");
    await click("#compose-close");
    const row = await wait("#threads li[data-id]");
    await click("button[data-action=archive]");
    await click(".toast-action");
    await wait('#threads li[data-id="' + CSS.escape(row.dataset.id!) + '"]');
    await click("#settings-btn");
    await wait("#settings[open]");
    for (const b of document.querySelectorAll<HTMLElement>(".settings-nav [data-section]")) {
      b.click();
      if (!document.querySelector("#settings-panel")?.textContent?.trim()) throw Error("Empty " + b.dataset.section);
    }
    await click("#settings-close");
    const { settings } = await import("../src/settings");
    await click("#settings-btn");
    await click("[data-section=notifications]");
    await click('[data-pick="notifications.toastDuration"][data-value="15"]');
    if (settings.notifications.toastDuration !== 15) throw Error("toast duration");
    await click("[data-section=composer]");
    await click('[data-pick="composer.undoSendSeconds"][data-value="30"]');
    if (settings.composer.undoSendSeconds !== 30) throw Error("send delay");
    await click("#settings-close");
    const selector = (thread: Pick<Thread, "account" | "id">) => `li[data-id="${CSS.escape(mail.rowKey(thread))}"]`;
    const fixture = (id: string) => "#threads " + selector({ account: "you@example.com", id });
    await click(fixture("t21"));
    await click("#reader [data-rsvp=ACCEPTED]");
    await wait("#reader [data-rsvp=ACCEPTED][aria-pressed=true]");
    await click(fixture("t22"));
    await wait('#reader [data-code="482913"]');
    await click("#settings-btn");
    await click("[data-section=general]");
    await click('[data-dropdown="general.afterRemove"]');
    await click('.dropdown-menu [role=option][data-i="2"]');
    if (settings.general.afterRemove !== "list") throw Error("after archiving");
    await click("#settings-close");
    await click("button[data-action=archive]");
    await wait("#app[data-view=list]");
    await click(".toast-action");
    await wait(fixture("t22"));
    await click("#settings-btn");
    await click("[data-section=appearance]");
    const avatars = await wait<HTMLInputElement>('[data-path="appearance.showAvatars"]');
    if (avatars.checked) avatars.click();
    await wait('[data-path="appearance.senderLogos"]:disabled');
    await click('[data-path="appearance.showAvatars"]');
    await wait('[data-path="appearance.senderLogos"]:not(:disabled)');
    await click("#settings-close");
    const rows = mail.threads;
    if (!rows.length) throw Error("empty inbox");
    const list = await wait("#threads");
    const invite = rows.find((t) => t.id === "t21");
    const other = rows.find((t) => t.account !== invite?.account);
    if (!invite || !other) throw Error("Missing two-account fixtures");
    mail.closeThread();
    mail.mailbox = "SCHEDULED";
    mail.showResults("planning", [
      { ...other, id: invite.id },
      { ...invite, unread: false },
    ]);
    await click("#threads " + selector(invite));
    await wait("#reader [data-rsvp=ACCEPTED]");
    const selected = list.querySelectorAll('li[aria-selected="true"]');
    if (selected.length !== 1 || !selected[0].matches(selector(invite)) || mail.selected !== mail.rowKey(invite))
      throw Error("Scheduled search selected the wrong account");
    mail.closeThread();
    mail.mailbox = "INBOX";
    const medianRedrawMs: Record<number, number> = {};
    for (const size of [80, 1000, 5000]) {
      const many = Array.from({ length: size }, (_, i) => ({ ...rows[i % rows.length], id: "sample" + i }));
      mail.showResults("synthetic" + size, many);
      draw(size);
      void list.offsetHeight;
      if (list.querySelectorAll("li[data-id]").length !== size) throw Error("Incomplete mailbox redraw at " + size);
      const retained = list.querySelector(selector(many[0]));
      const times: number[] = [];
      for (let i = 0; i < 11; i++) {
        const start = performance.now();
        draw(size);
        void list.offsetHeight;
        times.push(performance.now() - start);
      }
      medianRedrawMs[size] = times.sort((a, b) => a - b)[5];
      if (!retained || list.querySelector(selector(many[0])) !== retained) throw Error("Unchanged row was replaced");
      many[1].subject = "Updated fixture subject";
      draw(size);
      if (list.querySelector(selector(many[1]) + " .subject-text")?.textContent !== many[1].subject)
        throw Error("Changed row was not updated");
    }
    mail.openMailbox("INBOX");
    import.meta.hot!.send("shift:smoke-result", { pass: true, medianRedrawMs });
  } catch (e) {
    import.meta.hot!.send("shift:smoke-result", { pass: false, error: String(e) });
  }
}
