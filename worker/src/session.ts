/**
 * The session routes appkit's `SpiralApp` expects, and the session every other route reads.
 *
 * The session is one sealed cookie holding the person's access and refresh tokens, who they are
 * and their Organization. Nothing stores sessions, so any Cloudflare location serves any person.
 * Whichever route finds the access token due refreshes it and sets the cookie again; the page
 * renews nothing itself.
 */
import * as oidc from "openid-client";

import { config, type Config, type DemoProject, type Env } from "./config.ts";
import { clearChunked, cookieName, open, readChunked, readCookies, seal, serialize, writeChunked } from "./cookies.ts";
import * as spiral from "./spiral.ts";

/** One sign-in lasts at most a week, however often its tokens refresh. */
const SESSION_LIFETIME_S = 7 * 24 * 3600;
/** Refresh an access token this long before it expires, so a request never carries a dying one. */
const REFRESH_MARGIN_MS = 60_000;
const LOGIN_LIFETIME_S = 600;
const SESSION_PURPOSE = "agents-session";
const LOGIN_PURPOSE = "agents-login";

/** What the session cookie holds. */
export interface StoredSession {
  accessToken: string;
  refreshToken?: string;
  /** When the access token expires, in milliseconds. */
  accessExpiresAt: number;
  /** When the sign-in ends, in seconds, whatever refreshes. */
  endsAt: number;
  user: spiral.Profile;
  organization: { id: string; name?: string; avatarUrl?: string };
}

interface PendingLogin {
  state: string;
  verifier: string;
  returnTo: string;
}

/** The session a request carries: none, one that ended (whose cookie the response clears), or a live one. */
export type RequestSession =
  | { status: "anonymous"; setCookies: string[] }
  | { status: "expired"; setCookies: string[] }
  | { status: "signed-in"; session: StoredSession; setCookies: string[] };

export function isSecure(request: Request): boolean {
  return new URL(request.url).protocol === "https:";
}

function sessionCookie(request: Request): string {
  return cookieName("agents_session", isSecure(request));
}

function loginCookie(request: Request): string {
  return cookieName("agents_login", isSecure(request));
}

function callbackUrl(request: Request): string {
  return `${new URL(request.url).origin}/oauth/cookie/callback`;
}

/** Whether a state-changing request came from the app's own pages. The cookie is `SameSite=Lax`, so this is the CSRF check. */
export function isSameOrigin(request: Request): boolean {
  return request.headers.get("origin") === new URL(request.url).origin;
}

/** A same-origin path to return to after sign-in, or `/`. */
export function safeReturnTo(value: unknown): string {
  if (typeof value !== "string" || !value.startsWith("/") || value.startsWith("//") || value.startsWith("/\\")) return "/";
  return value;
}

/**
 * The request's session, refreshing its access token when it is due. A refresh the issuer
 * refuses ends the session; an issuer that cannot be reached throws, so the caller answers 503
 * rather than signing the person out.
 */
export async function readSession(env: Env, request: Request): Promise<RequestSession> {
  const cfg = config(env);
  const cookies = readCookies(request);
  const name = sessionCookie(request);
  const sealed = readChunked(cookies, name);
  if (!sealed) return { status: "anonymous", setCookies: [] };
  const ended = (): RequestSession => ({ status: "expired", setCookies: clearChunked(cookies, name, isSecure(request)) });
  const session = await open<StoredSession>(cfg.sessionKey, SESSION_PURPOSE, sealed);
  if (!session) return ended();
  if (session.accessExpiresAt - REFRESH_MARGIN_MS > Date.now()) return { status: "signed-in", session, setCookies: [] };
  if (!session.refreshToken) return ended();
  let renewed: StoredSession;
  try {
    renewed = await renew(cfg, session);
  } catch (error) {
    if (isRefusal(error)) return ended();
    throw error;
  }
  return { status: "signed-in", session: renewed, setCookies: await writeSession(cfg, request, cookies, renewed) };
}

/** Whether the issuer refused a grant, as opposed to failing to answer. */
function isRefusal(error: unknown): boolean {
  return error instanceof oidc.ResponseBodyError || (error instanceof Error && /token names no user|changed account/.test(error.message));
}

