import { defineConfig } from "@playwright/test";

const baseURL = "http://127.0.0.1:3198";

export default defineConfig({
  testDir: "tests",
  use: { baseURL, screenshot: "only-on-failure" },
  webServer: {
    command: "npm run dev",
    env: { AGENT_TRACES_PUBLIC_ORIGIN: baseURL },
    url: baseURL,
  },
});
