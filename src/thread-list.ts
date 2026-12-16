import type { Thread } from "./core/mail";

// A refresh can replace objects, and optimistic edits can mutate them in place.
export function sameThread(a: Thread, b: Thread) {
  return (
    a.id === b.id &&
    a.account === b.account &&
    a.subject === b.subject &&
    a.sender === b.sender &&
    a.snippet === b.snippet &&
    a.date === b.date &&
    a.count === b.count &&
    a.unread === b.unread &&
    a.starred === b.starred &&
    a.primary === b.primary &&
    a.labels === b.labels &&
    a.code === b.code
  );
}

export function viewportRows<T extends { getBoundingClientRect(): DOMRect }>(
  rows: ArrayLike<T>,
  { top, bottom }: DOMRect,
) {
  let lo = 0;
  let hi = rows.length;
  while (lo < hi) {
    const mid = (lo + hi) >>> 1;
    if (rows[mid].getBoundingClientRect().bottom < top - 200) lo = mid + 1;
    else hi = mid;
  }
  const visible = [];
  for (let i = lo; i < rows.length; i++) {
    const li = rows[i];
    const rect = li.getBoundingClientRect();
    if (rect.top > bottom + 200) break;
    visible.push({ li, rect });
  }
  return visible;
}
