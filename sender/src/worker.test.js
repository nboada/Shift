import { Database } from "bun:sqlite";
import { afterEach, expect, test } from "bun:test";
import worker from "./worker.js";

const schema = await Bun.file(new URL("../schema.sql", import.meta.url)).text();
const originalFetch = globalThis.fetch;
afterEach(() => {
  globalThis.fetch = originalFetch;
});

function fixture() {
  const db = new Database(":memory:");
  db.exec(schema);
  const DB = {
    prepare(sql) {
      return {
        bind(...args) {
          const query = db.query(sql);
          return {
            first: () => query.get(...args),
            all: () => ({ results: query.all(...args) }),
            run: () => ({ meta: query.run(...args) }),
          };
        },
      };
    },
    batch: db.transaction((ops) => ops.map((op) => op.run())),
  };
  const account = "fixture@example.com";
  const env = { DB, ACCOUNTS: account, TOKEN_KEY: btoa("\0".repeat(32)) };
  const job = async (method, sendAt = 1) => {
    const body = JSON.stringify({ account, draftId: "draft", refreshToken: "fixture", sendAt });
    return (await worker.fetch(new Request("https://example.invalid/jobs", { method, body }), env)).status;
  };
  const run = () => worker.scheduled(null, env);
  const forget = async () => {
    const body = JSON.stringify({ account, refreshToken: "fixture" });
    const req = new Request("https://example.invalid/accounts", { method: "DELETE", body });
    return (await worker.fetch(req, env)).json();
  };
  const sends = [];
  const started = Promise.withResolvers();
  const resume = Promise.withResolvers();
  let pause;
  globalThis.fetch = async (url) => {
    if (url.endsWith("/drafts/send")) sends.push(url);
    if (pause && url.endsWith(pause)) {
      pause = null;
      started.resolve();
      await resume.promise;
    }
    if (url.endsWith("/profile")) return Response.json({ emailAddress: account });
    if (url.endsWith("/token")) return Response.json({ access_token: "fixture" });
    if (url.endsWith("/drafts/send")) return new Response("ok", { status: response.status });
    if (url.endsWith("/drafts/draft?format=minimal")) return new Response(null, { status: response.draft });
    throw Error("Unexpected request");
  };
  const response = { status: 200, draft: 200 };
  return {
    db,
    job,
    run,
    forget,
    sends,
    response,
    async pauseAt(path) {
      pause = path;
      const done = run();
      await started.promise;
      return async () => {
        resume.resolve();
        await done;
      };
    },
  };
}

test("rescheduling and cancelling before claim prevent delivery", async () => {
  const { job, run, sends } = fixture();
  expect(await job("PUT")).toBe(204);
  expect(await job("PATCH", Date.now() + 60_000)).toBe(204);
  await run();
  expect(await job("PATCH")).toBe(204);
  expect(await job("DELETE")).toBe(204);
  await run();
  expect(sends).toHaveLength(0);
});

test("claim blocks cancellation and time changes, including after completion", async () => {
  const { job, pauseAt, sends, run, response } = fixture();
  await job("PUT");
  const resume = await pauseAt("/token");
  expect(await job("DELETE")).toBe(409);
  expect(await job("PUT")).toBe(409);
  expect(await job("PATCH")).toBe(409);
  response.draft = 404;
  await resume();
  expect(await job("DELETE")).toBe(409);
  expect(await job("PATCH")).toBe(409);
  await run();
  expect(sends).toHaveLength(1);
});

test("a delayed batch skips a claim reclaimed and released for cancellation", async () => {
  const { db, job, pauseAt, sends } = fixture();
  await job("PUT");
  const resume = await pauseAt("/token");
  db.exec("UPDATE jobs SET claimed = NULL");
  expect(await job("DELETE")).toBe(204);
  await resume();
  expect(sends).toHaveLength(0);
});

for (const status of [200, 503]) {
  test(`stale completion (${status}) cannot delete or release a newer claim`, async () => {
    const { db, job, pauseAt, response } = fixture();
    await job("PUT");
    response.status = status;
    const resume = await pauseAt("/drafts/send");
    db.exec("UPDATE jobs SET claimed = claimed + 300001");
    await resume();
    expect(db.query("SELECT claimed FROM jobs").get()?.claimed).toBeGreaterThan(Date.now());
  });
}

test("removing an account reports the jobs it dropped and takes the token", async () => {
  const { db, job, forget } = fixture();
  await job("PUT");
  expect(await forget()).toEqual({ removed: ["draft"] });
  expect(db.query("SELECT * FROM accounts").all()).toHaveLength(0);
});

test("removing an account keeps a job that is being sent, unreported", async () => {
  const { db, job, forget, pauseAt, response } = fixture();
  await job("PUT");
  response.status = 503;
  const resume = await pauseAt("/drafts/send");
  expect(await forget()).toEqual({ removed: [] });
  await resume();
  expect(db.query("SELECT * FROM accounts").all()).toHaveLength(1);
  expect(await job("DELETE")).toBe(204);
  expect(db.query("SELECT * FROM accounts").all()).toHaveLength(0);
});

for (const method of ["PATCH", "DELETE"]) {
  test(`${method} recovers a refused or never-registered draft only if Gmail still has it`, async () => {
    const { db, job, run, response } = fixture();
    for (const draft of [404, 503]) {
      response.draft = draft;
      expect(await job(method)).toBe(409);
      expect(db.query("SELECT * FROM jobs").all()).toHaveLength(0);
      expect(db.query("SELECT * FROM accounts").all()).toHaveLength(0);
    }
    response.draft = 200;
    expect(await job(method, Date.now() + 60_000)).toBe(204);
    await job("PUT");
    response.status = 400;
    await run();
    expect(db.query("SELECT * FROM accounts").all()).toHaveLength(0);
    expect(await job(method, Date.now() + 60_000)).toBe(204);
    expect(db.query("SELECT * FROM jobs").all()).toHaveLength(method === "PATCH" ? 1 : 0);
  });
}

test("a missing job claimed while Gmail is asked is not reported cancelled", async () => {
  const { db, job } = fixture();
  const inner = globalThis.fetch;
  globalThis.fetch = (url, init) => {
    if (url.endsWith("?format=minimal"))
      db.exec("INSERT INTO jobs VALUES ('fixture@example.com', 'draft', 1, 1, 1, 1)");
    return inner(url, init);
  };
  expect(await job("DELETE")).toBe(409);
});
