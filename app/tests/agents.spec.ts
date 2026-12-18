import { expect, test, type Page } from "@playwright/test";

const lastExport = Date.now() - 7 * 3_600_000;
const team = { id: "team-123456", isDemo: false };
const demo = { id: "demo", name: "Sample data", isDemo: true };
const signedIn = {
  status: "signed-in",
  user: { id: "user_tester", name: "Tester", email: "tester@example.test" },
  organization: { id: "org_team", name: "Team" },
  installation: { status: "active" },
  projects: [team, demo],
};
const visitor = { status: "anonymous", projects: [demo] };

/** Answers `/session` as the app's Worker would, and the API's reads as an empty team Project and a sample. */
async function serve(page: Page, session: unknown = signedIn, access: Record<string, unknown> = { allProjects: false, configurationUrl: "https://studio.example/agents" }) {
  await page.route("**/session", (route) => route.fulfill({ json: session }));
  await page.route("**/api/**", (route) => {
    const { pathname, searchParams } = new URL(route.request().url());
    const json = (body: unknown) => route.fulfill({ json: body });
    if (pathname === "/api/viewer") return json({ isAdmin: false, access });
    if (pathname === "/api/projects/team-123456/summary") return json({ lastExportAt: null });
    if (pathname === "/api/projects/demo/summary") return json({ lastExportAt: lastExport });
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
}

test.beforeEach(async ({ page }) => serve(page));

/** Opens the sample Project, as a returning viewer who last chose it. */
async function inSample(page: Page) {
  await page.addInitScript(() => localStorage.setItem("agents.project", "demo"));
}
const sample = "/sessions";

test("A visitor sees the splash at home and can explore the demo without signing in", async ({ page }) => {
  await serve(page, visitor);
  await page.goto("/");
  await expect(page.getByRole("button", { name: "Sign in with Spiral" })).toBeVisible();
  await page.getByRole("link", { name: "Explore the demo" }).click();
  await expect(page).toHaveURL("/sessions");
  await expect(page.getByText("This is a read-only demo.")).toBeVisible();
  await expect(page.getByText("Sample session")).toBeVisible();
  await expect(page.getByRole("button", { name: "Project: Sample data" })).toBeVisible();
});

test("A demo session opens for a visitor, in its Project, from an address that names none", async ({ page }) => {
  await serve(page, visitor);
  await page.route("**/api/sessions/one?*", (route) => {
    return route.fulfill({ json: {
      project: "demo",
      rows: { session_id: ["one"], kind: ["prompt"], prompt_text: ["Fix a flaky test"], event_time: [lastExport], observed_time: [lastExport] },
      outcome: null,
    } });
  });
  await page.goto(`/sessions/one?since=${lastExport}`);
  await expect(page.getByText("Fix a flaky test").first()).toBeVisible();
  await expect(page.getByRole("button", { name: "Project: Sample data" })).toBeVisible();
  await expect(page).toHaveURL(`/sessions/one?since=${lastExport}`);
});

test("A session the Worker conceals asks a visitor to sign in", async ({ page }) => {
  await serve(page, visitor);
  await page.route("**/api/sessions/**", (route) => route.fulfill({ status: 404, json: { detail: "Not Found" } }));
  await page.goto("/sessions/private-session");
  await expect(page.getByRole("button", { name: "Sign in with Spiral" })).toBeVisible();
});

test("The app declares no icon of its own and frames its pages in SpiralApp", async ({ page }) => {
  await page.goto("/usage");
  await expect(page.locator('link[rel~="icon"]')).toHaveCount(1);
  expect(await page.locator('link[rel~="icon"]').getAttribute("href")).not.toBe("/favicon.svg");
  await expect(page).toHaveTitle("Agents | Spiral");
  await expect(page.getByRole("button", { name: "Project: team-123456" })).toBeVisible();
  await expect(page.getByRole("navigation").getByRole("link", { name: "Usage" })).toBeVisible();
});

test("Home opens Setup for a Project that has had no exports", async ({ page }) => {
  await page.goto("/");
  await expect(page).toHaveURL("/setup");
});

test("An address from before addresses were Project-free opens the page in its Project", async ({ page }) => {
  await page.goto("/projects/sample-data/sessions?range=1h");
  await expect(page).toHaveURL("/sessions?range=1h");
  await expect(page.getByRole("button", { name: "Project: Sample data" })).toBeVisible();
});

test("Setup shows missing installation scopes and checks them again after Studio approval", async ({ page }) => {
  let missingScopes = ["catalog:write", "compute:read", "compute:run"];
  await page.route("**/api/viewer", (route) => route.fulfill({ json: {
    isAdmin: false, access: { allProjects: true, missingScopes, configurationUrl: "https://studio.example/agents" },
  } }));
  await page.route("**/connect", (route) => route.fulfill({ json: {
    canManage: true, ready: false, endpoint: "https://agents.example/v1/logs", keys: [],
  } }));
  let attempts = 0;
  await page.route("**/connect/setup", (route) => {
    attempts++;
    return route.fulfill({ json: { ready: true } });
  });
  await page.goto("/setup");
  const studio = page.getByRole("link", { name: "Check Project access" });
  await expect(studio).toHaveAttribute("href", "https://studio.example/agents");
  const scopes = page.getByRole("list", { name: "Missing scopes" });
  await expect(scopes.getByRole("listitem")).toHaveText(missingScopes);

  missingScopes = [];
  await page.evaluate(() => window.dispatchEvent(new Event("focus")));
  await expect(scopes).toHaveCount(0);
  await expect(page.getByRole("button", { name: "Create the tables" })).toBeVisible();
  expect(attempts).toBe(0);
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
  await page.goto("/exposure");
  await page.getByRole("navigation").getByRole("link", { name: "Setup" }).click();
  await expect(page).toHaveURL("/setup");
  await expect(page.getByRole("button", { name: "Create the tables" })).toBeVisible();
  await expect(page.locator('[aria-current="step"]')).toHaveText("1. Project");
  expect(attempts).toBe(0);
  await expect(page.getByText(/<your agents key>/)).toHaveCount(0);
  await page.getByRole("button", { name: "Create the tables" }).click();
  await expect(page.getByRole("link", { name: "Check Project access" })).toHaveAttribute("href", "https://studio.example/agents");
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
  await page.goto("/setup");
  await expect(page.getByText("Older session")).toBeVisible();
  await page.getByRole("button", { name: "New key" }).click();
  await expect(page.getByText("Send a prompt in a new session.")).toBeVisible();
  await expect(page.getByText("Older session")).toHaveCount(0);
});

test("Sample setup offers real Projects without placeholder credentials", async ({ page }) => {
  await page.addInitScript(() => localStorage.setItem("agents.project", "demo"));
  await page.goto("/setup");
  await expect(page.getByText(/<your agents key>/)).toHaveCount(0);
  await page.getByRole("button", { name: /team-123456/ }).click();
  await expect(page).toHaveURL("/setup");
  await expect(page.getByRole("button", { name: "Project: team-123456" })).toBeVisible();
  await expect(page.getByText(/You need access/)).toBeVisible();
  await expect(page.getByRole("button", { name: "Create the tables" })).toHaveCount(0);
});

for (const path of ["exposure", "usage", "sessions"]) {
  test(path + " offers one route to Setup for unreadable events", async ({ page }) => {
    await page.goto("/" + path);
    const setup = page.getByRole("link", { name: "Set up agents" });
    await expect(setup).toHaveAttribute("href", "/setup");
    await expect(page.getByText(/events is not readable/)).toHaveCount(0);
  });
}

test("Sample data opens on the latest export and respects an explicit live range", async ({ page }) => {
  await inSample(page);
  await page.goto(sample);
  await expect(page.getByText("Sample session")).toBeVisible();
  await expect(page.getByRole("option", { name: "Latest sample" })).toHaveCount(1);
  await page.getByLabel("Time range").selectOption("15m");
  await expect(page).toHaveURL(sample + "?range=15m");
  await expect(page.getByText("Sample session")).toHaveCount(0);
});

test("A fixed demo range takes precedence over the last export", async ({ page }) => {
  await inSample(page);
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
  await page.goto("/exposure");
  await expect(page.getByText(/Cannot read the totals: Service unavailable/)).toBeVisible();
  await expect(page.getByRole("link", { name: "Set up agents" })).toHaveCount(0);
});

test("The 30-day timeline keeps labels apart as the window changes size", async ({ page }) => {
  await inSample(page);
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

const turn = {
  trace_id: "turn", root_session_id: "one", agent: "codex", user_id: null, repo: "demo",
  started_at: lastExport, ended_at: lastExport + 1000, prompt: "Fix a flaky test", response: "Done",
  tool_calls: 1, tool_failures: 0, by_meaning: true, by_words: false, alike: 1,
};

test("Search keeps the paused demo range and links to the turn", async ({ page }) => {
  await inSample(page);
  await page.route("**/api/projects/demo/traces?*", (route) => route.fulfill({ json: { mode: "hybrid", traces: [turn] } }));
  await page.goto(sample + "?repo=demo");
  const field = page.getByRole("searchbox", { name: "Search turns by meaning or words" });
  await field.fill(" unstable tests ");
  const request = page.waitForRequest("**/api/projects/demo/traces?*");
  await field.press("Enter");
  const query = new URL((await request).url()).searchParams;
  expect(query.get("q")).toBe("unstable tests");
  expect(query.get("repo")).toBe("demo");
  expect(Number(query.get("from_ms"))).toBeLessThanOrEqual(lastExport);
  expect(Number(query.get("to_ms"))).toBeGreaterThan(lastExport);
  await expect(page.getByRole("link", { name: /Fix a flaky test/ })).toHaveAttribute("href", sample + "/one?since=" + lastExport + "&trace=turn");
  await field.fill("");
  await expect(page.getByLabel("Order", { exact: true })).toBeVisible();
  await expect(page).not.toHaveURL(/[?&]q=/);
});

test("Prompt search opens the right message without a trace lookup", async ({ page }) => {
  await inSample(page);
  let traceReads = 0;
  await page.route("**/api/projects/demo/traces/**", (route) => {
    traceReads++;
    return route.fulfill({ status: 404 });
  });
  await page.route("**/api/projects/demo/traces?*", (route) => route.fulfill({ json: {
    mode: "prompts", traces: [{ ...turn, response: null, by_meaning: false, by_words: true }],
  } }));
  await page.route("**/api/sessions/one?*", (route) => route.fulfill({ json: {
    project: "demo",
    rows: {
      session_id: ["one", "one"], kind: ["prompt", "prompt"], prompt_text: ["First turn", turn.prompt],
      event_time: [lastExport - 5000, lastExport], observed_time: [lastExport - 5000, lastExport],
    }, outcome: null,
  } }));
  await page.goto(sample + "?q=fix");
  await expect(page.getByText(/Results match words in prompts only/)).toBeVisible();
  const result = page.getByRole("link", { name: /Fix a flaky test/ });
  await expect(result).not.toContainText("tool calls");
  await result.click();
  await expect(page.locator("article.is-focused")).toContainText(turn.prompt);
  expect(traceReads).toBe(0);
});

test("Word search explains the fallback and offers a new query", async ({ page }) => {
  await inSample(page);
  await page.route("**/api/projects/demo/traces?*", (route) => route.fulfill({ json: {
    mode: "words", traces: new URL(route.request().url()).searchParams.get("q") === "fix" ? [turn] : [],
  } }));
  await page.goto(sample + "?q=invalid");
  await expect(page.getByText(/Semantic search is unavailable/)).toBeVisible();
  await page.getByRole("button", { name: "fix", exact: true }).click();
  await expect(page.getByRole("link", { name: /Fix a flaky test/ })).toBeVisible();
});

test("A private Project ignores a demo search URL", async ({ page }) => {
  let searches = 0;
  await page.route("**/api/projects/team-123456/**", (route) => {
    if (route.request().url().includes("/traces")) searches++;
    return route.fulfill({ json: { total: 0, rows: {}, titles: {}, conversations: {}, offset: 0, groups: {}, sessions: {}, bucketMs: 600000 } });
  });
  await page.goto("/sessions?q=fix");
  await expect(page.getByLabel("Order", { exact: true })).toBeVisible();
  await expect(page.getByRole("searchbox", { name: /Search turns/ })).toHaveCount(0);
  expect(searches).toBe(0);
});
