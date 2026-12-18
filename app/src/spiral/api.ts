/**
 * Same-origin JSON requests to the app's API. The backend reads the session cookie, uses the
 * Spiral credential it holds and keeps the session fresh, so the page holds no token and renews
 * nothing.
 */

export class ApiError extends Error {
  constructor(
    readonly status: number,
    message: string,
  ) {
    super(message);
  }
}

/** Called when the API answers 401, so `SpiralApp` reads the session again and shows that it ended. */
let onUnauthorized: () => void = () => {};

export function setUnauthorizedHandler(handler: () => void): void {
  onUnauthorized = handler;
}

export async function api<T>(path: string, init?: RequestInit & { signal?: AbortSignal }): Promise<T> {
  const response = await fetch(path, {
    ...init,
    credentials: "same-origin",
    cache: "no-store",
    headers: { "content-type": "application/json", ...init?.headers },
  });
  if (response.status === 401) onUnauthorized();
  if (!response.ok) {
    const detail = await response.json().then((body: { detail?: string }) => body.detail, () => undefined);
    throw new ApiError(response.status, detail ?? `${response.status} ${response.statusText}`);
  }
  return (await response.json()) as T;
}