async function renew(cfg: Config, session: StoredSession): Promise<StoredSession> {
  const issued = await spiral.refresh(cfg, session.refreshToken!);
  // Renewing picks up a changed name or picture; a token for someone else ends the session.
  const user = await spiral.userinfo(cfg, issued.accessToken);
  const organization = spiral.organizationOf(issued.accessToken, issued.claims) ?? session.organization.id;
  if (user.sub !== session.user.sub || organization !== session.organization.id) throw new Error("the refresh token signed in a changed account");
  return {
    ...session,
    accessToken: issued.accessToken,
    refreshToken: issued.refreshToken,
    accessExpiresAt: Math.min(issued.expiresAt, session.endsAt * 1000),
    user,
  };
}

async function writeSession(cfg: Config, request: Request, cookies: Map<string, string>, session: StoredSession): Promise<string[]> {
  const sealed = await seal(cfg.sessionKey, SESSION_PURPOSE, { ...session }, session.endsAt);
  return writeChunked(cookies, sessionCookie(request), sealed, { secure: isSecure(request), maxAge: session.endsAt - Date.now() / 1000 });
}

function redirect(location: string, setCookies: string[]): Response {
  const headers = new Headers({ location, "cache-control": "no-store" });
  for (const cookie of setCookies) headers.append("set-cookie", cookie);
  return new Response(null, { status: 303, headers });
}

/** `POST /oauth/cookie/login`: `returnTo` and `prompt` from appkit's `signIn()`; sends the browser to Spiral. */
export async function login(env: Env, request: Request): Promise<Response> {
  if (!isSameOrigin(request)) return new Response("Sign in from the app.", { status: 403 });
  const form = await request.formData().catch(() => new FormData());
  const prompt = form.get("prompt");
  const cfg = config(env);
  const { url, state, verifier } = await spiral.authorizationUrl(cfg, callbackUrl(request), typeof prompt === "string" ? prompt : undefined);
  const pending: PendingLogin = { state, verifier, returnTo: safeReturnTo(form.get("returnTo")) };
  const sealed = await seal(cfg.sessionKey, LOGIN_PURPOSE, { ...pending }, Math.floor(Date.now() / 1000) + LOGIN_LIFETIME_S);
  return redirect(url.href, [serialize(loginCookie(request), sealed, { secure: isSecure(request), maxAge: LOGIN_LIFETIME_S })]);
}

function failedSignIn(setCookies: string[], status = 400): Response {
  const headers = new Headers({ "content-type": "text/html; charset=utf-8", "cache-control": "no-store" });
  for (const cookie of setCookies) headers.append("set-cookie", cookie);
  return new Response("<!doctype html><p>Spiral sign-in could not be completed.</p><p><a href='/'>Back to Agents</a></p>", { status, headers });
}

/** `GET /oauth/cookie/callback`: redeems the code, seals the session and returns to the page sign-in started from. */
export async function callback(env: Env, request: Request): Promise<Response> {
  const cfg = config(env);
  const cookies = readCookies(request);
  const secure = isSecure(request);
  const clearLogin = serialize(loginCookie(request), "", { secure, maxAge: 0 });
  const pending = await open<PendingLogin>(cfg.sessionKey, LOGIN_PURPOSE, cookies.get(loginCookie(request)));
  const url = new URL(request.url);
  if (!pending) return failedSignIn([clearLogin]);
  // The person declined, or Spiral could not sign them in: back to where they were, still a visitor.
  if (url.searchParams.has("error")) return redirect(pending.returnTo, [clearLogin]);
  let session: StoredSession;
  try {
    const issued = await spiral.redeem(cfg, url, pending, callbackUrl(request));
    const user = await spiral.userinfo(cfg, issued.accessToken);
    const organizationId = spiral.organizationOf(issued.accessToken, issued.claims) ?? (await spiral.userInstallation(cfg, issued.accessToken)).installation?.organizationId;
    if (!organizationId) throw new Error("the token names no Organization");
    const organization = { id: organizationId, ...(await spiral.organizationProfile(cfg, issued.accessToken, organizationId)) };
    const endsAt = Math.floor(Date.now() / 1000) + (issued.refreshToken ? SESSION_LIFETIME_S : Math.floor((issued.expiresAt - Date.now()) / 1000));
    session = { accessToken: issued.accessToken, refreshToken: issued.refreshToken, accessExpiresAt: issued.expiresAt, endsAt, user, organization };
  } catch (error) {
    // The name and message only: an error from the token endpoint can carry the request it failed.
    console.error("sign-in failed", error instanceof Error ? `${error.name}: ${error.message}` : "unknown error");
    return failedSignIn([clearLogin]);
  }
  return redirect(pending.returnTo, [clearLogin, ...(await writeSession(cfg, request, cookies, session))]);
}

