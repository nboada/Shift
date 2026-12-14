import { renderQuote } from "./email-view";
import { iconClass, iconHtml } from "./icons";
import { DEVICE, IS_IOS } from "./platform";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { getVersion } from "@tauri-apps/api/app";
import { checkForUpdate } from "./updates";
import { openUrl } from "@tauri-apps/plugin-opener";
import { ask } from "./dialog";
import { toast } from "./toast";
import { ACTIONS, comboOf, formatCombo, keysFor } from "./keys";
import {
  DEFAULT_WRITING_RULES,
  ACCOUNT_COLORS,
  AI_PROVIDERS,
  DEFAULTS,
  ZOOM_STEPS,
  accountSettings,
  getSetting,
  setAccountSetting,
  setSetting,
  settings,
  signatureFor,
} from "./settings";

/** Most used first, related options together, and AI (keys, mail sent to a provider) last. */
export const SETTINGS_SECTIONS: [string, string, string][] = [
  ["general", "General", "gear-six"],
  ["accounts", "Accounts", "user-circle"],
  ["inbox", "Inbox", "tray"],
  ["composer", "Composer", "pencil-simple-line"],
  ["notifications", "Notifications", "bell"],
  ["appearance", "Appearance", "palette"],
  ["accessibility", "Accessibility", "text-aa"],
  ["shortcuts", "Keyboard shortcuts", "keyboard"],
  ["swipes", "Swipes", "hand-swipe-left"],
  ["ai", "AI", "message-ai"],
];

const SWIPE_ACTIONS: [string, string][] = [
  ["none", "Nothing"],
  ["archive", "Archive"],
  ["trash", "Delete"],
  ["unread", "Mark read / unread"],
  ["star", "Pin / unpin"],
  ["spam", "Spam"],
];

const esc = (s: string) =>
  s.replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" })[c]!);

type Ctx = {
  accounts: () => string[];
  isImap: (email: string) => boolean;
  onAddAccount: () => Promise<void>;
  onAddImap: () => Promise<void>;
  onSignOut: (email: string) => void;
};
let ctx: Ctx;

type CloudStatus = {
  enabled: boolean;
  available: boolean;
  lastSync: number | null;
  error: string | null;
  waiting: string[];
};
/** Null until the backend answers, and for good where it refuses (the demo): the iCloud group then stays hidden. */
let cloud: CloudStatus | null = null;

function cloudLine(c: CloudStatus) {
  const lines = c.waiting.map((e) => `Waiting for the sign-in for ${esc(e)} from iCloud`);
  if (c.error) lines.unshift(esc(c.error));
  else if (c.lastSync) {
    const mins = Math.round((c.lastSync - Date.now()) / 60000);
    const when =
      Math.abs(mins) < 1
        ? "just now"
        : new Intl.RelativeTimeFormat("en", { numeric: "auto" }).format(
            ...((Math.abs(mins) < 60
              ? [mins, "minute"]
              : Math.abs(mins) < 1440
                ? [Math.round(mins / 60), "hour"]
                : [Math.round(mins / 1440), "day"]) as [number, Intl.RelativeTimeFormatUnit]),
          );
    lines.unshift(`Last synced ${when}`);
  }
  return lines.join("<br>");
}

async function refreshCloud() {
  const before = cloud === null;
  cloud = await invoke<CloudStatus>("cloud_status").catch(() => null);
  if (before && cloud && current === "general" && settingsOpen()) return show("general");
  const line = document.getElementById("icloud-status");
  if (line && cloud) line.innerHTML = cloudLine(cloud);
  const box = document.getElementById("icloud-sync") as HTMLInputElement | null;
  if (box && cloud) box.checked = cloud.enabled;
}

async function setCloud(box: HTMLInputElement) {
  const enabled = box.checked;
  if (
    enabled &&
    !(await ask({
      title: "Sync with iCloud?",
      message:
        "Your accounts, sign-ins, settings, signatures and shortcuts will sync through iCloud to every Mac signed into your Apple ID. Mail isn't synced: each Mac downloads it. Zoom and text sizes stay on each Mac.",
      confirm: "Turn on",
    }))
  ) {
    box.checked = false;
    return;
  }
  try {
    cloud = await invoke<CloudStatus>("set_cloud_sync", { enabled });
  } catch (err) {
    box.checked = !enabled;
    toast(String(err), { kind: "error" });
  }
  void refreshCloud();
}
let current = "general";
let accountOpen: string | null = null;
const root = () => document.getElementById("settings") as HTMLDialogElement;
const panel = () => document.getElementById("settings-panel")!;

// ---- control builders: each control carries its settings path; one listener saves them all ----

/** Options per dropdown path, kept from the last render so the popup can list them. */
const dropdownOptions = new Map<string, [string | number, string][]>();

/** Shift-styled dropdown: a button showing the current choice that opens a menu (see openDropdown). */
/** Text size steps for the sidebar and the message list, in % of the default. */
const TEXT_SIZES: [number, string][] = [
  [90, "Small"],
  [100, "Default"],
  [110, "Large"],
  [120, "Larger"],
];

function select(path: string, options: [string | number, string][], disabled = false) {
  dropdownOptions.set(path, options);
  const value = String(getSetting(path));
  const label = options.find(([v]) => String(v) === value)?.[1] ?? value;
  return `<button type="button" class="dropdown" data-dropdown="${path}" aria-haspopup="listbox" aria-expanded="false" ${disabled ? "disabled" : ""}>
    <span>${esc(label)}</span><i class="ti ti-selector"></i></button>`;
}

const popup = document.createElement("div");
popup.className = "menu dropdown-menu";
popup.setAttribute("role", "listbox");
// A popover in the Settings dialog: Settings is modal (top layer), so a list anywhere else would open behind it.
popup.setAttribute("popover", "manual");
popup.hidden = true;
document.body.append(popup);
let popupFor: HTMLButtonElement | null = null;

function closeDropdown(refocus = false) {
  if (popup.hidden) return;
  popup.hidden = true;
  if (popup.matches(":popover-open")) popup.hidePopover();
  popupFor?.setAttribute("aria-expanded", "false");
  if (refocus) popupFor?.focus();
  popupFor = null;
}

function openDropdown(button: HTMLButtonElement, pick: (value: string | number) => void) {
  if (popupFor === button) return closeDropdown();
  closeDropdown();
  const path = button.dataset.dropdown!;
  const options = dropdownOptions.get(path) ?? [];
  const value = String(getSetting(path));
  popup.innerHTML = options
    .map(
      ([v, label], i) => `<button type="button" role="option" data-i="${i}" aria-selected="${String(v) === value}">
      <i class="ti ti-check"></i><span>${esc(label)}</span></button>`,
    )
    .join("");
  popup.onclick = (e) => {
    const b = (e.target as Element).closest<HTMLElement>("[data-i]");
    if (!b) return;
    const v = options[Number(b.dataset.i)][0];
    closeDropdown(true);
    pick(v);
  };
  const r = button.getBoundingClientRect();
  const host = button.closest("dialog") ?? document.body;
  if (popup.parentElement !== host) host.append(popup);
  popup.hidden = false;
  popup.showPopover();
  popup.style.minWidth = `${r.width}px`;
  popup.style.left = `${Math.max(8, Math.min(r.right - popup.offsetWidth, window.innerWidth - popup.offsetWidth - 8))}px`;
  const below = r.bottom + 6 + popup.offsetHeight < window.innerHeight;
  popup.style.top = `${below ? r.bottom + 6 : r.top - 6 - popup.offsetHeight}px`;
  button.setAttribute("aria-expanded", "true");
  popupFor = button;
  (popup.querySelector<HTMLElement>('[aria-selected="true"]') ?? popup.querySelector<HTMLElement>("button"))?.focus();
}

popup.addEventListener("keydown", (e) => {
  const items = [...popup.querySelectorAll<HTMLButtonElement>("button")];
  const i = items.indexOf(document.activeElement as HTMLButtonElement);
  if (e.key === "ArrowDown" || e.key === "ArrowUp") {
    e.preventDefault();
    items[(i + (e.key === "ArrowDown" ? 1 : items.length - 1)) % items.length]?.focus();
  } else if (e.key === "Escape" || e.key === "Tab") {
    e.preventDefault();
    e.stopPropagation(); // don't also close Settings
    closeDropdown(true);
  }
});
document.addEventListener("pointerdown", (e) => {
  if (!popup.hidden && !popup.contains(e.target as Node) && !popupFor?.contains(e.target as Node)) closeDropdown();
});

