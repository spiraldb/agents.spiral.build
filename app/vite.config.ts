import { appearanceBootstrapScript } from "@spiraldb/appkit";
import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";

import { STORAGE_KEY } from "./src/storage.ts";

// The Worker serves the page, the session routes and the API on one origin. In development
// `wrangler dev` runs it (http://127.0.0.1:8787) and this server forwards everything that is not
// the page to it, so sign-in returns to the Worker's callback.
const worker = process.env.AGENTS_WORKER ?? "http://127.0.0.1:8787";
const server = {
  host: "127.0.0.1",
  port: 3100,
  strictPort: true,
  // A key starting with ^ is a pattern: `/session` alone, not the `/sessions` pages.
  proxy: { "/api/": worker, "/oauth/": worker, "^/session(\\?|$)": worker, "/v1/": worker },
};

export default defineConfig({
  plugins: [
    react(),
    {
      // Set the stored theme in the page's head, before the bundle loads, so a dark page does not
      // flash light.
      name: "agents-appearance",
      transformIndexHtml: () => [
        { tag: "script", children: appearanceBootstrapScript(`${STORAGE_KEY}.theme`), injectTo: "head-prepend" },
      ],
    },
  ],
  server,
  preview: server,
  build: { target: "es2022" },
});
