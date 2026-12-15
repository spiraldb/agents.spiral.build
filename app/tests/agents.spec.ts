import { expect, test } from "@playwright/test";

const lastExport = Date.now() - 7 * 3_600_000;
const project = "/projects/team-123456";
const sample = "/projects/sample-data/sessions";

test.beforeEach(async ({ page }) => {
  await page.route("**/api/**", (route) => {
    const { pathname, searchParams } = new URL(route.request().url());
    const json = (body: unknown) => route.fulfill({ json: body });
    if (pathname === "/api/browser/session") {
      return json({ user: "tester", organization: "team", accessExpiry: Date.now() / 1000 + 600 });
    }
    if (pathname === "/api/projects") {
      return json({
        projects: [{ id: "team-123456", isDemo: false, lastExportAt: null }, { id: "demo", isDemo: true, lastExportAt: lastExport }],
        access: { allProjects: false, configurationUrl: "https://studio.example/agents" },
      });
    }
    if (pathname.startsWith("/api/projects/demo/")) {
      if (pathname.endsWith("/activity")) return json({ bucketMs: 600_000, groups: {}, sessions: {} });
      const includesExport = Number(searchParams.get("from_ms")) <= lastExport && lastExport < Number(searchParams.get("to_ms"));
      if (pathname.endsWith("/fleet")) {
        return json({
          total: includesExport ? 1 : 0,
          rows: includesExport ? { session_id: ["one"], kind: ["api_request"], event_time: [lastExport], duration_ms: [1000] } : {},
          titles: includesExport ? { root_session_id: ["one"], title: ["Sample session"] } : {},
        });
      }
      if (pathname.endsWith("/conversations")) return json({ conversations: {}, offset: 0 });
    }
    return route.fulfill({ status: 404, json: { detail: "events is not readable" } });
  });
});

test("Setup shows the next action and recovers after a failed table creation", async ({ page }) => {
  let attempts = 0;
  let keys = 0;
  await page.route("**/connect", (route) => route.fulfill({ json: {
    canManage: true, ready: attempts === 2, endpoint: "https://agents.example/v1/logs",
    keys: keys ? [{ id: "test", prefix: "agt_test", createdAt: Date.now(), createdBy: "tester", lastUsedAt: null }] : [],
  } }));
  await page.route("**/connect/setup", (route) => {
    attempts++;
    return attempts === 1
      ? route.fulfill({ status: 502, json: { detail: "The Project catalog is unavailable." } })
      : route.fulfill({ json: { ready: true } });
  });
  await page.route("**/connect/keys", (route) => {
    keys++;
    return route.fulfill({ json: { id: "test", key: "agt_test_only" } });
  });
  await page.goto(project + "/exposure");
  await page.getByRole("button", { name: "Project: team-123456" }).click();
  await page.getByRole("button", { name: /Set up agents/ }).click();
  await expect(page).toHaveURL(project + "/setup");
  await expect(page.getByRole("button", { name: "Create the tables" })).toBeVisible();
  await expect(page.locator('[aria-current="step"]')).toHaveText("1. Project");
  expect(attempts).toBe(0);
  await expect(page.getByText(/<your agents key>/)).toHaveCount(0);
  await page.getByRole("button", { name: "Create the tables" }).click();
  await expect(page.getByRole("link", { name: "Check Project access" })).toHaveAttribute("href", "https://studio.example/agents");
  await page.getByRole("button", { name: "Project: team-123456" }).click();
  await expect(page.getByRole("button", { name: /Set up agents/ })).toHaveCount(0);
  await page.keyboard.press("Escape");
  await page.getByRole("button", { name: "Try again" }).click();
  await expect(page.locator('[aria-current="step"]')).toHaveText("2. Key");
  await page.getByRole("button", { name: "New key" }).click();
  await expect(page.locator("mark")).toHaveText("agt_test_only");
  await expect(page.locator('[aria-current="step"]')).toHaveText("3. Agent");
  expect(keys).toBe(1);
});

