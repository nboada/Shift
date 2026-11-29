import { expect, test } from "bun:test";
import { toastMs } from "./toast";

test("toastMs: the setting for toasts with Undo, half of it (at least 4s) for the rest, 8s and 4s when automatic", () => {
  expect(toastMs(true, 0)).toBe(8000);
  expect(toastMs(false, 0)).toBe(4000);
  expect(toastMs(true, 8)).toBe(8000);
  expect(toastMs(false, 8)).toBe(4000);
  expect(toastMs(false, 30)).toBe(15000);
  expect(toastMs(true, 4)).toBe(4000);
  expect(toastMs(false, 4)).toBe(4000);
});