/** Segmented control for short option lists: every choice visible, one click to pick. */
function segmented(
  path: string,
  options: [string | number, string, string?][],
  disabled = false,
  pick = `data-pick="${path}"`,
  value = String(getSetting(path)),
) {
  const numeric = typeof getSetting(path) === "number";
  // Buttons with role="radio" rather than hidden radio inputs: every click (mouse, keyboard, assistive tech) reaches us.
  return `<div class="segmented" role="radiogroup"><span class="seg-thumb" aria-hidden="true"></span>${options
    .map(([v, label, icon]) => {
      const on = String(v) === value;
      return `<button type="button" role="radio" aria-checked="${on}" class="${on ? "on" : ""}" ${pick} data-value="${esc(String(v))}" ${numeric ? 'data-number="1"' : ""} ${disabled ? "disabled" : ""}>${icon ? `<i class="${iconClass(icon)}"></i>` : ""}<span>${esc(label)}</span></button>`;
    })
    .join("")}</div>`;
}

/** Moves each segmented control's sliding highlight under its selected option. */
function placeThumbs() {
  panel()
    .querySelectorAll<HTMLElement>(".segmented")
    .forEach((seg) => {
      const on = seg.querySelector<HTMLElement>("button.on");
      if (!on) return;
      seg.style.setProperty("--thumb-x", `${on.offsetLeft}px`);
      seg.style.setProperty("--thumb-w", `${on.offsetWidth}px`);
      // Only animate after the first placement, so opening a section doesn't slide in from the edge.
      requestAnimationFrame(() => seg.classList.add("ready"));
    });
}

function toggle(path: string, disabled = false) {
  return `<input type="checkbox" class="switch" role="switch" data-path="${path}" ${getSetting(path) ? "checked" : ""} ${disabled ? "disabled" : ""} />`;
}

let rowIds = 0;
/**
 * A setting: its title and description, and the control. The control's first input or select is named by
 * the title and described by the description, so VoiceOver reads "Open Shift at login, switch" rather than "switch".
 */
function row(title: string, control: string, desc = "") {
  const id = `set-${++rowIds}`;
  // Inputs only: buttons (dropdowns, segmented options) already say what they are, and this would replace that.
  const named = control.replace(
    /<(input|select|textarea)\b(?![^>]*aria-label)/,
    `<$1 aria-labelledby="${id}"${desc ? ` aria-describedby="${id}-d"` : ""}`,
  );
  return `<div class="setting-row"><div class="setting-text"><strong id="${id}">${title}</strong>${desc ? `<span id="${id}-d">${desc}</span>` : ""}</div><div class="setting-control">${named}</div></div>`;
}

const group = (title: string, rows: string) =>
  `<section class="setting-group">${title ? `<h3>${title}</h3>` : ""}${rows}</section>`;
// ---- sections ----

let sortedJustNow = false;
/** Drag an account row to reorder the accounts, like the sidebar's mailboxes: the row lifts and follows the pointer,
 * the others slide out of its way, and the order saves to `accountOrder` on release. A mouse drags the whole row;
 * on a touch screen only the grip does, so the list still scrolls. */
function sortAccounts(e: PointerEvent) {
  const item = (e.target as Element).closest<HTMLElement>(".account-row");
  if (!item || e.button !== 0) return;
  if (e.pointerType !== "mouse" && !(e.target as Element).closest(".account-grip")) return;
  const rows = [...item.parentElement!.querySelectorAll<HTMLElement>(".account-row")];
  if (rows.length < 2) return;
  const tops = rows.map((r) => r.getBoundingClientRect().top);
  const pitch = tops[1] - tops[0];
  const from = rows.indexOf(item);
  let to = from;
  let dragging = false;
  const move = (ev: PointerEvent) => {
    const dy = ev.clientY - e.clientY;
    if (!dragging) {
      if (Math.abs(dy) < 4) return;
      dragging = true;
      item.classList.add("lifted");
      item.parentElement!.classList.add("sorting");
    }
    const y = Math.max(tops[0] - tops[from], Math.min(tops.at(-1)! - tops[from], dy));
    item.style.transform = `translateY(${y}px)`;
    to = Math.max(0, Math.min(rows.length - 1, from + Math.round(y / pitch)));
    rows.forEach((r, i) => {
      if (r === item) return;
      const shift = i > from && i <= to ? -pitch : i < from && i >= to ? pitch : 0;
      r.style.transform = shift ? `translateY(${shift}px)` : "";
    });
  };
  const up = () => {
    removeEventListener("pointermove", move);
    removeEventListener("pointerup", up);
    removeEventListener("pointercancel", up);
    if (!dragging) return;
    // The release would otherwise click the row and open that account.
    sortedJustNow = true;
    setTimeout(() => (sortedJustNow = false));
    rows.forEach((r) => (r.style.transform = ""));
    item.classList.remove("lifted");
    item.parentElement!.classList.remove("sorting");
    if (to === from) return;
    if (to > from) rows[to].after(item);
    else rows[to].before(item);
    const order = [...item.parentElement!.querySelectorAll<HTMLElement>(".account-row")].map((r) => r.dataset.email!);
    // Accounts signed out since keep their place, in case they come back.
    setSetting("accountOrder", [...order, ...settings.accountOrder.filter((a) => !order.includes(a))]);
  };
  addEventListener("pointermove", move);
  addEventListener("pointerup", up);
  addEventListener("pointercancel", up);
}

/** The signature editor shared by Composer (the default) and each account; `bind` names the setting a field writes to. */
const signatureFields = (
  sig: { mode: string; text: string; html: string },
  bind: (field: "text" | "html") => string,
) =>
  sig.mode === "html"
    ? `<textarea class="code" ${bind("html")} rows="7" spellcheck="false" placeholder="<p><strong>Your Name</strong><br>Company · +61 …</p>">${esc(sig.html)}</textarea>
       <div class="sig-preview"><span>Preview</span><iframe id="sig-preview" sandbox="allow-same-origin" title="Signature preview"></iframe></div>`
    : sig.mode === "text"
      ? `<textarea ${bind("text")} rows="4" placeholder="Your name, role, phone…">${esc(sig.text)}</textarea>`
      : "";

/** What goes inside an account's round avatar: its picture, or the first letter of `label`. */
export function accountFace(email: string, label: string) {
  const { avatar } = accountSettings(email);
  return avatar ? `<img src="${esc(avatar)}" alt="" />` : esc(label.trim().charAt(0).toUpperCase() || "?");
}

/** The picture squared off (centre crop) and shrunk to 96 px, small enough to keep in settings and sync via iCloud. */
async function avatarFromFile(file: File) {
  const img = await createImageBitmap(file);
  const side = Math.min(img.width, img.height);
  const canvas = Object.assign(document.createElement("canvas"), { width: 96, height: 96 });
  canvas.getContext("2d")!.drawImage(img, (img.width - side) / 2, (img.height - side) / 2, side, side, 0, 0, 96, 96);
  img.close();
  return canvas.toDataURL("image/png");
}

