import { spawn } from "node:child_process";
import { createInterface } from "node:readline";

const config = {
  identifier: "au.com.talkk.shift.smoketest",
  build: { beforeDevCommand: "bun run dev --config scripts/demo-smoke.config.ts" },
};
const child = spawn("bun", ["run", "demo", "--config", JSON.stringify(config)], {
  detached: true,
  stdio: ["ignore", "pipe", "pipe"],
});
let passed = false;
let finished = false;

function stop() {
  if (finished) return;
  finished = true;
  if (child.pid) {
    try {
      process.kill(-child.pid, "SIGINT");
    } catch (error) {
      if (!(error instanceof Error && "code" in error && error.code === "ESRCH")) throw error;
    }
  }
}
const timeout = setTimeout(() => {
  console.error("Timed out waiting for the native demo.");
  stop();
}, 180_000);
process.on("SIGINT", stop);
process.on("SIGTERM", stop);
for (const output of [child.stdout, child.stderr]) {
  createInterface({ input: output }).on("line", (line) => {
    console.log(line);
    const marker = "SHIFT_DEMO_RESULT ";
    if (!line.startsWith(marker)) return;
    try {
      passed = JSON.parse(line.slice(marker.length)).pass === true;
    } finally {
      stop();
    }
  });
}
child.on("close", () => {
  clearTimeout(timeout);
  process.exitCode = passed ? 0 : 1;
});
