/**
 * The app's API, forwarded to the Rust origin with the credential each request may use. The
 * origin holds no session: it runs whatever it is asked with the bearer token the Worker attaches,
 * and Spiral decides what that token may read.
 *
 * - A demo Project is read with the app's installation token narrowed to that Project and to read
 *   scopes, for visitors and signed-in people alike, and only with reads.
 * - Any other Project is read with the person's own token. A visitor asking for one gets the same
 *   404 as for a Project that does not exist, and the page shows the sign-in screen.
 * - `GET /api/sessions/{id}` finds a session's Project, which its URL does not name.
 */
import { config, type Config, type DemoProject, type Env } from "./config.ts";
import { isSameOrigin, ownProjects, readSession, type RequestSession } from "./session.ts";
import * as spiral from "./spiral.ts";

/** Routes under a demo Project that act for the signed-in person, not the demo's readers: the load generator. */
const PERSONAL_ROUTES = new Set(["replayer"]);

/** Who a forwarded request acts as. */
type Credential = { kind: "user"; token: string } | { kind: "demo"; project: DemoProject };

function notFound(setCookies: string[] = []): Response {
  return withCookies(Response.json({ detail: "Not Found" }, { status: 404 }), setCookies);
}

function withCookies(response: Response, setCookies: string[]): Response {
  const headers = new Headers(response.headers);
  headers.set("cache-control", "private, no-store");
  headers.set("referrer-policy", "no-referrer");
  for (const cookie of setCookies) headers.append("set-cookie", cookie);
  return new Response(response.body, { status: response.status, statusText: response.statusText, headers });
}

async function token(cfg: Config, credential: Credential): Promise<string> {
  return credential.kind === "user" ? credential.token : spiral.demoToken(cfg, credential.project);
}

/** Forwards `request` to the origin's `path` with the credential's token; nothing else of the browser's goes along. */
async function forward(cfg: Config, request: Request, path: string, credential: Credential): Promise<Response> {
  const url = new URL(request.url);
  const headers = new Headers({ authorization: `Bearer ${await token(cfg, credential)}`, accept: "application/json" });
  const type = request.headers.get("content-type");
  if (type) headers.set("content-type", type);
  const hasBody = request.method !== "GET" && request.method !== "HEAD";
  return fetch(`${cfg.originUrl}${path}${url.search}`, streaming({ method: request.method, headers, body: hasBody ? request.body : undefined }));
}

/** The credential for one Project, or none when the request may not use it. */
function credentialFor(cfg: Config, current: RequestSession, project: string, route: string, method: string): Credential | undefined {
  const demo = cfg.demoProjects.find((entry) => entry.id === project);
  if (demo && !PERSONAL_ROUTES.has(route)) return method === "GET" || method === "HEAD" ? { kind: "demo", project: demo } : undefined;
  return current.status === "signed-in" ? { kind: "user", token: current.session.accessToken } : undefined;
}

/** `/api/*`. */
export async function api(env: Env, request: Request): Promise<Response> {
  const cfg = config(env);
  const isRead = request.method === "GET" || request.method === "HEAD";
  if (!isRead && !isSameOrigin(request)) return Response.json({ detail: "Changes must come from the app." }, { status: 403 });
  let current: RequestSession;
  try {
    current = await readSession(env, request);
  } catch (error) {
    console.error("reading the session failed", error);
    return Response.json({ detail: "Spiral could not be reached." }, { status: 503 });
  }
  const { pathname } = new URL(request.url);
  const parts = pathname.split("/").slice(2).map(decodeURIComponent);
  try {
    // /api/projects/{project}/{route}/...
    if (parts[0] === "projects" && parts.length >= 3) {
      const credential = credentialFor(cfg, current, parts[1], parts[2], request.method);
      if (!credential) return notFound(current.setCookies);
      return withCookies(await forward(cfg, request, pathname, credential), current.setCookies);
    }
    // /api/sessions/{id}
    if (parts[0] === "sessions" && parts.length === 2 && isRead) {
      return withCookies(await locateSession(cfg, request, current, parts[1]), current.setCookies);
    }
    // The person's own routes: what they may do in the app, and new Projects.
    if ((parts[0] === "viewer" && parts.length === 1) || parts[0] === "new-projects") {
      if (current.status !== "signed-in") return withCookies(Response.json({ detail: "Sign in with Spiral." }, { status: 401 }), current.setCookies);
      return withCookies(await forward(cfg, request, pathname, { kind: "user", token: current.session.accessToken }), current.setCookies);
    }
  } catch (error) {
    console.error("forwarding failed", error);
    return withCookies(Response.json({ detail: "The app's backend could not be reached." }, { status: 502 }), current.setCookies);
  }
  return notFound(current.setCookies);
}

/**
 * One session, from whichever of the request's Projects holds it: `?project=` first, the one the
 * page has open, then the person's own Projects and the demos. A visitor looks only in the demos,
 * so a session elsewhere answers 404, as if it did not exist. The answer names its Project.
 */
async function locateSession(cfg: Config, request: Request, current: RequestSession, id: string): Promise<Response> {
  const url = new URL(request.url);
  const hint = url.searchParams.get("project");
  url.searchParams.delete("project");
  const forwarded = new Request(url, request);
  const installation = current.status === "signed-in" ? await installationOf(cfg, current) : "";
  const own = installation && current.status === "signed-in" ? await ownProjects(cfg, current.session, installation) : [];
  const candidates = [...own, ...cfg.demoProjects.map((demo) => demo.id)];
  if (hint && candidates.includes(hint)) candidates.unshift(...candidates.splice(candidates.indexOf(hint), 1));
  for (const project of candidates) {
    const credential = credentialFor(cfg, current, project, "conversations", "GET");
    if (!credential) continue;
    const response = await forward(cfg, forwarded, `/api/projects/${encodeURIComponent(project)}/conversations/${encodeURIComponent(id)}`, credential);
    if (response.status === 404 || response.status === 403) continue;
    if (!response.ok) return response;
    const body = (await response.json()) as { rows?: Record<string, unknown[]> };
    const rows = Object.values(body.rows ?? {})[0] ?? [];
    if (rows.length > 0) return Response.json({ ...body, project });
  }
  return notFound();
}

/** The person's active installation of this app, whose Projects they can open; "" when there is none. */
async function installationOf(cfg: Config, current: Extract<RequestSession, { status: "signed-in" }>): Promise<string> {
  const { installation } = await spiral.userInstallation(cfg, current.session.accessToken);
  return installation && installation.applicationId === cfg.clientId && installation.status === "active" ? installation.id : "";
}

/** `/v1/*`: agents' OTLP exports, authenticated by their ingest keys, which the origin checks. */
export async function otlp(env: Env, request: Request): Promise<Response> {
  const cfg = config(env);
  const url = new URL(request.url);
  const headers = new Headers(request.headers);
  headers.delete("cookie");
  return fetch(`${cfg.originUrl}${url.pathname}${url.search}`, streaming({ method: request.method, headers, body: request.body }));
}

/** A request that streams its body on: Workers does without saying so, other runtimes need `duplex`. */
function streaming(init: RequestInit): RequestInit {
  return { ...init, duplex: "half" } as RequestInit;
}
