// Sends Shift's Send later emails while the Mac is off: Shift registers (account, Gmail draft id, time) with the
// account's refresh token, and a cron every minute asks Gmail to send each draft that's due. Sending a saved draft
// is idempotent (a second try gets 404), so the Mac can keep sending too.
import { outcome } from "./logic.js";

const GMAIL = "https://gmail.googleapis.com/gmail/v1/users/me";
const STALE_CLAIM = 5 * 60_000;

export default {
  async fetch(req, env) {
    const { pathname } = new URL(req.url);
    let body;
    try {
      body = await req.json();
    } catch {
      return new Response("Bad body", { status: 400 });
    }
    const account = String(body.account ?? "").toLowerCase();
    const token = body.refreshToken;
    if (!account || typeof token !== "string") return new Response("Bad body", { status: 400 });
    if (req.method === "PUT" && pathname === "/jobs") return putJob(env, account, token, body);
    if (req.method === "DELETE" && pathname === "/jobs") {
      if (!(await owns(env, account, token))) return new Response("Unauthorized", { status: 401 });
      await env.DB.prepare("DELETE FROM jobs WHERE account = ? AND draft_id = ?")
        .bind(account, String(body.draftId))
        .run();
      return new Response(null, { status: 204 });
    }
    if (req.method === "DELETE" && pathname === "/accounts") {
      if (!(await owns(env, account, token))) return new Response("Unauthorized", { status: 401 });
      await env.DB.batch([
        env.DB.prepare("DELETE FROM jobs WHERE account = ?").bind(account),
        env.DB.prepare("DELETE FROM accounts WHERE email = ?").bind(account),
      ]);
      return new Response(null, { status: 204 });
    }
    return new Response("Not found", { status: 404 });
  },

  async scheduled(_event, env) {
    const now = Date.now();
    const { results } = await env.DB.prepare(
      `UPDATE jobs SET claimed = ?1, attempts = attempts + 1, first_try = COALESCE(first_try, ?1)
       WHERE send_at <= ?1 AND (claimed IS NULL OR claimed < ?2) RETURNING *`,
    )
      .bind(now, now - STALE_CLAIM)
      .all();
    const tokens = new Map();
    for (const job of results) {
      if (!tokens.has(job.account)) tokens.set(job.account, await accessFor(env, job.account));
      const { access, status: tokenStatus } = tokens.get(job.account);
      let status = tokenStatus;
      if (access) {
        status = await fetch(`${GMAIL}/drafts/send`, {
          method: "POST",
          headers: { authorization: `Bearer ${access}`, "content-type": "application/json" },
          body: JSON.stringify({ id: job.draft_id }),
        }).then(
          (r) => r.status,
          () => 0,
        );
      }
      const next = outcome(status, job.first_try, now);
      if (next === "retry") {
        await env.DB.prepare("UPDATE jobs SET claimed = NULL WHERE account = ? AND draft_id = ?")
          .bind(job.account, job.draft_id)
          .run();
        continue;
      }
      await env.DB.prepare("DELETE FROM jobs WHERE account = ? AND draft_id = ?").bind(job.account, job.draft_id).run();
      if (next === "fail" && access) await notify(access, job.account, status).catch(() => {});
    }
  },
};

async function putJob(env, account, token, body) {
  const sendAt = Number(body.sendAt);
  if (!body.draftId || !Number.isFinite(sendAt)) return new Response("Bad body", { status: 400 });
  if (!(await verified(env, account, token))) return new Response("Unauthorized", { status: 401 });
  await env.DB.batch([
    env.DB.prepare(
      `INSERT INTO accounts (email, token_enc, token_hash) VALUES (?1, ?2, ?3)
       ON CONFLICT (email) DO UPDATE SET token_enc = ?2, token_hash = ?3`,
    ).bind(account, await encrypt(env, token), await sha256(token)),
    env.DB.prepare(
      `INSERT INTO jobs (account, draft_id, send_at) VALUES (?1, ?2, ?3)
       ON CONFLICT (account, draft_id) DO UPDATE SET send_at = ?3, claimed = NULL, attempts = 0, first_try = NULL`,
    ).bind(account, String(body.draftId), sendAt),
  ]);
  return new Response(null, { status: 204 });
}

