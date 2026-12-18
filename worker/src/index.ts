/**
 * Agents' Worker: the app's only public entry point. It serves the built frontend, the session
 * routes appkit's `SpiralApp` expects, and the app's API, which it forwards to the Rust origin
 * with the credential each request may use. The browser never holds a Spiral token.
 */
import { Hono } from "hono";

import type { Env } from "./config.ts";
import { api, otlp } from "./proxy.ts";
import { callback, login, logout, sessionRoute } from "./session.ts";

const app = new Hono<{ Bindings: Env }>();

const redirects = new WeakMap<Env, Record<string, string>>();

// A former hostname sends every request, the page's and agents' exports alike, to the same path on
// the current origin. 308 keeps an export's method and body.
app.use("*", async (c, next) => {
  let hosts = redirects.get(c.env);
  if (!hosts) {
    hosts = c.env.HOST_REDIRECTS ? (JSON.parse(c.env.HOST_REDIRECTS) as Record<string, string>) : {};
    redirects.set(c.env, hosts);
  }
  const url = new URL(c.req.url);
  const target = hosts[url.hostname];
  if (!target) return next();
  return c.redirect(new URL(url.pathname + url.search, target).toString(), 308);
});

app.post("/oauth/cookie/login", (c) => login(c.env, c.req.raw));
app.get("/oauth/cookie/callback", (c) => callback(c.env, c.req.raw));
app.post("/oauth/cookie/logout", (c) => logout(c.env, c.req.raw));
app.get("/session", (c) => sessionRoute(c.env, c.req.raw));
app.all("/api/*", (c) => api(c.env, c.req.raw));
app.post("/v1/*", (c) => otlp(c.env, c.req.raw));
// Everything else is the frontend: a file, or the page for one of its routes.
app.all("*", (c) => c.env.ASSETS.fetch(c.req.raw));

export default app;
