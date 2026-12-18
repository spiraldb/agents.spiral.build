/**
 * Spiral as the Worker sees it: the issuer, where the person signs in with the authorization code
 * flow as a confidential client (`private_key_jwt`); the app's own credentials, which mint the
 * narrowed tokens that read demo Projects; and the few platform reads `/session` needs.
 */
import * as oidc from "openid-client";
import { decodeJwt, importJWK } from "jose";

import { DEMO_SCOPES, SIGN_IN_SCOPES, type Config, type DemoProject } from "./config.ts";

const TOKEN_EXCHANGE = "urn:ietf:params:oauth:grant-type:token-exchange";
const JWT_BEARER = "urn:ietf:params:oauth:grant-type:jwt-bearer";
const ACCESS_TOKEN_TYPE = "urn:ietf:params:oauth:token-type:access_token";
/** Renew a machine token this long before it expires. */
const RENEW_MARGIN_MS = 60_000;

export interface Issued {
  accessToken: string;
  refreshToken?: string;
  /** When the access token expires, in milliseconds since the epoch. */
  expiresAt: number;
  /** The ID token's claims, when the response carried one. */
  claims?: Record<string, unknown>;
}

const issuers = new Map<string, Promise<oidc.Configuration>>();

/** The issuer's metadata with the app's client authentication, discovered once per isolate. */
export function issuer(config: Config): Promise<oidc.Configuration> {
  let found = issuers.get(config.issuer);
  if (!found) {
    found = discover(config);
    // A failed discovery is tried again by the next request.
    found.catch(() => issuers.delete(config.issuer));
    issuers.set(config.issuer, found);
  }
  return found;
}

async function discover(config: Config): Promise<oidc.Configuration> {
  const { kid, alg } = config.privateJwk;
  if (!kid || !alg) throw new Error("APP_PRIVATE_JWK must name its kid and alg");
  const key = (await importJWK(config.privateJwk, alg)) as CryptoKey;
  const url = new URL(config.issuer);
  return oidc.discovery(url, config.clientId, { token_endpoint_auth_method: "private_key_jwt" }, oidc.PrivateKeyJwt({ key, kid }), {
    // Spiral publishes RFC 8414 metadata.
    algorithm: "oauth2",
    execute: url.protocol === "http:" ? [oidc.allowInsecureRequests] : [],
  });
}

function resources(config: Config): URLSearchParams {
  const params = new URLSearchParams();
  for (const resource of config.resources) params.append("resource", resource);
  return params;
}

function issued(response: oidc.TokenEndpointResponse & oidc.TokenEndpointResponseHelpers): Issued {
  return {
    accessToken: response.access_token,
    refreshToken: response.refresh_token,
    expiresAt: Date.now() + (response.expires_in ?? 300) * 1000,
    claims: response.id_token ? (response.claims() as Record<string, unknown> | undefined) : undefined,
  };
}

/** Where the person's browser goes to sign in, and the checks the callback needs. */
export async function authorizationUrl(config: Config, callback: string, prompt: string | undefined): Promise<{ url: URL; state: string; verifier: string }> {
  const configuration = await issuer(config);
  const verifier = oidc.randomPKCECodeVerifier();
  const state = oidc.randomState();
  const params = resources(config);
  params.set("redirect_uri", callback);
  params.set("scope", SIGN_IN_SCOPES);
  params.set("state", state);
  params.set("code_challenge", await oidc.calculatePKCECodeChallenge(verifier));
  params.set("code_challenge_method", "S256");
  if (prompt === "select_account" || prompt === "consent") params.set("prompt", prompt);
  return { url: oidc.buildAuthorizationUrl(configuration, params), state, verifier };
}

/** Redeems the callback's code. */
export async function redeem(config: Config, callbackUrl: URL, checks: { state: string; verifier: string }, callback: string): Promise<Issued> {
  const configuration = await issuer(config);
  const params = resources(config);
  params.set("redirect_uri", callback);
  const response = await oidc.authorizationCodeGrant(configuration, callbackUrl, { expectedState: checks.state, pkceCodeVerifier: checks.verifier }, params);
  return issued(response);
}

/** A new access token from the refresh token. The issuer rotates it, with a grace period for concurrent refreshes. */
export async function refresh(config: Config, refreshToken: string): Promise<Issued> {
  const response = await oidc.refreshTokenGrant(await issuer(config), refreshToken, resources(config));
  return { ...issued(response), refreshToken: response.refresh_token ?? refreshToken };
}

export async function revoke(config: Config, refreshToken: string): Promise<void> {
  const configuration = await issuer(config);
  if (!configuration.serverMetadata().revocation_endpoint) return;
  await oidc.tokenRevocation(configuration, refreshToken, { token_type_hint: "refresh_token" });
}

export interface Profile {
  sub: string;
  name?: string;
  email?: string;
  picture?: string;
}

export async function userinfo(config: Config, accessToken: string): Promise<Profile> {
  const info = await oidc.fetchUserInfo(await issuer(config), accessToken, oidc.skipSubjectCheck);
  const text = (value: unknown) => (typeof value === "string" && value ? value : undefined);
  const sub = text(info.sub) ?? (typeof info.sub === "number" ? String(info.sub) : undefined);
  if (!sub) throw new Error("the token names no user");
  return { sub, name: text(info.name), email: text(info.email), picture: text(info.picture) };
}

/** The Organization a token signs in to, from its `org_id` claim. */
export function organizationOf(accessToken: string, claims?: Record<string, unknown>): string | undefined {
  const fromClaims = claims?.org_id;
  if (typeof fromClaims === "string" && fromClaims) return fromClaims;
  try {
    const org = decodeJwt(accessToken).org_id;
    return typeof org === "string" && org ? org : undefined;
  } catch {
    return undefined;
  }
}

