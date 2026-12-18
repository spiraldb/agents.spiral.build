import { exportJWK, generateKeyPair } from "jose";
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";

import type { Env } from "../src/config.ts";
import worker from "../src/index.ts";

const ORIGIN = "https://agents.example.test";
const ISSUER = "https://auth.example.test";
const API = "https://api.example.test";
const BACKEND = "https://origin.example.test";
const DEMO = "agents-demo-123456";

/** A JWT-shaped token: the Worker reads claims from tokens but never verifies them, Spiral does. */
function jwt(claims: Record<string, unknown>): string {
  const part = (value: unknown) => Buffer.from(JSON.stringify(value)).toString("base64url");
  return `${part({ alg: "none" })}.${part({ jti: crypto.randomUUID(), ...claims })}.sig`;
}

interface Platform {
  /** Every request the Worker sent, outside the Worker itself. */
  requests: { url: string; method: string; headers: Headers; body: string }[];
  installation: Record<string, unknown> | null;
  refreshRefused: boolean;
  /** The sessions each origin Project holds. */
  sessions: Record<string, string[]>;
  issued: number;
}

let platform: Platform;
let env: Env;

beforeAll(async () => {
  const { privateKey } = await generateKeyPair("ES256", { extractable: true });
  const jwk = { ...(await exportJWK(privateKey)), kid: "key-1", alg: "ES256" };
  env = {
    ASSETS: { fetch: async () => new Response("<!doctype html><title>Agents</title>", { headers: { "content-type": "text/html" } }) } as unknown as Fetcher,
    SPIRAL_AUTH_URL: ISSUER,
    SPIRAL_API_URL: API,
    SPIRAL_SCANDAL_AUDIENCE: "https://scandal.example.test",
    SPIRAL_CLIENT_ID: "app_agents",
    SPIRAL_INSTALLATION_ID: "inst_spiral",
    DEMO_PROJECTS: JSON.stringify([{ id: DEMO, name: "Sample data" }]),
    ORIGIN_URL: BACKEND,
    APP_PRIVATE_JWK: JSON.stringify(jwk),
    SESSION_SECRET: Buffer.from(crypto.getRandomValues(new Uint8Array(32))).toString("base64"),
  };
});

beforeEach(() => {
  platform = {
    requests: [],
    installation: { id: "inst_customer", applicationId: "app_agents", organizationId: "org_customer", status: "active" },
    refreshRefused: false,
    sessions: { [DEMO]: ["demo-session"], "team-project-aaaaaa": ["team-session"] },
    issued: 0,
  };
  vi.stubGlobal("fetch", async (input: RequestInfo | URL, init?: RequestInit) => {
    const request = new Request(input, init);
    const body = request.method === "GET" || request.method === "HEAD" ? "" : await request.text();
    platform.requests.push({ url: request.url, method: request.method, headers: request.headers, body });
    return respond(request, body);
  });
});

afterEach(() => vi.unstubAllGlobals());

function respond(request: Request, body: string): Response {
  const url = new URL(request.url);
  const form = new URLSearchParams(body);
  const route = `${url.origin}${url.pathname}`;
  switch (route) {
    case `${ISSUER}/.well-known/oauth-authorization-server`:
      return Response.json({
        issuer: ISSUER,
        authorization_endpoint: `${ISSUER}/oauth/authorize`,
        token_endpoint: `${ISSUER}/oauth/token`,
        userinfo_endpoint: `${ISSUER}/oauth/userinfo`,
        revocation_endpoint: `${ISSUER}/oauth/revoke`,
      });
    case `${ISSUER}/oauth/token`:
      return token(form);
    case `${ISSUER}/oauth/userinfo`:
      return Response.json({ sub: "user_ada", name: "Ada", email: "ada@example.test" });
    case `${ISSUER}/oauth/revoke`:
      return new Response(null, { status: 200 });
    case `${API}/api/apps/user/installation`:
      return Response.json({ installation: platform.installation, configurationUrl: "https://studio.example.test/apps/agents" });
    case `${API}/api/apps/user/installations/inst_customer/projects/list`:
      return Response.json({ projects: [{ id: "team-project-aaaaaa" }, { id: DEMO }, { id: "alpha-project-bbbbbb" }] });
    case `${API}/api/organizations/org_customer`:
      return Response.json({ id: "org_customer", name: "Customer" });
  }
  if (url.origin === BACKEND) {
    const match = url.pathname.match(/^\/api\/projects\/([^/]+)\/conversations\/([^/]+)$/);
    if (match) {
      const rows = platform.sessions[match[1]]?.includes(match[2]) ? [match[2]] : [];
      return Response.json({ rows: { root_session_id: rows }, outcome: null });
    }
    return Response.json({ forwarded: url.pathname, authorization: request.headers.get("authorization") });
  }
  return new Response("unexpected request", { status: 599 });
}