function accountDetail(email: string) {
  const a = accountSettings(email);
  const link = (icon: string, label: string, where: string, target?: string) =>
    `<button class="more-link" ${target ? `data-cmd="goto" data-target="${target}"` : "disabled"}><i class="${iconClass(icon)}"></i><span>${label}</span>${
      target ? `<em>in ${where}</em><i class="ti ti-chevron-right"></i>` : `<em>${where}</em>`
    }</button>`;
  return (
    `<button class="back-link" data-cmd="close-account"><i class="ti ti-arrow-left"></i>All accounts</button>
    <h3 class="account-heading">${esc(email)}</h3>` +
    group(
      "",
      row(
        "Sender's name",
        `<input type="text" data-account-key="name" value="${esc(a.name)}" placeholder="Your name" />`,
        "Your name shown to recipients.",
      ) +
        row(
          "Account title",
          `<input type="text" data-account-key="title" value="${esc(a.title)}" placeholder="e.g. Work" />`,
          "Only you see it, in the sidebar.",
        ) +
        row(
          "Picture",
          `<span class="account-avatar acct-${a.color}">${accountFace(email, a.title || email)}</span>
          <button class="secondary" data-cmd="pick-avatar">Choose…</button>${
            a.avatar ? `<button class="secondary" data-cmd="remove-avatar">Remove</button>` : ""
          }`,
          "Shown instead of the initial.",
        ) +
        row(
          "Colour",
          `<div class="swatches" role="radiogroup">${ACCOUNT_COLORS.map(
            (c) =>
              `<button type="button" role="radio" class="swatch acct-${c}" aria-label="${c}" aria-checked="${c === a.color}" data-pick-account="color" data-value="${c}"></button>`,
          ).join("")}</div>`,
          "Marks this account in the sidebar.",
        ) +
        row(
          "Show in unified inbox",
          `<input type="checkbox" class="switch" role="switch" data-account-key="unified" ${a.unified ? "checked" : ""} />`,
          "Include this account in “All accounts”.",
        ),
    ) +
    group(
      "Signature",
      row(
        "Signature",
        segmented(
          "",
          [
            ["default", "Same as default"],
            ["text", "Plain text"],
            ["html", "HTML"],
          ],
          false,
          'data-pick-account="signature"',
          a.signature?.mode ?? "default",
        ),
        "Added to emails sent from this account.",
      ) + (a.signature ? signatureFields(a.signature, (f) => `data-account-sig="${f}"`) : ""),
    ) +
    `<h3 class="group-title">More</h3>` +
    group(
      "",
      link("signature", "Default signature", "Composer", "composer") +
        link("bell", "Notifications", "Notifications", "notifications") +
        link("at", "Aliases", "Coming soon") +
        link("folder", "Folders", "Coming soon") +
        link("app-store-logo", "App icon badge", "Coming soon"),
    ) +
    `<div class="account-actions"><button class="quiet-danger" data-cmd="signout"><i class="ti ti-logout"></i><span>Sign out</span></button></div>`
  );
}