/** The token is the only credential: it must be an allowed account's, as Gmail itself confirms. */
async function verified(env, account, token) {
  const allowed = String(env.ACCOUNTS ?? "")
    .toLowerCase()
    .split(",")
    .map((s) => s.trim());
  if (!allowed.includes(account)) return false;
  const access = await refresh(env, token).catch(() => null);
  const profile = access && (await fetch(`${GMAIL}/profile`, { headers: { authorization: `Bearer ${access}` } }));
  return !!profile?.ok && String((await profile.json()).emailAddress).toLowerCase() === account;
}

/** The stored token, or (after signing in again) any token Gmail confirms is the account's. */
async function owns(env, account, token) {
  const row = await env.DB.prepare("SELECT token_hash FROM accounts WHERE email = ?").bind(account).first();
  return !row || row.token_hash === (await sha256(token)) || verified(env, account, token);
}

/** `{access}`, or the status to treat the job as having got: 401 when the token is gone or revoked, 0 (retry) when
 * Google couldn't be asked. */
async function accessFor(env, account) {
  const row = await env.DB.prepare("SELECT token_enc FROM accounts WHERE email = ?").bind(account).first();
  if (!row) return { status: 401 };
  try {
    return { access: await refresh(env, await decrypt(env, row.token_enc)) };
  } catch (e) {
    return { status: e.revoked ? 401 : 0 };
  }
}

async function refresh(env, refreshToken) {
  const r = await fetch("https://oauth2.googleapis.com/token", {
    method: "POST",
    body: new URLSearchParams({
      client_id: env.GOOGLE_CLIENT_ID,
      client_secret: env.GOOGLE_CLIENT_SECRET,
      refresh_token: refreshToken,
      grant_type: "refresh_token",
    }),
  });
  if (!r.ok) {
    const e = new Error(`token refresh failed: ${r.status}`);
    e.revoked = r.status === 400 || r.status === 401;
    throw e;
  }
  return (await r.json()).access_token;
}

async function notify(access, account, status) {
  const mime = [
    `To: ${account}`,
    "Subject: Shift couldn't send a scheduled email",
    "Content-Type: text/plain; charset=utf-8",
    "",
    `Gmail refused a Send later email (status ${status || "no answer"}). It's still in your Drafts; open it there and send it yourself.`,
  ].join("\r\n");
  const raw = btoa(String.fromCharCode(...new TextEncoder().encode(mime)))
    .replaceAll("+", "-")
    .replaceAll("/", "_")
    .replace(/=+$/, "");
  await fetch(`${GMAIL}/messages/send`, {
    method: "POST",
    headers: { authorization: `Bearer ${access}`, "content-type": "application/json" },
    body: JSON.stringify({ raw }),
  });
}

async function sha256(text) {
  const d = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(text));
  return [...new Uint8Array(d)].map((b) => b.toString(16).padStart(2, "0")).join("");
}

const key = (env) =>
  crypto.subtle.importKey("raw", Uint8Array.from(atob(env.TOKEN_KEY), (c) => c.charCodeAt(0)), "AES-GCM", false, [
    "encrypt",
    "decrypt",
  ]);

async function encrypt(env, text) {
  const iv = crypto.getRandomValues(new Uint8Array(12));
  const ct = new Uint8Array(
    await crypto.subtle.encrypt({ name: "AES-GCM", iv }, await key(env), new TextEncoder().encode(text)),
  );
  return btoa(String.fromCharCode(...iv, ...ct));
}

async function decrypt(env, stored) {
  const bytes = Uint8Array.from(atob(stored), (c) => c.charCodeAt(0));
  const pt = await crypto.subtle.decrypt({ name: "AES-GCM", iv: bytes.slice(0, 12) }, await key(env), bytes.slice(12));
  return new TextDecoder().decode(pt);
}
