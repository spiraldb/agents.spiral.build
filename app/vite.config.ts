import { appearanceBootstrapScript } from "@spiraldb/appkit";
import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";

import { THEME_STORAGE_KEY } from "./src/theme.ts";

// The page and the backend share one origin: in production nginx forwards `/api/` and `/oauth/`
// to the backend; here the dev server does. Sign-in redirects to this origin's `/oauth/callback`,
// so it must equal the backend's AGENT_TRACES_PUBLIC_ORIGIN.
const origin = new URL(process.env.AGENT_TRACES_PUBLIC_ORIGIN ?? "http://127.0.0.1:3100");
const backend = process.env.AGENT_TRACES_BACKEND ?? "http://127.0.0.1:8081";
const server = {
  host: origin.hostname,
  port: Number(origin.port),
  strictPort: true,
  proxy: { "/api/": backend, "/oauth/": backend, "/v1/": backend },
};

export default defineConfig({
  plugins: [
    react(),
    {
      // Set the stored theme in the page's head, before the bundle loads, so a dark page does not
      // flash light.
      name: "agent-traces-appearance",
      transformIndexHtml: () => [
        { tag: "script", children: appearanceBootstrapScript(THEME_STORAGE_KEY), injectTo: "head-prepend" },
      ],
    },
  ],
  server,
  preview: server,
  build: { target: "es2022" },
});