const render: Record<string, () => string> = {
  accounts: () => {
    if (accountOpen) return accountDetail(accountOpen);
    const sortable = ctx.accounts().length > 1;
    const rows = ctx.accounts().map((email) => {
      const a = accountSettings(email);
      return `<button class="account-row" data-cmd="open-account" data-email="${esc(email)}">
        ${sortable ? `<i class="ti ti-grip-vertical account-grip" data-tip="Drag to reorder" aria-hidden="true"></i>` : ""}<span class="account-avatar acct-${a.color}">${accountFace(email, a.title || email)}</span>
        <span class="setting-text"><strong>${esc(a.title || email)}</strong><span>${a.title ? `${esc(email)} · ` : ""}${ctx.isImap(email) ? "IMAP" : "Gmail"}</span></span>
        <i class="ti ti-chevron-right"></i>
      </button>`;
    });
    return (
      `<section class="setting-group account-list">${rows.join("")}</section>` +
      (sortable ? `<p class="hint">Drag accounts to change their order here and in the sidebar.</p>` : "") +
      group(
        "",
        row(
          "Add a Google account",
          `<button class="secondary" data-cmd="add-account"><i class="ti ti-plus"></i> Add account</button>`,
          `Sign in with Google. Mail is stored on this ${DEVICE}.`,
        ) +
          row(
            "Add another email account",
            `<button class="secondary" data-cmd="add-imap"><i class="ti ti-plus"></i> Add account</button>`,
            "iCloud, Fastmail, Yahoo or your own domain, with its email address and password.",
          ),
      )
    );
  },

  ai: () => {
    const p = AI_PROVIDERS.find((x) => x.id === settings.ai.provider) ?? AI_PROVIDERS[0];
    const custom = !p.models.length || settings.ai.model === "custom";
    const models: [string, string][] = [...p.models.map((m): [string, string] => [m, m]), ["custom", "Custom model…"]];
    const perTask = tasksOpen || AI_TASKS.some(([t]) => settings.ai.tasks[t].provider);
    return (
      `<p class="section-lede">Write, reply and sort mail with your own AI account. Shift sends the provider only what a feature needs, straight from this ${DEVICE}.</p>` +
      group(
        "",
        row(
          "Provider",
          select(
            "ai.provider",
            AI_PROVIDERS.map((x) => [x.id, x.name]),
          ),
        ) +
          (p.models.length ? row("Model", select("ai.model", models)) : "") +
          (custom
            ? row(
                "Model name",
                `<input type="text" data-path="ai.customModel" value="${esc(settings.ai.customModel)}" placeholder="${p.id === "openrouter" ? "provider/model" : p.id === "ollama" ? "e.g. a model you've pulled" : "model-id"}" spellcheck="false" />`,
                "Exactly as the provider names it.",
              )
            : "") +
          (p.baseUrl !== undefined
            ? row(
                "Server URL",
                `<input type="url" data-path="ai.baseUrl" value="${esc(settings.ai.baseUrl || p.baseUrl)}" placeholder="https://…/v1" spellcheck="false" />`,
                p.id === "ollama" ? "Where Ollama is running." : "OpenAI-compatible endpoint.",
              )
            : "") +
          (p.needsKey ? keyRow(p) : "") +
          `<details class="setting-more" id="ai-tasks"${perTask ? " open" : ""}><summary>Different model per task <i class="ti ti-chevron-down"></i></summary>` +
          AI_TASKS.map(([task, label, hint]) => taskRows(task, label, hint)).join("") +
          `<p class="group-note">A small, fast model is plenty for sorting. Keep a stronger one for writing.</p></details>`,
      ) +
      group(
        `Writing rules<button class="group-action" data-cmd="reset-writing-rules">Reset</button>`,
        `<textarea data-path="ai.writingRules" rows="7" spellcheck="true" aria-label="Writing rules">${esc(settings.ai.writingRules)}</textarea>` +
          `<p class="group-note">Followed whenever AI writes or rewrites for you. One rule per line.</p>`,
      ) +
      group(
        "",
        row(
          "Auto-label new mail",
          toggle("ai.autoLabel"),
          "Adds one of your labels to new Inbox mail when one clearly fits. Emails that already have one of your labels are left as they are.",
        ) +
          (settings.ai.autoLabel
            ? `<div id="ai-label-rules" class="ai-label-rules"><p class="group-note">Loading your labels…</p></div>`
            : ""),
      ) +
      (IS_IOS
        ? ""
        : group(
            "Claude",
            row(
              "Let Claude use Shift",
              toggle("mcp.enabled"),
              "Claude can read, draft, send and organise mail in all your accounts while Shift is open. Emails it sends wait in Scheduled for your Undo send time (at least 10 seconds).",
            ) + (settings.mcp.enabled ? `<div id="mcp-box" class="mcp-box"></div>` : ""),
          ))
    );
  },

  general: () =>
    group(
      "Reading",
      row("Mark as read when opened", toggle("general.markReadOnOpen")) +
        (IS_IOS
          ? ""
          : row(
              "After archiving or deleting",
              select("general.afterRemove", [
                ["next", "Open the next email"],
                ["previous", "Open the previous email"],
                ["list", "Go back to the list"],
              ]),
              "Next is the older email below it; previous is the newer one above.",
            )) +
        row("Ask before deleting", toggle("general.confirmDelete")),
    ) +
    group(
      "Sync",
      row(
        "Check for new mail",
        select("general.syncSeconds", [
          [15, "Every 15 seconds"],
          [30, "Every 30 seconds"],
          [60, "Every minute"],
          [300, "Every 5 minutes"],
          [900, "Every 15 minutes"],
        ]),
        `Opened mail always loads from this ${DEVICE} instantly.`,
      ),
    ) +
    (cloud
      ? group(
          "iCloud",
          row(
            "Sync with iCloud",
            `<input type="checkbox" class="switch" role="switch" id="icloud-sync" ${cloud.enabled ? "checked" : ""} />`,
            "Your accounts, sign-ins, settings, signatures and shortcuts, on every Mac signed into your Apple ID. Mail isn't synced: each Mac downloads it.",
          ) + `<p class="hint" id="icloud-status">${cloudLine(cloud)}</p>`,
        )
      : "") +
    // iOS has no login items: the system decides when the app runs.
    (IS_IOS
      ? ""
      : group(
          "Startup",
          row(
            "Open Shift at login",
            `<input type="checkbox" class="switch" role="switch" id="open-at-login" />`,
            "Starts hidden in the Dock, so new mail notifications arrive without opening a window.",
          ),
        )) +
    // iOS updates come from the App Store.
    (IS_IOS
      ? ""
      : group(
          "Updates",
          row(
            `<span id="app-version">Shift</span>`,
            `<button class="secondary" data-cmd="check-update">Check now</button>`,
            `<span id="update-state">New versions are offered at launch and by the icon next to Settings.</span>`,
          ) +
            row(
              "Install updates automatically",
              toggle("general.autoUpdate"),
              "Download new versions in the background and offer a restart.",
            ),
        )),

  appearance: () =>
    group(
      "Theme",
      row(
        "Appearance",
        segmented("appearance.theme", [
          ["system", "System", "desktop"],
          ["light", "Light", "sun"],
          ["dark", "Dark", "moon"],
        ]),
      ),
    ) +
    group(
      "Message list",
      // The phone has one layout and one density.
      (IS_IOS
        ? ""
        : row(
            "Layout",
            segmented("appearance.layout", [
              ["split", "Split"],
              ["wide", "Wide list"],
            ]),
            "Wide list shows one email per line and opens emails full width.",
          ) +
          row(
            "Density",
            segmented("appearance.density", [
              ["comfortable", "Comfortable"],
              ["compact", "Compact"],
            ]),
          )) +
        row("Show avatars", toggle("appearance.showAvatars")) +
        row(
          "Look up sender logos",
          toggle("appearance.senderLogos", !settings.appearance.showAvatars),
          "Send company domains to Google’s icon service to show logos in place of initials.",
        ) +
        row(
          "Preview lines",
          segmented("appearance.snippetLines", [
            [0, "None"],
            [1, "1"],
            [2, "2"],
          ]),
        ),
    ) +
    group(
      "Emails",
      row(
        "Use the same font and text size for all emails",
        toggle("appearance.uniformEmailFont"),
        "Replaces the sender's fonts and body text size. Headings, layout, colours and images stay as sent.",
      ) +
        row(
          "Email text size",
          segmented(
            "appearance.emailTextSize",
            [
              [13, "Small"],
              [14, "Default"],
              [15, "Large"],
              [16, "Larger"],
            ],
            !settings.appearance.uniformEmailFont,
          ),
          "The main text of each email; smaller print in it stays in proportion.",
        ) +
        row(
          "Load remote images",
          toggle("appearance.loadRemoteImages"),
          "Off: images from the web stay hidden until you load them, so senders can't see when you open an email.",
        ),
    ),

  notifications: () =>
    group(
      "",
      row(
        "New mail notifications",
        toggle("notifications.enabled"),
        IS_IOS
          ? "For new Inbox mail. Your iPhone lets Shift check now and then in the background, and it checks right away when you open it."
          : "For Inbox mail that arrives while Shift is open.",
      ) +
        row("Play a sound", toggle("notifications.sound")) +
        row(
          "Only from people",
          toggle("notifications.onlyPeople"),
          "Skip newsletters and automated mail (Gmail's Promotions, Social, Updates and Forums).",
        ),
    ) +
    group(
      "In-app messages",
      row(
        "Toast duration",
        segmented("notifications.toastDuration", [
          [0, "Off"],
          [3, "3s"],
          [5, "5s"],
          [10, "10s"],
          [15, "15s"],
        ]),
        'How long messages like "Archived" stay on screen; hovering keeps them up. Off still shows errors. Set the Undo send window in Composer.',
      ),
    ) +
    group(
      "",
      row(
        "Try it",
        `<button class="secondary" data-cmd="test-notification"><i class="ti ti-bell"></i> Send a test notification</button>`,
        IS_IOS
          ? "Uses your sound setting. If nothing shows, allow Shift in the iPhone's Settings → Apps → Shift → Notifications."
          : "Uses your sound setting. If nothing shows, allow Shift in System Settings → Notifications.",
      ),
    ),

  inbox: () =>
    group(
      "Layout",
      row(
        "Inbox view",
        segmented("inbox.view", [
          ["smart", "Smart Inbox", "stack"],
          ["list", "Plain list", "list"],
        ]),
        "Smart Inbox groups mail into sections; plain list is newest first.",
      ),
    ) +
    group(
      "Smart Inbox",
      row("Pinned at the top", toggle("inbox.pinnedOnTop")) +
        row(
          "Split unread into People and Notifications",
          toggle("inbox.splitUnread"),
          "Notifications are Gmail's Promotions, Updates, Social and Forums.",
        ),
    ) +
    (IS_IOS
      ? ""
      : group(
          "One-time codes",
          row(
            "Archive after copying the code",
            toggle("inbox.archiveAfterCode"),
            "Copying a sign-in or verification code from the list, the email or its notification archives the email.",
          ),
        )) +
    group(
      "Follow-ups",
      `<p class="group-note">When you reply, the conversation moves from your “needs my reply” label to your “waiting” label, and back when they write again. Pick a label for each to turn it on.</p><div id="follow-up-labels"></div>`,
    ) +
    (IS_IOS
      ? group("Mailboxes", row("Show unread count", toggle("inbox.unreadBadge"), "Next to Inbox in Mailboxes."))
      : group(
          "Sidebar",
          row("Show unread count", toggle("inbox.unreadBadge"), "In the sidebar and on Shift's Dock icon."),
        )),

  composer: () =>
    group(
      "Sending",
      row(
        "Check before sending",
        toggle("composer.checkBeforeSend"),
        "Asks first when an email has no subject, or mentions an attachment that isn't there.",
      ) +
        row(
          "Send later with the Mac off",
          toggle("composer.sendLaterServer"),
          "Hands Gmail Send later emails to Shift's sender on Cloudflare too, so they go out on time while this Mac is off. It keeps your Google sign-in to do so.",
        ) +
        (ctx.accounts().length > 1
          ? row(
              "Send new emails from",
              select("composer.defaultFrom", [
                ["", "First account"],
                ...ctx
                  .accounts()
                  .map((a): [string, string] => [
                    a,
                    accountSettings(a).title ? `${accountSettings(a).title} (${a})` : a,
                  ]),
              ]),
              "When viewing all accounts. Replies are sent from the account the email came to.",
            )
          : "") +
        row(
          "Undo send",
          segmented("composer.undoSendSeconds", [
            [0, "Off"],
            [3, "3s"],
            [5, "5s"],
            [10, "10s"],
            [20, "20s"],
            [30, "30s"],
          ]),
          "Wait before sending so you can take it back.",
        ),
    ) +
    group(
      "Replying",
      // The phone always writes in its compose sheet and asks which reply each time.
      (IS_IOS
        ? ""
        : row(
            "Default reply",
            segmented("composer.defaultReply", [
              ["reply", "Reply"],
              ["all", "Reply all"],
            ]),
            "What the Reply shortcut does. Reply all uses the other reply action.",
          ) +
          row(
            "Write replies",
            segmented("composer.replyIn", [
              ["inline", "In the email"],
              ["window", "In a window"],
            ]),
            "Replies and forwards open under the email, or in a window like a new email.",
          )) + row("Quote the original message", toggle("composer.quoteOriginal")),
    ) +
    group(
      "Signature",
      row(
        "Format",
        segmented("composer.signatureMode", [
          ["text", "Plain text"],
          ["html", "HTML"],
        ]),
        "Added to new emails, replies and forwards. Each account can have its own, in Accounts.",
      ) +
        signatureFields(
          signatureFor(undefined),
          (f) => `data-path="composer.${f === "html" ? "signatureHtml" : "signature"}"`,
        ),
    ) +
    group(
      "Send later",
      row(
        "Later today",
        select("scheduling.laterTodayHours", [
          [1, "In 1 hour"],
          [2, "In 2 hours"],
          [3, "In 3 hours"],
          [4, "In 4 hours"],
        ]),
      ) +
        row(
          "Mornings start at",
          `<input type="time" data-path="scheduling.morning" value="${esc(settings.scheduling.morning)}" />`,
          "Used for Tomorrow, This weekend and Next week.",
        ) +
        row(
          "This weekend",
          segmented("scheduling.weekendDay", [
            ["saturday", "Saturday"],
            ["sunday", "Sunday"],
          ]),
        ) +
        row(
          "Next week",
          segmented("scheduling.nextWeekDay", [
            ["monday", "Monday"],
            ["sunday", "Sunday"],
          ]),
        ) +
        `<p class="group-note">Scheduled emails wait in Drafts and are sent by Shift, so it needs to be open at the send time. If it isn't, they go out the next time it opens.</p>`,
    ),

  accessibility: () =>
    // On the phone, text follows the iPhone's own text size (Dynamic Type) instead of zoom and per-pane sizes.
    (IS_IOS
      ? `<p class="hint">Text follows your iPhone's text size, in Settings → Display &amp; Brightness → Text Size. Email text size is in Appearance → Emails.</p>`
      : "") +
    (IS_IOS
      ? ""
      : group(
          "Zoom",
          row(
            "Zoom",
            select(
              "accessibility.zoom",
              ZOOM_STEPS.map((z): [number, string] => [z, `${z}%`]),
            ),
            "Also ⌘+ ⌘− and ⌘0.",
          ),
        ) +
        group(
          "Text size",
          row("Sidebar", segmented("accessibility.textSize.sidebar", TEXT_SIZES)) +
            row(
              "Message list",
              segmented("accessibility.textSize.list", TEXT_SIZES),
              "Email text size is in Appearance → Emails.",
            ),
        )) +
    group(
      "Motion",
      row("Reduce motion", toggle("accessibility.reduceMotion"), "Turns off animations and transitions."),
    ),

  swipes: () =>
    group(
      IS_IOS ? "Swiping a conversation" : "Two-finger swipe on the message list",
      row("Swipe left", select("swipes.left", SWIPE_ACTIONS)) +
        row("Swipe right", select("swipes.right", SWIPE_ACTIONS)),
    ) +
    `<p class="hint">${IS_IOS ? "Swipe far enough that the icon grows, then let go. A shorter swipe springs back." : "Swipe a row sideways on the trackpad, or drag it on a touch screen."}</p>`,

  shortcuts: () => {
    const keys = keysFor(settings.shortcuts);
    return (
      `<div class="shortcut-head"><p class="hint">Click + to record a key. Single keys work like Spark, ⌘ combinations like Apple Mail.</p>
        <button class="secondary" data-cmd="reset-keys">Reset all</button></div>` +
      group(
        "",
        ACTIONS.map(([action, label]) =>
          row(
            label,
            `<div class="chips">${keys[action]
              .map(
                (c) =>
                  `<span class="chip"><kbd>${esc(formatCombo(c))}</kbd><button data-cmd="remove-key" data-action="${action}" data-combo="${esc(c)}" aria-label="Remove ${esc(formatCombo(c))}"><i class="ti ti-x"></i></button></span>`,
              )
              .join(
                "",
              )}<button class="chip-add" data-cmd="record" data-action="${action}" aria-label="Add a key for ${label}"><i class="ti ti-plus"></i></button>${
              settings.shortcuts[action]
                ? `<button class="chip-add" data-cmd="reset-key" data-action="${action}" data-tip="Reset to default"><i class="ti ti-restore"></i></button>`
                : ""
            }</div>`,
          ),
        ).join(""),
      ) +
      `<p class="hint" id="shortcut-note"></p>`
    );
  },
};

