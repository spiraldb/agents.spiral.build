/**
 * The Worker's configuration: `wrangler.jsonc` vars and two secrets. Everything Spiral-specific is
 * here, so the session and proxy modules read typed values and never `env` directly.
 */

export interface Env {
  /** The built frontend (Workers Static Assets). */
  ASSETS: Fetcher;
  /** The OAuth issuer, exactly as its metadata names it, such as `https://auth.spiraldb.com`. */
  SPIRAL_AUTH_URL: string;
  /** The Spiral API the session's tokens are for. */
  SPIRAL_API_URL: string;
  /** ScanDAL's audience, when it differs from the API: the origin's scans need it on every token. */
  SPIRAL_SCANDAL_AUDIENCE?: string;
  /** The Application's ID, which is its OAuth client ID. */
  SPIRAL_CLIENT_ID: string;
  /** The app's own installation, in the Organization that publishes it and its demo Projects. */
  SPIRAL_INSTALLATION_ID: string;
  /** JSON: the demo Projects, `[{"id": "...", "name": "Sample data"}]`, in the publisher's Organization. */
  DEMO_PROJECTS: string;
  /** The Rust origin that runs the scans, ingest and the replayer. */
  ORIGIN_URL: string;
  /**
   * JSON: former hostnames and the origin each now redirects to, such as
   * `{"agent-traces.spiral.build": "https://agents.spiral.build"}`. Optional.
   */
  HOST_REDIRECTS?: string;
  /** Secret: the Application's private JWK, with its `kid` and `alg`. */
  APP_PRIVATE_JWK: string;
  /** Secret: 32 random bytes in base64, which seal the session cookie. */
  SESSION_SECRET: string;
}

export interface DemoProject {
  id: string;
  name?: string;
}

export interface Config {
  issuer: string;
  apiUrl: string;
  /** Every audience a token must carry: the API, then ScanDAL when it is another. */
  resources: string[];
  clientId: string;
  installationId: string;
  demoProjects: readonly DemoProject[];
  originUrl: string;
  privateJwk: JsonWebKey & { kid?: string; alg?: string };
  sessionKey: Uint8Array;
}

/**
 * Sign-in asks for these: the profile for the account menu, and the scopes the installation
 * needs to create a Project's tables and run its folds. Spiral proposes the installation's grant
 * from them. The Worker and the origin use the person's token only to read and to check.
 */
export const SIGN_IN_SCOPES = "openid profile email projects:read catalog:read catalog:write tables:read tables:write compute:read compute:run";

/** What an anonymous or demo reader may do in a demo Project (ADR 087 restriction). */
export const DEMO_SCOPES = ["projects:read", "catalog:read", "tables:read"];

const configs = new WeakMap<Env, Config>();

export function config(env: Env): Config {
  let found = configs.get(env);
  if (!found) {
    found = parse(env);
    configs.set(env, found);
  }
  return found;
}

function parse(env: Env): Config {
  const apiUrl = required(env, "SPIRAL_API_URL").replace(/\/+$/, "");
  const scandal = env.SPIRAL_SCANDAL_AUDIENCE?.trim();
  const resources = [apiUrl, ...(scandal && scandal !== apiUrl ? [scandal] : [])];
  const sessionKey = Uint8Array.from(atob(required(env, "SESSION_SECRET")), (c) => c.charCodeAt(0));
  if (sessionKey.length !== 32) throw new Error("SESSION_SECRET must be 32 random bytes in base64");
  const demoProjects = JSON.parse(required(env, "DEMO_PROJECTS")) as DemoProject[];
  if (!Array.isArray(demoProjects) || demoProjects.some((p) => typeof p?.id !== "string" || !p.id)) {
    throw new Error('DEMO_PROJECTS must be a JSON list of {"id", "name"}');
  }
  return {
    issuer: required(env, "SPIRAL_AUTH_URL"),
    apiUrl,
    resources,
    clientId: required(env, "SPIRAL_CLIENT_ID"),
    installationId: required(env, "SPIRAL_INSTALLATION_ID"),
    demoProjects,
    originUrl: required(env, "ORIGIN_URL").replace(/\/+$/, ""),
    privateJwk: JSON.parse(required(env, "APP_PRIVATE_JWK")),
    sessionKey,
  };
}

function required(env: Env, name: keyof Env): string {
  const value = env[name];
  if (typeof value !== "string" || !value.trim()) throw new Error(`set ${name}`);
  return value.trim();
}
