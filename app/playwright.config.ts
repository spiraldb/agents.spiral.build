import { defineConfig } from "@playwright/test";

// The tests answer the backend's routes themselves, so the dev server runs alone on its own port.
const port = 3198;
const baseURL = `http://127.0.0.1:${port}`;

export default defineConfig({
  testDir: "tests",
  use: { baseURL, screenshot: "only-on-failure" },
  webServer: {
    command: `npx vite --port ${port} --strictPort`,
    url: baseURL,
  },
});