function show(section: string) {
  const switching = section !== current || searching;
  searching = false;
  const search = searchInput();
  if (search) search.value = "";
  if (section !== current) accountOpen = null;
  current = section;
  // Fade content in only when the section changes; edits that re-render it (e.g. recording a key) stay still.
  panel().classList.toggle("switching", switching);
  root()
    .querySelectorAll<HTMLElement>("[data-section]")
    .forEach((b) => b.classList.toggle("active", b.dataset.section === section));
  document.getElementById("settings-title")!.textContent = SETTINGS_SECTIONS.find(([id]) => id === section)![1];
  const back = root().querySelector(".settings-back span");
  if (back) back.textContent = accountOpen && section === "accounts" ? "Accounts" : "Settings";
  panel().innerHTML = render[section]();
  placeThumbs();
  if (section === "ai") {
    refreshKeyStatus();
    void renderLabelRules();
    if (settings.mcp.enabled) void renderMcp();
  }
  if (section === "inbox") void renderFollowUps();
  if (section === "general") {
    void refreshOpenAtLogin();
    void refreshCloud();
    void getVersion().then((v) => {
      const el = document.getElementById("app-version");
      if (el) el.textContent = `Shift ${v}`;
    });
  }
  previewSignature();
}

const searchInput = () => document.getElementById("settings-search") as HTMLInputElement;
/** True while the panel shows search results instead of a section. */
let searching = false;

/** `group` is the heading the setting sits under (Signature, Sending…); `account` is set for an account's own page. */
type Hit = { section: string; group: string; title: string; desc: string; account?: string };
/** Every setting's heading, title and description, read from each section as it would render now (so names,
 * accounts and shortcuts are current), plus each account's own page. */
function searchIndex(): Hit[] {
  const open = accountOpen;
  const hits: Hit[] = [];
  const scratch = document.createElement("div");
  const read = (section: string, html: string, account?: string) => {
    scratch.innerHTML = html;
    scratch.querySelectorAll(".setting-row .setting-text, .account-row .setting-text").forEach((t) => {
      const title = t.querySelector("strong")?.textContent?.trim() ?? "";
      if (!title) return;
      const group = t.closest(".setting-group")?.querySelector(":scope > h3")?.textContent?.trim() ?? "";
      hits.push({ section, group, title, desc: t.querySelector("span")?.textContent?.trim() ?? "", account });
    });
  };
  accountOpen = null;
  for (const [section] of SETTINGS_SECTIONS) {
    if (IS_IOS && section === "shortcuts") continue;
    read(section, render[section]());
  }
  for (const email of ctx.accounts()) {
    accountOpen = email;
    read("accounts", render.accounts(), email);
  }
  accountOpen = open;
  return hits;
}

/** Where a result sits: "Composer · Signature", "Accounts · Personal · Signature". */
function hitPlace(h: Hit) {
  const section = SETTINGS_SECTIONS.find(([s]) => s === h.section)![1];
  const account = h.account ? accountSettings(h.account).title || h.account : "";
  return [section, account, h.group].filter(Boolean).join(" · ");
}

/** Matches every word of the query, in the setting's title, description, heading, account or section name. */
function showResults(query: string) {
  searching = true;
  const words = query.toLowerCase().split(/\s+/).filter(Boolean);
  const found = searchIndex().filter((h) => {
    const text = `${hitPlace(h)} ${h.account ?? ""} ${h.title} ${h.desc}`.toLowerCase();
    return words.every((w) => text.includes(w));
  });
  // Marks the matched words, escaping the text around them.
  const pattern = new RegExp(`(${words.map((w) => w.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")).join("|")})`, "gi");
  const mark = (text: string) =>
    text
      .split(pattern)
      .map((part, i) => (i % 2 ? `<mark>${esc(part)}</mark>` : esc(part)))
      .join("");
  root()
    .querySelectorAll<HTMLElement>("[data-section]")
    .forEach((b) => b.classList.remove("active"));
  document.getElementById("settings-title")!.textContent = "Search";
  panel().classList.remove("switching");
  const places = [...new Set(found.map(hitPlace))];
  panel().innerHTML = found.length
    ? places
        .map((place) =>
          group(
            // One span: the heading lays out its children apart (title left, button right).
            `<span>${mark(place)}</span>`,
            found
              .filter((h) => hitPlace(h) === place)
              .map(
                (h) =>
                  `<button class="search-hit" data-goto="${h.section}" data-group="${esc(h.group)}" data-title="${esc(h.title)}"${h.account ? ` data-account="${esc(h.account)}"` : ""}><span class="setting-text"><strong>${mark(h.title)}</strong>${h.desc ? `<span>${mark(h.desc)}</span>` : ""}</span><i class="ti ti-chevron-right"></i></button>`,
              )
              .join(""),
          ),
        )
        .join("")
    : `<div class="search-empty"><i class="${iconClass("magnifying-glass")}" aria-hidden="true"></i><strong>No results for “${esc(query.trim())}”</strong><span>Try another word, or pick a section on the left.</span></div>`;
}

/** Opens a search result's section and points out the setting: scrolled into view, briefly highlighted. */
function goToSetting(section: string, group: string, title: string, account?: string) {
  show(section);
  if (account) {
    accountOpen = account;
    show("accounts");
  }
  const rows = [...panel().querySelectorAll<HTMLElement>(".setting-row, .account-row")].filter(
    (r) => r.querySelector(".setting-text strong")?.textContent?.trim() === title,
  );
  // The same title can sit under two headings (Text size → Sidebar); prefer the one under the result's.
  const row =
    rows.find(
      (r) => (r.closest(".setting-group")?.querySelector(":scope > h3")?.textContent?.trim() ?? "") === group,
    ) ?? rows[0];
  if (!row) return;
  row.closest("details")?.setAttribute("open", "");
  row.scrollIntoView({ block: "center" });
  row.classList.remove("found");
  void row.offsetWidth; // so the highlight plays again
  row.classList.add("found");
  row.querySelector<HTMLElement>("input, select, textarea, button:not([data-tip])")?.focus({ preventScroll: true });
}