function token(form: URLSearchParams): Response {
  const grant = form.get("grant_type");
  const issue = (claims: Record<string, unknown>, extra: Record<string, unknown> = {}) => {
    platform.issued++;
    return Response.json({ access_token: jwt(claims), token_type: "Bearer", expires_in: 3600, ...extra });
  };
  switch (grant) {
    case "authorization_code":
      return issue({ sub: "user_ada", org_id: "org_customer", kind: "user" }, { refresh_token: "refresh-1" });
    case "refresh_token":
      if (platform.refreshRefused) return Response.json({ error: "invalid_grant" }, { status: 400 });
      return issue({ sub: "user_ada", org_id: "org_customer", kind: "user" }, { refresh_token: "refresh-2" });
    case "client_credentials":
      return issue({ sub: "app_agents", kind: "app" });
    case "urn:ietf:params:oauth:grant-type:jwt-bearer":
      return issue({ sub: form.get("client_id"), kind: "installation" });
    case "urn:ietf:params:oauth:grant-type:token-exchange":
      return issue({ kind: "demo", details: JSON.parse(form.get("authorization_details") ?? "[]") });
  }
  return Response.json({ error: "unsupported_grant_type" }, { status: 400 });
}

function call(path: string, init: RequestInit = {}): Promise<Response> {
  return worker.fetch(new Request(`${ORIGIN}${path}`, { redirect: "manual", ...init }), env, {} as ExecutionContext) as Promise<Response>;
}

/** The cookies a response sets, as a `Cookie` header, dropping the ones it clears. */
function cookiesOf(response: Response, jar = new Map<string, string>()): Map<string, string> {
  for (const line of response.headers.getSetCookie()) {
    const [pair] = line.split(";");
    const at = pair.indexOf("=");
    const name = pair.slice(0, at);
    if (/Max-Age=0\b/.test(line)) jar.delete(name);
    else jar.set(name, pair.slice(at + 1));
  }
  return jar;
}

function header(jar: Map<string, string>): string {
  return [...jar].map(([name, value]) => `${name}=${value}`).join("; ");
}

function claimsOf(authorization: string | null): Record<string, unknown> {
  return JSON.parse(Buffer.from(authorization!.replace("Bearer ", "").split(".")[1], "base64url").toString());
}

async function signIn(returnTo = "/sessions"): Promise<Map<string, string>> {
  const started = await call("/oauth/cookie/login", { method: "POST", headers: { origin: ORIGIN }, body: new URLSearchParams({ returnTo }) });
  const jar = cookiesOf(started);
  const state = new URL(started.headers.get("location")!).searchParams.get("state")!;
  const finished = await call(`/oauth/cookie/callback?code=code-1&state=${state}`, { headers: { cookie: header(jar) } });
  expect(finished.status).toBe(303);
  expect(finished.headers.get("location")).toBe(returnTo);
  return cookiesOf(finished, jar);
}

async function session(jar?: Map<string, string>) {
  const response = await call("/session", { headers: jar ? { cookie: header(jar) } : {} });
  return { response, body: (await response.json()) as Record<string, any> };
}

