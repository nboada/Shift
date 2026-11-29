import { defineConfig, mergeConfig } from "vite";
import base from "../vite.config";

export default defineConfig(async (env) =>
  mergeConfig(await base(env), {
    server: { host: "0.0.0.0", allowedHosts: ["macmini"] },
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
        void smoke(mail, () => { drawn = 1000; renderThreads(); });
      `
          );
        },
        configureServer(server) {
          server.ws.on("shift:smoke-result", (result) => {
            server.config.logger.info("SHIFT_DEMO_RESULT " + JSON.stringify(result));
          });
        },
      },
    ],
  }),
);
