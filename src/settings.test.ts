import { expect, mock, test } from "bun:test";

const invoke = mock(async () => undefined);
mock.module("@tauri-apps/api/core", () => ({ invoke }));
mock.module("@tauri-apps/api/event", () => ({ listen: async () => () => {} }));

const { DEFAULTS, applyRemoteSettings, onSettingsChange } = await import("./settings");

test("remote settings update values and listeners without saving", async () => {
  const seen: string[] = [];
  onSettingsChange((p) => seen.push(p));
  applyRemoteSettings({ appearance: { theme: "dark" }, general: { icloudSync: true } });
  const { settings: now } = await import("./settings");
  expect(now.appearance.theme).toBe("dark");
  expect(now.appearance.density).toBe(DEFAULTS.appearance.density);
  expect(now.general.icloudSync).toBe(true);
  expect(seen).toEqual(["*"]);
  await new Promise((r) => setTimeout(r, 400));
  expect(invoke).not.toHaveBeenCalled();
});
