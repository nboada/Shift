import { defineConfig, mergeConfig, type Plugin } from "vite";
import base from "../vite.config";

export default defineConfig(async (env) =>
  mergeConfig(await base(env), {
    plugins: [
      {
        name: "fixture-mailbox-smoke",
        apply: "serve",
        enforce: "pre",
        transform(source, id) {
          if (!id.endsWith("/src/main.ts")) return;
          return (
            source +
            `
        import { smoke } from "/scripts/demo-smoke.ts";
        void smoke(mail, compose, (size) => { drawn = size; renderThreads(); });
      `
          );
        },
        configureServer(server) {
          server.ws.on("shift:smoke-result", (result) => {
            server.config.logger.info("SHIFT_DEMO_RESULT " + JSON.stringify(result));
          });
        },
      } satisfies Plugin,
    ],
  }),
);
