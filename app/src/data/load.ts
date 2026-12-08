import { useEffect, useState } from "react";

/** A read a page waits on: what it got, or why it failed, and how long it took. */
export type Loaded<T> =
  | { status: "loading" }
  | { status: "ready"; value: T; ms: number }
  | { status: "error"; error: string };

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
 * a minute share one read. Undefined `key` reads nothing.
 */
export function useLoad<T>(key: string | undefined, load: () => Promise<T>): Loaded<T> {
  const [state, setState] = useState<{ key?: string; loaded: Loaded<T> }>({ loaded: { status: "loading" } });
  useEffect(() => {
    if (key === undefined) return;
    let current = true;
    setState({ key, loaded: { status: "loading" } });
    shared(key, load).then(
      ({ value, ms }) => current && setState({ key, loaded: { status: "ready", value, ms } }),
      (e: unknown) => current && setState({ key, loaded: { status: "error", error: e instanceof Error ? e.message : String(e) } }),
    );
    return () => {
      current = false;
    };
    // `load` reads what `key` names.
  }, [key]);
  return state.key === key ? state.loaded : { status: "loading" };
}

/** JSON columns, as the backend sends a table, as one object per row. */
export function rowsOf(columns: Record<string, unknown[]>): Record<string, unknown>[] {
  const names = Object.keys(columns);
  const count = names.length ? columns[names[0]].length : 0;
  return Array.from({ length: count }, (_, i) => Object.fromEntries(names.map((name) => [name, columns[name][i]])));
}

export const num = (value: unknown): number | undefined => (typeof value === "number" && Number.isFinite(value) ? value : undefined);
export const str = (value: unknown): string | undefined => (typeof value === "string" && value.length > 0 ? value : undefined);
