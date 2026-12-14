export const DAY = 86_400_000;

/** What to do with a job after Gmail answered `status` (0: no answer). `firstTry` is when it was first tried. */
export function outcome(status, firstTry, now) {
  if ((status >= 200 && status < 300) || status === 404) return "done";
  // 403 is how Gmail also reports rate limits (rateLimitExceeded); a real refusal still fails after a day.
  const transient = status === 0 || status === 403 || status === 429 || status >= 500;
  return transient && now - firstTry < DAY ? "retry" : "fail";
}
