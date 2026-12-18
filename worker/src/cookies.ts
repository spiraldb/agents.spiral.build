/**
 * Sealed cookies: a JWE (`dir`, `A256GCM`) under the Worker's session secret, so the browser can
 * neither read nor change what the Worker keeps in them. A value too long for one cookie is split
 * across numbered ones, since two Spiral tokens can pass a browser's 4 KiB limit.
 */
import { EncryptJWT, jwtDecrypt, type JWTPayload } from "jose";

/** The most a cookie's value holds, under the 4096 bytes browsers keep for a whole cookie. */
const CHUNK = 3800;
/** At most this many chunks: 30 KiB, far above any session. */
const MAX_CHUNKS = 8;

export async function seal(key: Uint8Array, purpose: string, value: JWTPayload, expiresAt: number): Promise<string> {
  return new EncryptJWT(value)
    .setProtectedHeader({ alg: "dir", enc: "A256GCM", typ: purpose })
    .setIssuedAt()
    .setExpirationTime(expiresAt)
    .encrypt(key);
}

/** The sealed value, or undefined when it is missing, forged, sealed for another purpose or expired. */
export async function open<T>(key: Uint8Array, purpose: string, sealed: string | undefined): Promise<T | undefined> {
  if (!sealed) return undefined;
  try {
    const { payload, protectedHeader } = await jwtDecrypt(sealed, key, { contentEncryptionAlgorithms: ["A256GCM"], keyManagementAlgorithms: ["dir"] });
    return protectedHeader.typ === purpose ? (payload as T) : undefined;
  } catch {
    return undefined;
  }
}

export interface CookieOptions {
  secure: boolean;
  maxAge: number;
}

/** The request's cookies by name. */
export function readCookies(request: Request): Map<string, string> {
  const found = new Map<string, string>();
  for (const part of (request.headers.get("cookie") ?? "").split(";")) {
    const at = part.indexOf("=");
    if (at < 1) continue;
    found.set(part.slice(0, at).trim(), part.slice(at + 1).trim());
  }
  return found;
}

/** A host-only name, so a sibling subdomain can neither set nor read it, when served over HTTPS. */
export function cookieName(base: string, secure: boolean): string {
  return secure ? `__Host-${base}` : base;
}

/** The value of cookie `name`, joined from its chunks. */
export function readChunked(cookies: Map<string, string>, name: string): string | undefined {
  const single = cookies.get(name);
  if (single) return single;
  let joined = "";
  for (let i = 0; i < MAX_CHUNKS; i++) {
    const chunk = cookies.get(`${name}.${i}`);
    if (chunk === undefined) break;
    joined += chunk;
  }
  return joined || undefined;
}

/**
 * `Set-Cookie` headers that store `value` under `name`, in chunks when it is long, and clear the
 * chunks or the single cookie that it no longer uses.
 */
export function writeChunked(cookies: Map<string, string>, name: string, value: string, options: CookieOptions): string[] {
  const headers: string[] = [];
  if (value.length <= CHUNK) {
    headers.push(serialize(name, value, options));
    for (let i = 0; i < MAX_CHUNKS; i++) if (cookies.has(`${name}.${i}`)) headers.push(serialize(`${name}.${i}`, "", { ...options, maxAge: 0 }));
    return headers;
  }
  const count = Math.ceil(value.length / CHUNK);
  if (count > MAX_CHUNKS) throw new Error("the session is too large to keep in cookies");
  for (let i = 0; i < count; i++) headers.push(serialize(`${name}.${i}`, value.slice(i * CHUNK, (i + 1) * CHUNK), options));
  for (let i = count; i < MAX_CHUNKS; i++) if (cookies.has(`${name}.${i}`)) headers.push(serialize(`${name}.${i}`, "", { ...options, maxAge: 0 }));
  if (cookies.has(name)) headers.push(serialize(name, "", { ...options, maxAge: 0 }));
  return headers;
}

/** `Set-Cookie` headers that clear `name` and all its chunks the request carried. */
export function clearChunked(cookies: Map<string, string>, name: string, secure: boolean): string[] {
  const headers = [serialize(name, "", { secure, maxAge: 0 })];
  for (let i = 0; i < MAX_CHUNKS; i++) if (cookies.has(`${name}.${i}`)) headers.push(serialize(`${name}.${i}`, "", { secure, maxAge: 0 }));
  return headers;
}

/** An `HttpOnly`, `SameSite=Lax` cookie for the whole origin: the callback arrives as a top-level GET. */
export function serialize(name: string, value: string, { secure, maxAge }: CookieOptions): string {
  return `${name}=${value}; Path=/; Max-Age=${Math.max(0, Math.floor(maxAge))}; HttpOnly; SameSite=Lax${secure ? "; Secure" : ""}`;
}
