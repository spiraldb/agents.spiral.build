import react from "@vitejs/plugin-react";
import { readFileSync } from "node:fs";
import { defineConfig } from "vite";

// Sign-in redirects only to the origin the Application registered, so serve exactly there.
const { origin } = JSON.parse(readFileSync(new URL("./agent-traces-app.json", import.meta.url), "utf8")) as { origin: string };
const { hostname, port } = new URL(origin);
const server = { host: hostname, port: Number(port), strictPort: true };

export default defineConfig({
  plugins: [react()],
  server,
  preview: server,
  build: { target: "es2022" },
});