/** `POST /oauth/cookie/logout`: clears the cookie, revokes the refresh token and goes home. */
export async function logout(env: Env, request: Request): Promise<Response> {
  if (!isSameOrigin(request)) return new Response("Sign out from the app.", { status: 403 });
  const cfg = config(env);
  const cookies = readCookies(request);
  const name = sessionCookie(request);
  const session = await open<StoredSession>(cfg.sessionKey, SESSION_PURPOSE, readChunked(cookies, name));
  if (session?.refreshToken) {
    // The cookie goes whatever the issuer says; an unrevoked grant expires with its lifetime.
    await spiral.revoke(cfg, session.refreshToken).catch((error) => console.error("revoking the refresh token failed", error));
  }
  return redirect("/", clearChunked(cookies, name, isSecure(request)));
}

/** appkit's `SessionProject`. */
export interface SessionProject {
  id: string;
  name?: string;
  isDemo: boolean;
}

function demoProjects(demos: readonly DemoProject[]): SessionProject[] {
  return demos.map((demo) => ({ id: demo.id, ...(demo.name ? { name: demo.name } : {}), isDemo: true }));
}

/** The Projects a signed-in person can open: their own that the installation reaches, sorted, then the demos. */
export async function ownProjects(cfg: Config, session: StoredSession, installationId: string): Promise<string[]> {
  const demos = new Set(cfg.demoProjects.map((demo) => demo.id));
  const ids = await spiral.installationProjects(cfg, session.accessToken, installationId);
  return [...new Set(ids)].filter((id) => !demos.has(id)).sort();
}

/** `GET /session`: appkit's `SessionResponse`, with status 200 whatever the session's state. */
export async function sessionRoute(env: Env, request: Request): Promise<Response> {
  const cfg = config(env);
  let current: RequestSession;
  let body: unknown;
  try {
    current = await readSession(env, request);
    body = await describe(cfg, current);
  } catch (error) {
    console.error("reading the session failed", error);
    return Response.json({ detail: "Spiral could not be reached." }, { status: 503, headers: { "cache-control": "no-store" } });
  }
  const headers = new Headers({ "cache-control": "no-store" });
  for (const cookie of current.setCookies) headers.append("set-cookie", cookie);
  return Response.json(body, { headers });
}

async function describe(cfg: Config, current: RequestSession): Promise<unknown> {
  const demos = demoProjects(cfg.demoProjects);
  if (current.status !== "signed-in") return { status: current.status, projects: demos };
  const { session } = current;
  const { installation, configurationUrl } = await spiral.userInstallation(cfg, session.accessToken);
  const ours = installation && installation.applicationId === cfg.clientId ? installation : undefined;
  const active = ours?.status === "active";
  const own = active ? await ownProjects(cfg, session, ours.id) : [];
  const withSetUp = configurationUrl ? { configurationUrl } : {};
  const installationState = active
    ? { status: "active" }
    : ours?.status === "requested" || ours?.status === "suspended"
      ? { status: ours.status, ...withSetUp }
      : { status: "none", ...withSetUp };
  return {
    status: "signed-in",
    user: {
      id: session.user.sub,
      ...(session.user.name ? { name: session.user.name } : {}),
      ...(session.user.email ? { email: session.user.email } : {}),
      ...(session.user.picture ? { picture: session.user.picture } : {}),
    },
    organization: session.organization,
    installation: installationState,
    projects: [...own.map((id) => ({ id, isDemo: false })), ...demos],
  };
}