test("A new key does not inherit activity from an older key", async ({ page }) => {
  const old = { id: "old", prefix: "agt_old", createdAt: lastExport, createdBy: "tester", lastUsedAt: Date.now() };
  const keys = [old];
  await page.route("**/connect", (route) => route.fulfill({ json: {
    canManage: true, ready: true, endpoint: "https://agents.example/v1/logs", keys,
  } }));
  await page.route("**/connect/keys", (route) => {
    keys.push({ ...old, id: "new", prefix: "agt_new", createdAt: Date.now(), lastUsedAt: 0 });
    return route.fulfill({ json: { id: "new", key: "agt_new_test_only" } });
  });
  await page.route("**/conversations?*", (route) => route.fulfill({ json: {
    conversations: { root_session_id: ["old"], title: ["Older session"], last_seen: [lastExport] },
  } }));
  await page.goto(project + "/setup");
  await expect(page.getByText("Older session")).toBeVisible();
  await page.getByRole("button", { name: "New key" }).click();
  await expect(page.getByText("Send a prompt in a new session.")).toBeVisible();
  await expect(page.getByText("Older session")).toHaveCount(0);
});

test("Sample setup offers real Projects without placeholder credentials", async ({ page }) => {
  await page.goto(sample);
  await page.getByRole("button", { name: "Project: Sample data" }).click();
  await page.getByRole("button", { name: /Set up agents/ }).click();
  await expect(page.getByText(/<your agents key>/)).toHaveCount(0);
  await page.getByRole("button", { name: /team-123456/ }).click();
  await expect(page).toHaveURL(project + "/setup");
  await expect(page.getByText(/You need access/)).toBeVisible();
  await expect(page.getByRole("button", { name: "Create the tables" })).toHaveCount(0);
});

for (const path of ["exposure", "usage", "sessions"]) {
  test(path + " offers one route to Setup for unreadable events", async ({ page }) => {
    await page.goto(project + "/" + path);
    const setup = page.getByRole("link", { name: "Set up agents" });
    await expect(setup).toHaveAttribute("href", project + "/setup");
    await expect(page.getByText(/events is not readable/)).toHaveCount(0);
  });
}

test("Sample data opens on the latest export and respects an explicit live range", async ({ page }) => {
  await page.goto(sample);
  await expect(page.getByText("Sample session")).toBeVisible();
  await expect(page.getByRole("option", { name: "Latest sample" })).toHaveCount(1);
  await page.getByLabel("Time range").selectOption("15m");
  await expect(page).toHaveURL(sample + "?range=15m");
  await expect(page.getByText("Sample session")).toHaveCount(0);
});

test("A fixed demo range takes precedence over the last export", async ({ page }) => {
  const from = lastExport - 600_000;
  const to = lastExport - 300_000;
  const fleet = page.waitForRequest("**/fleet?*");
  await page.goto(sample + `?from=${from}&to=${to}`);
  const query = new URL((await fleet).url()).searchParams;
  expect(query.get("from_ms")).toBe(String(from));
  expect(query.get("to_ms")).toBe(String(to));
  await expect(page.getByRole("option", { name: "Latest sample" })).toHaveCount(0);
});

test("A service failure does not prompt the viewer to set up the Project", async ({ page }) => {
  await page.route("**/exposure**", (route) => route.request().resourceType() === "fetch"
    ? route.fulfill({ status: 503, json: { detail: "Service unavailable" } })
    : route.fallback());
  await page.goto(project + "/exposure");
  await expect(page.getByText(/Cannot read the totals: Service unavailable/)).toBeVisible();
  await expect(page.getByRole("link", { name: "Set up agents" })).toHaveCount(0);
});

test("The 30-day timeline keeps labels apart as the window changes size", async ({ page }) => {
  await page.goto(sample + "?range=30d");
  const ticks = page.locator(".at-fleet .at-tl-tick");
  await expect(ticks.first()).toBeVisible();
  for (const width of [1280, 780, 390]) {
    await page.setViewportSize({ width, height: 800 });
    await expect.poll(() => ticks.evaluateAll((labels) => {
      const boxes = labels.map((label) => label.getBoundingClientRect());
      return boxes.length > 0 && boxes.length <= 6 && boxes.every((box, i) =>
        box.right <= window.innerWidth && (!i || box.left >= boxes[i - 1].right));
    })).toBe(true);
  }
});