type McpStatus = { enabled: boolean; port: number; token: string; running: boolean; error: string | null };

/** The connect command, or the server's error. The server starts a moment after the setting saves, so until it's
 * running the box says so and asks again. */
async function renderMcp(tries = 25) {
  const box = document.getElementById("mcp-box");
  if (!box) return;
  const st = await invoke<McpStatus>("mcp_status").catch(() => null);
  if (!document.getElementById("mcp-box")) return;
  if (!st) return;
  if (st.error) {
    box.innerHTML = `<p class="group-note mcp-error">${esc(st.error)}</p>`;
    return;
  }
  if (!st.enabled || !st.running || !st.token) {
    box.innerHTML = `<p class="group-note">${tries > 0 ? "Starting…" : "The server didn't start. Turn it off and on again."}</p>`;
    if (tries > 0) setTimeout(() => void renderMcp(tries - 1), 400);
    return;
  }
  const cmd = `claude mcp add --scope user --transport http shift http://127.0.0.1:${st.port}/mcp --header "Authorization: Bearer ${st.token}"`;
  box.innerHTML = `<p class="group-note">Paste this in a terminal to connect Claude Code.</p>
    <input type="text" class="mcp-command" readonly value="${esc(cmd)}" aria-label="Connect command" spellcheck="false" />
    <div class="mcp-actions"><button class="secondary" data-cmd="mcp-copy">${iconHtml("copy")} Copy</button>
    <button class="secondary" data-cmd="mcp-token">${iconHtml("refresh")} New token</button></div>`;
}

/** One description per label: the AI only uses labels that have one, and the description is what it goes by. */
async function renderLabelRules() {
  const box = document.getElementById("ai-label-rules");
  if (!box) return;
  const labels = await invoke<{ id: string; name: string; kind: string }[]>("labels", { accounts: null }).catch(
    () => [],
  );
  const names = [...new Set(labels.filter((l) => l.kind === "user").map((l) => l.name))].sort((a, b) =>
    a.localeCompare(b),
  );
  box.innerHTML = names.length
    ? `<p class="group-note">Say when each label fits. Labels left empty are never used.</p>` +
      names
        .map(
          (n) =>
            `<label class="ai-rule"><span>${esc(n)}</span><input type="text" data-ai-label="${esc(n)}" value="${esc(settings.ai.labelRules[n] ?? "")}" placeholder="e.g. Invoices and receipts from suppliers" spellcheck="false" /></label>`,
        )
        .join("") +
      `<div class="ai-label-now"><p class="group-note">New mail is labelled as it arrives. To apply the rules to emails already in your Inbox:</p>
        <button class="secondary" data-cmd="label-inbox">Label my Inbox now</button></div>`
    : `<p class="group-note">You have no labels yet. Create one from an email's Label menu, then describe it here.</p>`;
}

/** The two follow-up label pickers, filled once the account labels are in. */
async function renderFollowUps() {
  const box = document.getElementById("follow-up-labels");
  if (!box) return;
  const labels = await invoke<{ name: string; kind: string }[]>("labels", { accounts: null }).catch(() => []);
  const names = [...new Set(labels.filter((l) => l.kind === "user").map((l) => l.name))].sort((a, b) =>
    a.localeCompare(b),
  );
  const options: [string, string][] = [["", "None"], ...names.map((n): [string, string] => [n, n])];
  box.innerHTML =
    row("Needs my reply", select("inbox.followUps.needsReply", options)) +
    row("Waiting for a reply", select("inbox.followUps.waiting", options));
}

/** macOS owns this one (Login Items), so the switch reads the real state instead of a saved setting. */
async function refreshOpenAtLogin() {
  const box = document.getElementById("open-at-login") as HTMLInputElement | null;
  if (box) box.checked = await invoke<boolean>("open_at_login").catch(() => false);
}

/** The settings page's preview: the open account's signature, or the default one in Composer. */
const previewSignature = () =>
  renderSignaturePreview(
    document.getElementById("sig-preview") as HTMLIFrameElement | null,
    signatureFor(current === "accounts" ? (accountOpen ?? undefined) : undefined).html,
  );

/** Live preview of an HTML signature. Sandboxed without scripts, so pasted markup can't run code. */
export function renderSignaturePreview(frame: HTMLIFrameElement | null, html: string) {
  if (!frame) return;
  renderQuote(frame, html || "<p>Nothing yet</p>");
}

/** Whether "Different model per task" is open, so re-rendering the section keeps it as the user left it. */
let tasksOpen = false;

const AI_TASKS: [task: "writing" | "sorting", label: string, hint: string][] = [
  ["writing", "Writing", "Write with AI and Draft a reply."],
  ["sorting", "Sorting", "Auto-label and Clean up Inbox."],
];

/** A task's provider ("Same as default" or its own) and, when it has its own, the model. */
function taskRows(task: string, label: string, hint: string) {
  const own = settings.ai.tasks[task as "writing" | "sorting"];
  const p = AI_PROVIDERS.find((x) => x.id === own.provider);
  const model = !p
    ? ""
    : p.models.length
      ? row(
          `${label} model`,
          select(
            `ai.tasks.${task}.model`,
            p.models.map((m) => [m, m]),
          ),
        )
      : row(
          `${label} model`,
          `<input type="text" data-path="ai.tasks.${task}.model" value="${esc(own.model)}" placeholder="model-id" spellcheck="false" />`,
          "Exactly as the provider names it.",
        );
  const key = p?.needsKey && p.id !== settings.ai.provider ? keyRow(p, `${p.name} key`) : "";
  return (
    row(
      label,
      select(`ai.tasks.${task}.provider`, [
        ["", "Same as default"],
        ...AI_PROVIDERS.map((x): [string, string] => [x.id, x.name]),
      ]),
      hint,
    ) +
    model +
    key
  );
}

/** A provider's key: a field to paste it, or once saved, Replace and Remove. */
const keyRow = (
  p: (typeof AI_PROVIDERS)[number],
  label = "API key",
) => `<div class="setting-row key-row" data-key-provider="${p.id}">
    <div class="setting-text"><strong>${esc(label)}</strong><span class="ai-key-status">Checking…</span>
      ${p.keyUrl ? `<a href="${p.keyUrl}" data-cmd="open-link" class="get-key">Get a ${esc(p.name.split(" ")[0])} key</a>` : ""}</div>
    <div class="setting-control key-control"><input type="password" class="ai-key" placeholder="Paste your key" autocomplete="off" spellcheck="false" />
      <button class="secondary" data-cmd="save-key">Save</button>
      <button class="secondary" data-cmd="replace-key">Replace</button><button class="secondary" data-cmd="delete-key">Remove</button></div></div>`;

async function refreshKeyStatus() {
  for (const row of root().querySelectorAll<HTMLElement>("[data-key-provider]")) {
    const has = await invoke<boolean>("has_ai_key", { provider: row.dataset.keyProvider });
    const status = row.querySelector<HTMLElement>(".ai-key-status")!;
    status.textContent = has ? "Saved in your Keychain" : "Stored in your Keychain, never in a file";
    status.classList.toggle("ok", has);
    row.classList.toggle("has-key", has);
    row.classList.remove("replacing");
  }
}

// ---- shortcut recording: captures the next key press before the app's own shortcuts see it ----

let recording: string | null = null;
function startRecording(action: string, button: HTMLElement) {
  recording = action;
  button.classList.add("recording");
  button.innerHTML = "Press keys…";
}

