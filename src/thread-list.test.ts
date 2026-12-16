import { expect, test } from "bun:test";
import { sameThread, viewportRows } from "./thread-list";
import type { Thread } from "./core/mail";

test("the redraw snapshot detects in-place changes to every thread field", () => {
  const t: Thread = {
    account: "a",
    id: "1",
    date: 1,
    sender: "S",
    subject: "Hello",
    snippet: "Preview",
    count: 1,
    unread: false,
    starred: false,
    primary: true,
    labels: "INBOX",
    code: "123456",
  };
  const snapshot = { ...t };
  expect(sameThread(snapshot, t)).toBe(true);
  for (const key of Object.keys(t)) {
    const changed = { ...t };
    Object.assign(changed, { [key]: undefined });
    expect(sameThread(snapshot, changed)).toBe(false);
  }
});

test("deep variable-height lists measure only the viewport, buffer and binary search probes", () => {
  let reads = 0;
  let y = -225000;
  const rows = Array.from({ length: 5000 }, (_, i) => {
    const top = y;
    y += i % 3 === 0 ? 36 : 84;
    const rect = { top, bottom: y } as DOMRect;
    return {
      rect,
      getBoundingClientRect() {
        reads++;
        return rect;
      },
    };
  });
  const measured = viewportRows(rows, { top: 50, bottom: 850 } as DOMRect);
  expect(measured.map(({ li }) => li)).toEqual(rows.filter(({ rect }) => rect.bottom >= -150 && rect.top <= 1050));
  expect(reads).toBeLessThan(40);
});
