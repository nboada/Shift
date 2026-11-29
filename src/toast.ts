import { iconClass } from "./icons";
import { settings } from "./settings";

export type ToastOptions = {
  /** One button next to the message (Undo, Restart), with its shortcut if it has one. It closes the toast before
   * running, and a thin line drains along the bottom while it's still on offer. */
  action?: { label: string; run: () => void; key?: string };
  /** How long it stays up (`toastMs` by default, and shown even when toasts are Off). Hovering pauses the countdown. */
  ms?: number;
  /** A hard deadline (Undo send): the toast closes then, hovered or not, and its button stops working. */
  expiresAt?: number;
  /** Picks the icon and its colour; `icon` overrides the icon. */
  kind?: "success" | "error" | "info";
  icon?: string;
};

const KIND_ICONS = { success: "circle-check", error: "alert-circle", info: "info-circle" };

export type Toast = {
  /** New text; `restart` gives it its full time again (a merged "Archived 3 emails"). */
  setMessage: (msg: string, restart?: boolean) => void;
  close: () => void;
  readonly open: boolean;
};

let current: { el: HTMLElement; timer: number; close: () => void } | null = null;

/** Slides the toast down and out, then takes it away; at once when motion is off (no animation runs then). */
function leave(el: HTMLElement) {
  el.classList.add("leaving");
  el.inert = true;
  void Promise.all(el.getAnimations().map((a) => a.finished)).then(
    () => el.remove(),
    () => el.remove(),
  );
}

/** Settings → Notifications → "Toast duration". `null` when it's Off, where only errors still show (for 5s). */
export const toastMs = (error: boolean, seconds = settings.notifications.toastDuration) =>
  seconds ? seconds * 1000 : error ? 5000 : null;

/** The single toast at the bottom of the window. A new one replaces whatever is showing. */
export function toast(
  msg: string,
  { action, ms, expiresAt, kind = "info", icon = KIND_ICONS[kind] }: ToastOptions = {},
): Toast {
  if (ms === undefined) {
    const auto = toastMs(kind === "error");
    if (auto === null && expiresAt === undefined) return { setMessage() {}, close() {}, open: false };
    ms = auto ?? 0;
  }
  current?.close();

  // A popover, so it opens in the top layer above any open modal (composer, sheets).
  const el = document.createElement("div");
  el.className = "toast";
  el.dataset.kind = kind;
  el.popover = "manual";
  el.setAttribute("role", "status");
  el.append(Object.assign(document.createElement("i"), { className: `${iconClass(icon)} toast-icon` }));
  const text = Object.assign(document.createElement("span"), { className: "toast-text", textContent: msg });
  el.append(text);
  if (action) {
    const btn = Object.assign(document.createElement("button"), { type: "button", className: "toast-action" });
    btn.append(action.label);
    if (action.key) btn.append(Object.assign(document.createElement("kbd"), { textContent: action.key }));
    btn.onclick = () => {
      close();
      if (expiresAt === undefined || Date.now() < expiresAt) action.run();
    };
    el.append(btn);
  }
  // Only errors, which can be long and stay a while, get a close button; the rest leave on their own.
  if (kind === "error") {
    const x = Object.assign(document.createElement("button"), {
      type: "button",
      className: "toast-close",
      ariaLabel: "Dismiss",
    });
    x.innerHTML = `<i class="${iconClass("x")}" aria-hidden="true"></i>`;
    x.onclick = () => close();
    el.append(x);
  }
  // How long the action stays on offer, drawn as a line that drains (paused with the countdown on hover).
  const timer = action ? Object.assign(document.createElement("span"), { className: "toast-timer" }) : null;
  if (timer) el.append(timer);

  let closed = false;
  const state = { el, timer: 0, close };
  let deadline = 0;
  let left = ms;
  const arm = (wait: number) => {
    clearTimeout(state.timer);
    deadline = Date.now() + wait;
    state.timer = window.setTimeout(close, wait);
  };
  const restartLine = () => {
    if (!timer) return;
    timer.style.animation = "none";
    void timer.offsetWidth; // so the animation starts over
    timer.style.removeProperty("animation");
    timer.style.setProperty("--toast-ms", `${ms}ms`);
  };
  function close() {
    clearTimeout(state.timer);
    if (closed) return;
    closed = true;
    leave(el);
    if (current === state) current = null;
  }
  if (expiresAt !== undefined) {
    ms = Math.max(0, expiresAt - Date.now());
    el.classList.add("fixed-deadline");
  } else {
    el.onpointerenter = () => {
      clearTimeout(state.timer);
      left = Math.max(0, deadline - Date.now());
    };
    el.onpointerleave = () => arm(left);
  }

  document.body.append(el);
  el.showPopover();
  restartLine();
  arm(ms);
  current = state;
  return {
    setMessage: (m, restart = false) => {
      text.textContent = m;
      if (!restart) return;
      restartLine();
      left = ms;
      if (!el.matches(":hover")) arm(ms);
    },
    close,
    get open() {
      return !closed;
    },
  };
}

/** True while a toast with a button (Undo, Restart) is up, so routine messages can wait their turn. */
export const actionToastOpen = () => !!current?.el.querySelector(".toast-action");