window.addEventListener(
  "keydown",
  async (e) => {
    if (!recording) return;
    if (["Shift", "Meta", "Control", "Alt"].includes(e.key)) return;
    e.preventDefault();
    e.stopImmediatePropagation();
    const action = recording;
    recording = null;
    if (e.key === "Escape") return show("shortcuts");
    const combo = comboOf(e);
    const keys = keysFor(settings.shortcuts);
    const owner = Object.keys(keys).find((a) => a !== action && keys[a].includes(combo));
    if (owner) {
      const label = ACTIONS.find(([a]) => a === owner)![1];
      const target = ACTIONS.find(([a]) => a === action)![1];
      const replace = await ask({
        title: `Replace ${formatCombo(combo)}?`,
        message: `${formatCombo(combo)} is already used for “${label}”. Replacing it makes ${formatCombo(combo)} do “${target}” instead.`,
        confirm: "Replace",
      });
      if (!replace) {
        show("shortcuts");
        document.getElementById("shortcut-note")!.textContent = `Kept ${formatCombo(combo)} for "${label}".`;
        return;
      }
    }
    const next = { ...settings.shortcuts };
    if (owner) next[owner] = keys[owner].filter((c) => c !== combo);
    if (!keys[action].includes(combo)) next[action] = [...keys[action], combo];
    setSetting("shortcuts", next);
    show("shortcuts");
  },
  true,
);

// ---- wiring ----

export function initSettings(c: Ctx) {
  ctx = c;
  void refreshCloud();
  setInterval(() => settingsOpen() && void refreshCloud(), 10_000);
  void listen("settings-changed", () => settingsOpen() && !searching && show(current)).catch(() => {});
  const nav = root().querySelector(".settings-nav")!;
  // The phone shows one pane at a time, like iOS Settings: the sections, then the one tapped, with a way back.
  if (IS_IOS) {
    root().classList.add("settings-phone");
    root()
      .querySelector(".settings-head")!
      .insertAdjacentHTML(
        "afterbegin",
        `<button type="button" class="settings-back" data-cmd="sections" aria-label="Back to Settings"><i class="${iconClass("caret-left")}" aria-hidden="true"></i><span>Settings</span></button>`,
      );
  }
  nav.innerHTML =
    (IS_IOS
      ? `<header class="settings-nav-head"><h2>Settings</h2><button id="settings-close" class="settings-done">Done</button></header>`
      : `<button id="settings-close" class="icon settings-close" data-tip="Close (Esc)"><i class="ti ti-x"></i></button>`) +
    `<label class="settings-search"><i class="${iconClass("magnifying-glass")}" aria-hidden="true"></i><input id="settings-search" type="search" placeholder="Search" aria-label="Search settings" spellcheck="false" autocomplete="off" /></label>` +
    SETTINGS_SECTIONS.filter(([id]) => !(IS_IOS && id === "shortcuts"))
      .map(
        ([id, label, icon]) =>
          `<button data-section="${id}"><i class="${iconClass(icon)}"></i><span>${label}</span>${IS_IOS ? `<i class="${iconClass("caret-right")}" aria-hidden="true"></i>` : ""}</button>`,
      )
      .join("");
  nav.addEventListener("click", (e) => {
    const b = (e.target as Element).closest<HTMLElement>("[data-section]");
    if (!b) return;
    show(b.dataset.section!);
    paneOpen(true);
  });
  root()
    .querySelector(".settings-head")!
    .addEventListener("click", (e) => {
      if (!(e.target as Element).closest("[data-cmd=sections]")) return;
      // An account's own page goes back to the list of accounts first.
      if (!accountOpen || current !== "accounts") return paneOpen(false);
      accountOpen = null;
      show("accounts");
    });
  const search = searchInput();
  search.addEventListener("input", () => (search.value.trim() ? showResults(search.value) : show(current)));
  search.addEventListener("keydown", (e) => {
    // Escape empties the field first; a second one closes Settings (main.ts).
    if (e.key === "Escape" && search.value) {
      e.preventDefault();
      e.stopPropagation();
      search.value = "";
      show(current);
    } else if (e.key === "Enter") panel().querySelector<HTMLElement>(".search-hit")?.click();
    else if (e.key === "ArrowDown") {
      e.preventDefault();
      panel().querySelector<HTMLElement>(".search-hit")?.focus();
    }
  });
  // ⌘F finds a setting while Settings is open.
  window.addEventListener("keydown", (e) => {
    if (settingsOpen() && (e.metaKey || e.ctrlKey) && e.key.toLowerCase() === "f") {
      e.preventDefault();
      search.focus();
      search.select();
    }
  });
  document.getElementById("settings-close")!.addEventListener("click", closeSettings);
  // Clicking the dimmed app around the window closes it, like a sheet.
  // Escape goes through closeSettings, for its exit animation.
  root().addEventListener("cancel", (e) => {
    e.preventDefault();
    closeSettings();
  });
  root().addEventListener("click", (e) => {
    if (e.target === root()) closeSettings();
  });

  const onEdit = (e: Event) => {
    const el = e.target as HTMLInputElement;
    if (el.id === "open-at-login") {
      void invoke("set_open_at_login", { enabled: el.checked }).catch((err) => {
        el.checked = !el.checked;
        void ask({ title: "Couldn't change Open at login", message: String(err), confirm: "OK" });
      });
      return;
    }
    if (el.id === "icloud-sync") return void setCloud(el);
    const sigField = el.dataset.accountSig as "text" | "html" | undefined;
    if (sigField && accountOpen) {
      setAccountSetting(accountOpen, "signature", { ...signatureFor(accountOpen), [sigField]: el.value });
      if (sigField === "html") previewSignature();
      return;
    }
    if (el.dataset.aiLabel !== undefined) {
      const rules = { ...settings.ai.labelRules, [el.dataset.aiLabel]: el.value };
      if (!el.value.trim()) delete rules[el.dataset.aiLabel];
      setSetting("ai.labelRules", rules);
      return;
    }
    const accountKey = el.dataset.accountKey as "name" | "title" | "color" | "unified" | undefined;
    if (accountKey && accountOpen) {
      setAccountSetting(accountOpen, accountKey, el.type === "checkbox" ? el.checked : el.value);
      return;
    }
    const path = el.dataset.path;
    if (!path) return;
    commit(path, el.type === "checkbox" ? el.checked : el.dataset.number ? Number(el.value) : el.value);
  };
  const commit = (path: string, value: unknown) => {
    setSetting(path, value);
    if (path === "ai.provider") {
      const p = AI_PROVIDERS.find((x) => x.id === value)!;
      setSetting("ai.model", p.models[0] ?? "custom");
      setSetting("ai.baseUrl", p.baseUrl ?? "");
    }
    const task = /^ai\.tasks\.(\w+)\.provider$/.exec(path)?.[1];
    if (task) setSetting(`ai.tasks.${task}.model`, AI_PROVIDERS.find((x) => x.id === value)?.models[0] ?? "");
    // Re-render where one choice changes which other options make sense.
    if (
      path === "ai.provider" ||
      path === "ai.model" ||
      path === "ai.autoLabel" ||
      path === "mcp.enabled" ||
      path === "composer.signatureMode" ||
      path === "appearance.showAvatars" ||
      path === "appearance.uniformEmailFont" ||
      task
    )
      show(current);
    if (path === "composer.signatureHtml") previewSignature();
  };
  panel().addEventListener("change", onEdit);
  // toggle doesn't bubble, so it's caught on the way down.
  panel().addEventListener(
    "toggle",
    (e) => {
      if ((e.target as HTMLElement).id === "ai-tasks") tasksOpen = (e.target as HTMLDetailsElement).open;
    },
    true,
  );
  panel().addEventListener("input", (e) => {
    const el = e.target as HTMLElement;
    if (el.matches("textarea, input[type=text], input[type=url]")) onEdit(e);
  });
  panel().addEventListener("click", (e) => {
    const d = (e.target as Element).closest<HTMLButtonElement>("[data-dropdown]");
    if (!d || d.disabled) return;
    openDropdown(d, (value) => {
      d.querySelector("span")!.textContent = dropdownOptions.get(d.dataset.dropdown!)!.find(([v]) => v === value)![1];
      commit(d.dataset.dropdown!, value);
    });
  });
  panel().addEventListener("scroll", () => closeDropdown());
  panel().addEventListener("pointerdown", sortAccounts);
  panel().addEventListener("click", (e) => {
    const hit = (e.target as Element).closest<HTMLElement>(".search-hit");
    if (hit) goToSetting(hit.dataset.goto!, hit.dataset.group ?? "", hit.dataset.title!, hit.dataset.account);
  });
  panel().addEventListener("keydown", (e) => {
    const hit = (e.target as Element).closest<HTMLElement>(".search-hit");
    if (!hit || (e.key !== "ArrowDown" && e.key !== "ArrowUp")) return;
    e.preventDefault();
    const hits = [...panel().querySelectorAll<HTMLElement>(".search-hit")];
    const i = hits.indexOf(hit) + (e.key === "ArrowDown" ? 1 : -1);
    (i < 0 ? searchInput() : hits[i])?.focus();
  });

  // Segmented controls and colour swatches are buttons (see segmented()).
  panel().addEventListener("click", (e) => {
    const b = (e.target as Element).closest<HTMLButtonElement>("[data-pick], [data-pick-account]");
    if (!b || b.disabled) return;
    if (b.dataset.pickAccount === "signature" && accountOpen) {
      const mode = b.dataset.value as "default" | "text" | "html";
      // A new account signature starts as a copy of the default, to edit from.
      setAccountSetting(
        accountOpen,
        "signature",
        mode === "default" ? undefined : { ...signatureFor(accountOpen), mode },
      );
      return show("accounts");
    }
    if (b.dataset.pickAccount && accountOpen) {
      setAccountSetting(accountOpen, b.dataset.pickAccount as "color", b.dataset.value!);
      return show("accounts");
    }
    b.parentElement!.querySelectorAll("button").forEach((x) => {
      x.classList.toggle("on", x === b);
      x.setAttribute("aria-checked", String(x === b));
    });
    placeThumbs();
    commit(b.dataset.pick!, b.dataset.number ? Number(b.dataset.value) : b.dataset.value);
  });

  panel().addEventListener("click", async (e) => {
    const b = (e.target as Element).closest<HTMLElement>("[data-cmd]");
    if (!b) return;
    const action = b.dataset.action!;
    switch (b.dataset.cmd) {
      case "signout":
        return accountOpen && ctx.onSignOut(accountOpen);
      case "check-update": {
        const state = document.getElementById("update-state");
        b.setAttribute("disabled", "");
        if (state) state.textContent = "Checking…";
        try {
          const found = await checkForUpdate();
          if (state) state.textContent = found ? `Shift ${found.version} is available` : "You're up to date";
        } catch (err) {
          if (state) state.textContent = `Couldn't check: ${err}`;
        } finally {
          b.removeAttribute("disabled");
        }
        return;
      }
      case "test-notification":
        return invoke("test_notification").catch((e) =>
          ask({ title: "Couldn't show a notification", message: String(e), confirm: "OK" }),
        );
      case "add-account": {
        const label = b.innerHTML;
        b.textContent = "Finish signing in with Google…";
        b.setAttribute("disabled", "");
        await ctx.onAddAccount().finally(() => {
          b.innerHTML = label;
          b.removeAttribute("disabled");
        });
        return show("accounts");
      }
      case "add-imap":
        await ctx.onAddImap();
        return show("accounts");
      case "open-account":
        if (sortedJustNow) return;
        accountOpen = b.dataset.email!;
        return show("accounts");
      case "pick-avatar": {
        const email = accountOpen;
        if (!email) return;
        const input = Object.assign(document.createElement("input"), { type: "file", accept: "image/*" });
        input.onchange = async () => {
          const file = input.files?.[0];
          if (!file) return;
          try {
            setAccountSetting(email, "avatar", await avatarFromFile(file));
            show("accounts");
          } catch {
            toast("Couldn't read that picture", { kind: "error" });
          }
        };
        return input.click();
      }
      case "remove-avatar":
        if (accountOpen) setAccountSetting(accountOpen, "avatar", undefined);
        return show("accounts");
      case "close-account":
        accountOpen = null;
        return show("accounts");
      case "goto":
        return show(b.dataset.target!);
      case "open-link":
        e.preventDefault();
        return openUrl((b as HTMLAnchorElement).href);
      case "save-key": {
        const row = b.closest<HTMLElement>("[data-key-provider]")!;
        const input = row.querySelector<HTMLInputElement>(".ai-key")!;
        try {
          await invoke("set_ai_key", { provider: row.dataset.keyProvider, key: input.value });
          input.value = "";
        } catch (err) {
          row.querySelector(".ai-key-status")!.textContent = String(err);
          return;
        }
        return refreshKeyStatus();
      }
      case "replace-key": {
        const row = b.closest<HTMLElement>("[data-key-provider]")!;
        row.classList.add("replacing");
        row.querySelector<HTMLInputElement>(".ai-key")!.focus();
        return;
      }
      case "label-inbox": {
        // Runs in the background with a corner card, like Clean up, so Settings can close and work carries on.
        const card = document.getElementById("ai-label-card")!;
        if (!card.hidden && card.querySelector(".cu-spinner")) return;
        closeSettings();
        const say = (html: string) => {
          card.innerHTML = html;
          card.hidden = false;
        };
        const done = (icon: string, title: string, note: string) =>
          say(`<i class="${iconClass(icon)}"></i><span><strong>${esc(title)}</strong><small>${esc(note)}</small></span>
            <button type="button" class="icon" aria-label="Dismiss"><i class="${iconClass("x")}"></i></button>`);
        card.onclick = (e) => {
          if ((e.target as Element).closest("button")) card.hidden = true;
        };
        say(
          `<span class="cu-spinner small"></span><span><strong>Labelling your Inbox</strong><small>You can keep working</small></span>`,
        );
        try {
          const n = await invoke<number>("ai_label_inbox", { accounts: null });
          if (n)
            done(
              "circle-check",
              `Labelled ${n} ${n === 1 ? "email" : "emails"}`,
              "Remove a label from an email's Label menu if it doesn't fit",
            );
          else done("info-circle", "Nothing to label", "No unlabelled email fits a label");
        } catch (err) {
          done("alert-circle", "Couldn't label your Inbox", String(err));
        }
        return;
      }
      case "mcp-copy": {
        const field = document.querySelector<HTMLInputElement>(".mcp-command");
        if (!field) return;
        try {
          await navigator.clipboard.writeText(field.value);
          toast("Copied the command");
        } catch (err) {
          toast(`Couldn't copy the command: ${err}`, { kind: "error" });
        }
        return;
      }
      case "mcp-token":
        try {
          await invoke("mcp_regenerate_token");
          toast("New token: run the command in Claude Code again");
        } catch (err) {
          toast(`Couldn't make a new token: ${err}`, { kind: "error" });
        }
        return void renderMcp();
      case "reset-writing-rules":
        setSetting("ai.writingRules", DEFAULT_WRITING_RULES);
        return show(current);
      case "delete-key":
        await invoke("delete_ai_key", { provider: b.closest<HTMLElement>("[data-key-provider]")!.dataset.keyProvider });
        return refreshKeyStatus();
      case "record":
        return startRecording(action, b);
      case "remove-key": {
        const keys = keysFor(settings.shortcuts);
        setSetting("shortcuts", { ...settings.shortcuts, [action]: keys[action].filter((c) => c !== b.dataset.combo) });
        return show("shortcuts");
      }
      case "reset-key": {
        const next = { ...settings.shortcuts };
        delete next[action];
        setSetting("shortcuts", next);
        return show("shortcuts");
      }
      case "reset-keys":
        setSetting("shortcuts", structuredClone(DEFAULTS.shortcuts));
        return show("shortcuts");
    }
  });
}

