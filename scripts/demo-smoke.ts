import { getIdentifier } from "@tauri-apps/api/app";
import { invoke, isTauri } from "@tauri-apps/api/core";
import type { MailCore, Status } from "../src/core/mail";

export async function smoke(mail: MailCore, draw: () => void) {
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
    await click('[data-dropdown="notifications.toastSeconds"]');
    await click('.dropdown-menu [role=option][data-i="3"]');
    if (settings.notifications.toastSeconds !== 15) throw Error("toast duration");
    await click("[data-section=composer]");
    await click('[data-pick="composer.undoSendSeconds"][data-value="30"]');
    if (settings.composer.undoSendSeconds !== 30) throw Error("send delay");
    await click("#settings-close");
    await click("#threads [data-id=t21]");
    await click("#reader [data-rsvp=ACCEPTED]");
    await wait("#reader [data-rsvp=ACCEPTED][aria-pressed=true]");
    await click("#threads [data-id=t22]");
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
    await wait("#threads [data-id=t22]");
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
    const many = Array.from({ length: 1000 }, (_, i) => ({ ...rows[i % rows.length], id: "sample" + i }));
    mail.showResults("synthetic", many);
    draw();
    const list = await wait("#threads");
    if (list.querySelectorAll("li[data-id]").length !== many.length) throw Error("Incomplete mailbox redraw");
    const retained = list.querySelector('[data-id="sample0"]');
    const times: number[] = [];
    for (let i = 0; i < 5; i++) {
      const t = performance.now();
      draw();
      void list.offsetHeight;
      times.push(performance.now() - t);
    }
    times.sort((a, b) => a - b);

    if (list.querySelector('[data-id="sample0"]') !== retained) throw Error("Unchanged row was replaced");
    many[1].subject = "Updated fixture subject";
    draw();
    if (list.querySelector('[data-id="sample1"] .subject-text')?.textContent !== many[1].subject)
      throw Error("Changed row was not updated");
    mail.openMailbox("INBOX");
    import.meta.hot!.send("shift:smoke-result", { pass: true, rows: many.length, medianRedrawMs: times[2] });
  } catch (e) {
    import.meta.hot!.send("shift:smoke-result", { pass: false, error: String(e) });
  }
}