describe("session routes", () => {
  it("answers a visitor with the demo Projects", async () => {
    const { response, body } = await session();
    expect(response.status).toBe(200);
    expect(body).toEqual({ status: "anonymous", projects: [{ id: DEMO, name: "Sample data", isDemo: true }] });
  });

  it("starts sign-in only from the app, with PKCE, both audiences and the prompt asked for", async () => {
    const refused = await call("/oauth/cookie/login", { method: "POST", body: new URLSearchParams({ returnTo: "/" }) });
    expect(refused.status).toBe(403);
    const started = await call("/oauth/cookie/login", {
      method: "POST",
      headers: { origin: ORIGIN },
      body: new URLSearchParams({ returnTo: "/usage", prompt: "select_account" }),
    });
    expect(started.status).toBe(303);
    const location = new URL(started.headers.get("location")!);
    expect(location.origin + location.pathname).toBe(`${ISSUER}/oauth/authorize`);
    expect(location.searchParams.get("redirect_uri")).toBe(`${ORIGIN}/oauth/cookie/callback`);
    expect(location.searchParams.get("code_challenge_method")).toBe("S256");
    expect(location.searchParams.get("prompt")).toBe("select_account");
    expect(location.searchParams.getAll("resource")).toEqual([API, "https://scandal.example.test"]);
    const cookie = started.headers.getSetCookie()[0];
    expect(cookie).toMatch(/^__Host-agents_login=.*HttpOnly; SameSite=Lax; Secure$/);
  });

  it("signs in, authenticating the app with private_key_jwt, and lists the person's Projects then the demos", async () => {
    const jar = await signIn();
    const redeemed = platform.requests.find((r) => r.url === `${ISSUER}/oauth/token`)!;
    const form = new URLSearchParams(redeemed.body);
    expect(form.get("grant_type")).toBe("authorization_code");
    expect(form.get("client_assertion_type")).toBe("urn:ietf:params:oauth:client-assertion-type:jwt-bearer");
    expect(form.get("code_verifier")).toBeTruthy();
    const { body } = await session(jar);
    expect(body).toEqual({
      status: "signed-in",
      user: { id: "user_ada", name: "Ada", email: "ada@example.test" },
      organization: { id: "org_customer", name: "Customer" },
      installation: { status: "active" },
      projects: [
        { id: "alpha-project-bbbbbb", isDemo: false },
        { id: "team-project-aaaaaa", isDemo: false },
        { id: DEMO, name: "Sample data", isDemo: true },
      ],
    });
  });

  it("never returns to another origin", async () => {
    await signIn("/");
    for (const returnTo of ["https://evil.test/", "//evil.test/", "/\\evil.test"]) {
      const started = await call("/oauth/cookie/login", { method: "POST", headers: { origin: ORIGIN }, body: new URLSearchParams({ returnTo }) });
      const state = new URL(started.headers.get("location")!).searchParams.get("state")!;
      const finished = await call(`/oauth/cookie/callback?code=c&state=${state}`, { headers: { cookie: header(cookiesOf(started)) } });
      expect(finished.headers.get("location")).toBe("/");
    }
  });

  it("refuses a callback whose state does not match the sign-in it started", async () => {
    const started = await call("/oauth/cookie/login", { method: "POST", headers: { origin: ORIGIN }, body: new URLSearchParams({ returnTo: "/" }) });
    const finished = await call("/oauth/cookie/callback?code=c&state=forged", { headers: { cookie: header(cookiesOf(started)) } });
    expect(finished.status).toBe(400);
    expect(finished.headers.getSetCookie().some((c) => c.startsWith("__Host-agents_session"))).toBe(false);
  });

  it("refreshes a due access token while serving and keeps the session", async () => {
    const jar = await signIn();
    vi.useFakeTimers({ toFake: ["Date"] });
    try {
      vi.setSystemTime(Date.now() + 3600_000);
      const { response, body } = await session(jar);
      expect(body.status).toBe("signed-in");
      expect(response.headers.getSetCookie().some((c) => c.startsWith("__Host-agents_session="))).toBe(true);
      const refreshed = platform.requests.filter((r) => new URLSearchParams(r.body).get("grant_type") === "refresh_token");
      expect(refreshed).toHaveLength(1);
      expect(new URLSearchParams(refreshed[0].body).get("refresh_token")).toBe("refresh-1");
    } finally {
      vi.useRealTimers();
    }
  });

  it("ends a session whose refresh the issuer refuses, and clears its cookie", async () => {
    const jar = await signIn();
    platform.refreshRefused = true;
    vi.useFakeTimers({ toFake: ["Date"] });
    try {
      vi.setSystemTime(Date.now() + 3600_000);
      const { response, body } = await session(jar);
      expect(body).toEqual({ status: "expired", projects: [{ id: DEMO, name: "Sample data", isDemo: true }] });
      expect(response.headers.getSetCookie().some((c) => c.startsWith("__Host-agents_session=;") && c.includes("Max-Age=0"))).toBe(true);
    } finally {
      vi.useRealTimers();
    }
  });

  it("reads a cookie it did not seal as an ended session", async () => {
    const { body } = await session(new Map([["__Host-agents_session", "forged"]]));
    expect(body.status).toBe("expired");
  });

  it("names the installation an Organization still needs", async () => {
    const jar = await signIn();
    platform.installation = null;
    const { body } = await session(jar);
    expect(body.installation).toEqual({ status: "none", configurationUrl: "https://studio.example.test/apps/agents" });
    expect(body.projects).toEqual([{ id: DEMO, name: "Sample data", isDemo: true }]);
    platform.installation = { id: "inst_customer", applicationId: "app_agents", organizationId: "org_customer", status: "requested" };
    expect((await session(jar)).body.installation).toEqual({ status: "requested", configurationUrl: "https://studio.example.test/apps/agents" });
  });

  it("signs out from the app only, revoking the refresh token", async () => {
    const jar = await signIn();
    expect((await call("/oauth/cookie/logout", { method: "POST", headers: { cookie: header(jar) } })).status).toBe(403);
    const out = await call("/oauth/cookie/logout", { method: "POST", headers: { cookie: header(jar), origin: ORIGIN } });
    expect(out.status).toBe(303);
    expect(out.headers.get("location")).toBe("/");
    const revoked = platform.requests.find((r) => r.url === `${ISSUER}/oauth/revoke`)!;
    expect(new URLSearchParams(revoked.body).get("token")).toBe("refresh-1");
    expect((await session(cookiesOf(out, jar))).body.status).toBe("anonymous");
  });
});

