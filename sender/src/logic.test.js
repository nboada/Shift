import { expect, test } from "bun:test";
import { DAY, outcome } from "./logic.js";

const now = 1_000_000_000_000;

test("sent, or already gone, is done", () => {
  expect(outcome(200, now, now)).toBe("done");
  expect(outcome(404, now, now)).toBe("done");
});

test("rate limits and server errors retry for a day", () => {
  expect(outcome(429, now - 3_600_000, now)).toBe("retry");
  expect(outcome(403, now, now)).toBe("retry");
  expect(outcome(503, now - 3_600_000, now)).toBe("retry");
  expect(outcome(0, now, now)).toBe("retry");
  expect(outcome(503, now - DAY - 1, now)).toBe("fail");
});

test("anything else fails", () => {
  expect(outcome(400, now, now)).toBe("fail");
  expect(outcome(401, now, now)).toBe("fail");
});