// --- The app's own credentials -------------------------------------------------------------

interface Cached {
  token: string;
  expiresAt: number;
}

const machineTokens = new Map<string, Promise<Cached>>();

/** A token from `mint`, kept until a minute before it expires; a failed mint is retried next time. */
async function cached(key: string, mint: () => Promise<Cached>): Promise<string> {
  const found = machineTokens.get(key);
  if (found) {
    const token = await found.catch(() => undefined);
    if (token && token.expiresAt - RENEW_MARGIN_MS > Date.now()) return token.token;
    // Another request may have started a new one meanwhile.
    const current = machineTokens.get(key);
    if (current && current !== found) return (await current).token;
  }
  const minted = mint();
  machineTokens.set(key, minted);
  minted.catch(() => {
    if (machineTokens.get(key) === minted) machineTokens.delete(key);
  });
  return (await minted).token;
}

async function tokenRequest(config: Config, form: URLSearchParams): Promise<Cached> {
  const configuration = await issuer(config);
  const endpoint = configuration.serverMetadata().token_endpoint;
  if (!endpoint) throw new Error("the issuer names no token endpoint");
  const response = await fetch(endpoint, { method: "POST", body: form, headers: { accept: "application/json" } });
  const body = (await response.json().catch(() => ({}))) as { access_token?: string; expires_in?: number; error?: string; error_description?: string };
  if (!response.ok || !body.access_token) {
    throw new Error(`the issuer refused the ${form.get("grant_type")} grant: ${body.error ?? response.status} ${body.error_description ?? ""}`.trim());
  }
  return { token: body.access_token, expiresAt: Date.now() + (body.expires_in ?? 300) * 1000 };
}

/** The Application's own token, from its private key (`client_credentials`, `private_key_jwt`). */
function applicationToken(config: Config): Promise<string> {
  return cached(`app:${config.clientId}`, async () => {
    const configuration = await issuer(config);
    const response = await oidc.clientCredentialsGrant(configuration, resources(config));
    return { token: response.access_token, expiresAt: Date.now() + (response.expires_in ?? 300) * 1000 };
  });
}

/** The app's own installation's token: the Application's token as a JWT-bearer grant for the installation. */
function installationToken(config: Config): Promise<string> {
  return cached(`installation:${config.installationId}`, async () => {
    const form = resources(config);
    form.set("grant_type", JWT_BEARER);
    form.set("client_id", config.installationId);
    form.set("assertion", await applicationToken(config));
    return tokenRequest(config, form);
  });
}

/**
 * A token that reads one demo Project and nothing else: the installation's token, exchanged for
 * one restricted to that Project and to read scopes (ADR 087). It takes an entry of the configured
 * list, never a request's value, so no request can mint a token for any other Project.
 */
export function demoToken(config: Config, project: DemoProject): Promise<string> {
  if (!config.demoProjects.includes(project)) throw new Error("only a configured demo Project is read with the installation");
  return cached(`demo:${project.id}`, async () => {
    const form = resources(config);
    form.set("grant_type", TOKEN_EXCHANGE);
    form.set("subject_token", await installationToken(config));
    form.set("subject_token_type", ACCESS_TOKEN_TYPE);
    form.set("authorization_details", JSON.stringify([{ type: "spiral:access", restrictions: [[{ resource_id: project.id, scopes: DEMO_SCOPES }]] }]));
    return tokenRequest(config, form);
  });
}

// --- Platform reads for /session ------------------------------------------------------------

export interface UserInstallation {
  id: string;
  applicationId: string;
  organizationId: string;
  status: string;
}

async function platform<T>(config: Config, token: string, method: "GET" | "POST", path: string, body?: unknown): Promise<T> {
  const response = await fetch(`${config.apiUrl}${path}`, {
    method,
    headers: { authorization: `Bearer ${token}`, accept: "application/json", ...(body === undefined ? {} : { "content-type": "application/json" }) },
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  if (!response.ok) throw new Error(`${method} ${path} answered ${response.status}`);
  return (await response.json()) as T;
}

/** This app's installation in the person's Organization, and where an owner sets it up. */
export async function userInstallation(config: Config, token: string): Promise<{ installation?: UserInstallation; configurationUrl?: string }> {
  const found = await platform<{ installation?: UserInstallation | null; configurationUrl?: string | null }>(config, token, "GET", "/api/apps/user/installation");
  return { installation: found.installation ?? undefined, configurationUrl: found.configurationUrl ?? undefined };
}

/** The Projects that both the person and the installation reach. */
export async function installationProjects(config: Config, token: string, installationId: string): Promise<string[]> {
  const ids: string[] = [];
  let pageToken: string | undefined;
  for (let page = 0; page < 20; page++) {
    const found = await platform<{ projects: { id: string }[]; nextPageToken?: string | null }>(config, token, "POST", `/api/apps/user/installations/${encodeURIComponent(installationId)}/projects/list`, {
      pageSize: 100,
      ...(pageToken ? { pageToken } : {}),
    });
    ids.push(...found.projects.map((project) => project.id));
    pageToken = found.nextPageToken ?? undefined;
    if (!pageToken) break;
  }
  return ids;
}

/** The Organization's display name and avatar; the account menu does without them when the read fails. */
export async function organizationProfile(config: Config, token: string, organizationId: string): Promise<{ name?: string; avatarUrl?: string }> {
  try {
    const found = await platform<{ name?: string | null; avatarUrl?: string | null }>(config, token, "GET", `/api/organizations/${encodeURIComponent(organizationId)}`);
    return { name: found.name ?? undefined, avatarUrl: found.avatarUrl ?? undefined };
  } catch {
    return {};
  }
}