describe("the API", () => {
  it("reads a demo Project for a visitor with the installation's token narrowed to that Project", async () => {
    const response = await call(`/api/projects/${DEMO}/activity?range=1h`);
    expect(response.status).toBe(200);
    const body = (await response.json()) as { forwarded: string; authorization: string };
    expect(body.forwarded).toBe(`/api/projects/${DEMO}/activity`);
    expect(claimsOf(body.authorization)).toMatchObject({
      kind: "demo",
      details: [{ type: "spiral:access", restrictions: [[{ resource_id: DEMO, scopes: ["projects:read", "catalog:read", "tables:read"] }]] }],
    });
    const forwarded = platform.requests.find((r) => new URL(r.url).origin === BACKEND)!;
    expect(forwarded.url).toBe(`${BACKEND}/api/projects/${DEMO}/activity?range=1h`);
    // The installation token came from the app's own token, for the publisher's installation.
    const bearer = platform.requests.find((r) => new URLSearchParams(r.body).get("grant_type") === "urn:ietf:params:oauth:grant-type:jwt-bearer")!;
    expect(new URLSearchParams(bearer.body).get("client_id")).toBe("inst_spiral");
  });

  it("conceals every other Project from a visitor, and refuses changes to a demo", async () => {
    expect((await call("/api/projects/team-project-aaaaaa/activity")).status).toBe(404);
    const write = await call(`/api/projects/${DEMO}/datasets`, { method: "POST", headers: { origin: ORIGIN, "content-type": "application/json" }, body: "{}" });
    expect(write.status).toBe(404);
    expect(platform.requests.some((r) => new URL(r.url).origin === BACKEND)).toBe(false);
  });

  it("refuses a change from another site", async () => {
    const jar = await signIn();
    const response = await call("/api/projects/team-project-aaaaaa/datasets", { method: "POST", headers: { cookie: header(jar), origin: "https://evil.test" }, body: "{}" });
    expect(response.status).toBe(403);
  });

  it("reads the person's own Projects with their own token, and never sends their cookie on", async () => {
    const jar = await signIn();
    const response = await call("/api/projects/team-project-aaaaaa/conversations?order=recent", { headers: { cookie: header(jar) } });
    const body = (await response.json()) as { authorization: string };
    expect(claimsOf(body.authorization)).toMatchObject({ kind: "user", sub: "user_ada" });
    const forwarded = platform.requests.find((r) => new URL(r.url).origin === BACKEND)!;
    expect(forwarded.headers.get("cookie")).toBeNull();
  });

  it("finds a session's Project for a visitor only among the demos", async () => {
    const found = await call("/api/sessions/demo-session?since=0");
    expect(found.status).toBe(200);
    expect(await found.json()).toMatchObject({ project: DEMO, rows: { root_session_id: ["demo-session"] } });
    expect((await call("/api/sessions/team-session?since=0")).status).toBe(404);
    expect(platform.requests.some((r) => r.url.includes("team-project-aaaaaa"))).toBe(false);
  });

  it("finds a signed-in person's session in their own Projects, the hinted one first", async () => {
    const jar = await signIn();
    const found = await call("/api/sessions/team-session?project=team-project-aaaaaa", { headers: { cookie: header(jar) } });
    expect(await found.json()).toMatchObject({ project: "team-project-aaaaaa" });
    const tried = platform.requests.filter((r) => new URL(r.url).origin === BACKEND).map((r) => new URL(r.url));
    expect(tried[0].pathname).toBe("/api/projects/team-project-aaaaaa/conversations/team-session");
    expect(tried[0].searchParams.has("project")).toBe(false);
  });

  it("forwards agents' exports to the origin without the browser's cookies", async () => {
    const response = await call("/v1/logs", { method: "POST", headers: { authorization: "Bearer at_key", cookie: "x=y" }, body: "otlp" });
    expect(response.status).toBe(200);
    const forwarded = platform.requests.find((r) => r.url === `${BACKEND}/v1/logs`)!;
    expect(forwarded.headers.get("authorization")).toBe("Bearer at_key");
    expect(forwarded.headers.get("cookie")).toBeNull();
    expect(forwarded.body).toBe("otlp");
  });

  it("serves the frontend for every other path", async () => {
    const page = await call("/sessions/some-session");
    expect(await page.text()).toContain("<title>Agents</title>");
  });
});

describe("former hostnames", () => {
  it("send the page and agents' exports to the same path on the current origin", async () => {
    const redirecting = { ...env, HOST_REDIRECTS: JSON.stringify({ "old.example.test": ORIGIN }) };
    const send = (path: string, init: RequestInit = {}) =>
      worker.fetch(new Request(`https://old.example.test${path}`, { redirect: "manual", ...init }), redirecting, {} as ExecutionContext) as Promise<Response>;
    const page = await send("/sessions/one?since=5");
    expect([page.status, page.headers.get("location")]).toEqual([308, `${ORIGIN}/sessions/one?since=5`]);
    const exported = await send("/v1/logs", { method: "POST", body: "{}" });
    expect([exported.status, exported.headers.get("location")]).toEqual([308, `${ORIGIN}/v1/logs`]);
    expect(platform.requests).toEqual([]);
    expect((await call("/sessions")).status).toBe(200);
  });
});
