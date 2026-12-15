import { useEffect, useState } from "react";

import { ApiError } from "../spiral/session.ts";

/** A read a page waits on: what it got, or why it failed, and how long it took. A ready read
 * marked `isStale` is the previous key's answer, shown while the current key's read runs. */
export type Loaded<T> =
  | { status: "loading" }
  | { status: "ready"; value: T; ms: number; isStale?: boolean }
  | { status: "error"; error: string; httpStatus?: number };

/** How long a read's answer serves other pages that ask the same, such as Overview, Models and
 * Tools, which draw from one read of the range. */
const FRESH_MS = 60_000;
const answers = new Map<string, { at: number; read: Promise<{ value: unknown; ms: number }> }>();

function shared<T>(key: string, load: () => Promise<T>): Promise<{ value: T; ms: number }> {
  const now = Date.now();
  for (const [k, entry] of answers) if (now - entry.at > FRESH_MS) answers.delete(k);
  const found = answers.get(key);
  if (found) return found.read as Promise<{ value: T; ms: number }>;
  const started = performance.now();
  const read = load().then((value) => ({ value, ms: performance.now() - started }));
  answers.set(key, { at: now, read });
  read.catch(() => answers.delete(key));
  return read;
}

/**
 * The answer to `load`, read again whenever `key` changes; pages that ask with the same key within
 * a minute share one read. Undefined `key` reads nothing. With `keepPrevious`, a new key's read
 * shows the previous answer, marked stale, until it arrives: for a re-read of the same content,
 * such as another range, not for other content.
 */
export function useLoad<T>(key: string | undefined, load: () => Promise<T>, { keepPrevious = false } = {}): Loaded<T> {
  const [state, setState] = useState<{ key?: string; loaded: Loaded<T> }>({ loaded: { status: "loading" } });
  useEffect(() => {
    if (key === undefined) return;
    let current = true;
    setState((prev) => ({ key, loaded: keepPrevious && prev.loaded.status === "ready" ? { ...prev.loaded, isStale: true } : { status: "loading" } }));
    shared(key, load).then(
      ({ value, ms }) => current && setState({ key, loaded: { status: "ready", value, ms } }),
      (e: unknown) => current && setState({
        key,
        loaded: {
          status: "error",
          error: e instanceof Error ? e.message : String(e),
          httpStatus: e instanceof ApiError ? e.status : undefined,
        },
      }),
    );
    return () => {
      current = false;
    };
    // `load` reads what `key` names.
  }, [key]);
  if (state.key === key) return state.loaded;
  return keepPrevious && state.loaded.status === "ready" ? { ...state.loaded, isStale: true } : { status: "loading" };
}

/** JSON columns, as the backend sends a table, as one object per row. */
export function rowsOf(columns: Record<string, unknown[]>): Record<string, unknown>[] {
  const names = Object.keys(columns);
  const count = names.length ? columns[names[0]].length : 0;
  return Array.from({ length: count }, (_, i) => Object.fromEntries(names.map((name) => [name, columns[name][i]])));
}

export const num = (value: unknown): number | undefined => (typeof value === "number" && Number.isFinite(value) ? value : undefined);
export const str = (value: unknown): string | undefined => (typeof value === "string" && value.length > 0 ? value : undefined);
