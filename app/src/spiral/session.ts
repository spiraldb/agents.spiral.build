import { useSyncExternalStore } from "react";

/**
 * The browser's view of its backend session. The backend holds the Spiral credentials in
 * HttpOnly cookies; the page only learns who is signed in and when the access token expires,
 * and asks the backend to renew it shortly before then.
 */
export type SessionState =
  | { status: "restoring" }
  | { status: "signed-out"; error?: string }
  | ({ status: "signed-in"; accessExpiry: number } & Omit<SessionResponse, "accessExpiry">);

/**
 * `user` and `organization` are IDs. The profile fields are present only when Spiral has them:
 * `name`, `email` and `picture` from the user's claims, and the Organization's display name and
 * uploaded avatar. `isAdmin`: the user signed in to the Organization that publishes Agents, which
 * administers it.
 */
type SessionResponse = {
  user: string;
  organization: string;
  name?: string;
  email?: string;
  picture?: string;
  organizationName?: string;
  organizationAvatarUrl?: string;
  project: string;
  accessExpiry: number;
  isAdmin: boolean;
};

/** What Spiral asks while signing in: `select_account` chooses the Organization again. */
export type SignInPrompt = "consent" | "select_account";

const RENEW_BEFORE_MS = 60_000;

class Session {
  private state: SessionState = { status: "restoring" };
  private readonly listeners = new Set<() => void>();
  private timer: ReturnType<typeof setTimeout> | undefined;
  private restoring: Promise<void> | undefined;

  getState = (): SessionState => this.state;

  subscribe = (listener: () => void): (() => void) => {
    this.listeners.add(listener);
    return () => this.listeners.delete(listener);
  };

  private set(state: SessionState): void {
    this.state = state;
    for (const listener of this.listeners) listener();
  }

  /** Read the session, renewing its access token when it is due; one request at a time. */
  restore = (): Promise<void> => {
    this.restoring ??= this.read().finally(() => (this.restoring = undefined));
    return this.restoring;
  };

  private async read(): Promise<void> {
    clearTimeout(this.timer);
    const response = await fetch("/api/browser/session", { credentials: "same-origin", cache: "no-store" });
    if (response.status === 401 || response.status === 403) {
      this.set({ status: "signed-out" });
      return;
    }
    if (!response.ok) {
      // Keep the page; try again shortly.
      this.timer = setTimeout(() => void this.restore(), 10_000);
      return;
    }
    const body = (await response.json()) as SessionResponse;
    this.set({ status: "signed-in", ...body, accessExpiry: body.accessExpiry * 1000 });
    const renewIn = Math.max(5_000, body.accessExpiry * 1000 - Date.now() - RENEW_BEFORE_MS);
    this.timer = setTimeout(() => void this.restore(), renewIn);
  }

  /** Start sign-in: the backend redirects to Spiral and back to `returnTo`. */
  signIn(returnTo = window.location.pathname, prompt?: SignInPrompt): void {
    const form = document.createElement("form");
    form.method = "POST";
    form.action = "/oauth/cookie/login";
    const input = document.createElement("input");
    input.type = "hidden";
    input.name = "return_to";
    input.value = returnTo;
    form.append(input);
    if (prompt) {
      const asked = document.createElement("input");
      asked.type = "hidden";
      asked.name = "prompt";
      asked.value = prompt;
      form.append(asked);
    }
    document.body.append(form);
    form.submit();
  }

  async signOut(): Promise<void> {
    await fetch("/api/browser/session", { method: "DELETE", credentials: "same-origin" });
    clearTimeout(this.timer);
    this.set({ status: "signed-out" });
  }
}

export const session = new Session();
window.addEventListener("focus", () => void session.restore());

export function useSession(): SessionState {
  return useSyncExternalStore(session.subscribe, session.getState);
}

export class ApiError extends Error {
  constructor(
    readonly status: number,
    message: string,
  ) {
    super(message);
  }
}

/** A same-origin JSON request to the backend, renewing the session once on a 401. */
export async function api<T>(path: string, init?: RequestInit & { signal?: AbortSignal }): Promise<T> {
  for (let attempt = 0; ; attempt++) {
    const response = await fetch(path, {
      ...init,
      credentials: "same-origin",
      cache: "no-store",
      headers: { "content-type": "application/json", ...init?.headers },
    });
    if (response.status === 401 && attempt === 0) {
      await session.restore();
      if (session.getState().status === "signed-in") continue;
    }
    if (!response.ok) {
      const detail = await response.json().then((body: { detail?: string }) => body.detail, () => undefined);
      throw new ApiError(response.status, detail ?? `${response.status} ${response.statusText}`);
    }
    return (await response.json()) as T;
  }
}
