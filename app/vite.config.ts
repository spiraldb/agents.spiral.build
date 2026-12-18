import { appearanceBootstrapScript } from "@spiraldb/appkit";
import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";

import { STORAGE_KEY } from "./src/storage.ts";

// The backend serves the session routes and the API; nginx puts them on the page's origin. In
// development this server forwards everything that is not the page to the backend
// (http://127.0.0.1:8081), so sign-in returns to the backend's callback.
const backend = process.env.AGENTS_BACKEND ?? "http://127.0.0.1:8081";
const server = {
  host: "127.0.0.1",
  port: 3100,
  strictPort: true,
  // A key starting with ^ is a pattern: `/session` alone, not the `/sessions` pages.
  proxy: { "/api/": backend, "/oauth/": backend, "^/session(\\?|$)": backend, "/v1/": backend },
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
