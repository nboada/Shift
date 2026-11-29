import { expect, test } from "bun:test";
import { toastMs } from "./toast";

test("toastMs: the chosen seconds for every toast; Off hides all but errors, which stay 5s", () => {
  expect(toastMs(false, 3)).toBe(3000);
  expect(toastMs(true, 15)).toBe(15000);
  expect(toastMs(false, 0)).toBeNull();
  expect(toastMs(true, 0)).toBe(5000);
});