/** On the phone, whether a section is showing rather than the list of them. */
function paneOpen(on: boolean) {
  if (!IS_IOS) return;
  root().classList.toggle("section-open", on);
  root().querySelector<HTMLElement>(".settings-nav")!.inert = on;
  root().querySelector<HTMLElement>(".settings-body")!.inert = !on;
  if (on) panel().scrollTop = 0;
}

/** Without a section, the phone opens on the list of sections and the Mac on the last one shown. */
export function openSettings(section?: string) {
  const r = root();
  r.classList.remove("closing");
  r.hidden = false;
  if (!r.open) r.showModal();
  show(section ?? current);
  paneOpen(!!section);
}

const reducedMotion = () =>
  matchMedia("(prefers-reduced-motion: reduce)").matches || document.documentElement.dataset.reduceMotion === "true";

/** Plays the exit animation, then hides; instant when reduced motion is on. */
export function closeSettings() {
  recording = null;
  closeDropdown();
  const r = root();
  if (r.hidden || r.classList.contains("closing")) return;
  const done = () => {
    if (!r.classList.contains("closing")) return; // reopened mid-animation
    r.classList.remove("closing");
    r.hidden = true;
    r.close();
  };
  r.classList.add("closing");
  if (reducedMotion()) return done();
  r.querySelector(".settings-window")!.addEventListener("animationend", done, { once: true });
}

export const settingsOpen = () => !root().hidden && !root().classList.contains("closing");
