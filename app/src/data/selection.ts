import { useMemo, useState, useSyncExternalStore } from "react";
import { useSearchParams } from "react-router-dom";

import { useProjects } from "./projects.ts";

/** Rows observed from `fromMs` up to `toMs`, in milliseconds since the epoch. */
export interface TimeRange {
  fromMs: number;
  toMs: number;
}

/** The ranges a page offers, each up to now. */
export const PRESETS = [
  { id: "15m", label: "Last 15 minutes", ms: 15 * 60_000 },
  { id: "1h", label: "Last hour", ms: 3_600_000 },
  { id: "6h", label: "Last 6 hours", ms: 6 * 3_600_000 },
  { id: "24h", label: "Last 24 hours", ms: 86_400_000 },
  { id: "7d", label: "Last 7 days", ms: 7 * 86_400_000 },
  { id: "30d", label: "Last 30 days", ms: 30 * 86_400_000 },
] as const;

export type PresetId = (typeof PRESETS)[number]["id"];
const DEFAULT_PRESET = PRESETS[0];

/** How old the end of the ranges up to now may be when a page opens before it moves to now. */
const STALE_MS = 60_000;
/** Where every range up to now ends: one clock for all pages and every read on them, so pages
 * opened one after another read the same range and share its reads. A refresh moves it to now
 * for all of them. */
let rangeEnd = Date.now();
const rangeEndListeners = new Set<() => void>();

function subscribeToRangeEnd(listener: () => void): () => void {
  rangeEndListeners.add(listener);
  return () => rangeEndListeners.delete(listener);
}

function moveRangeEndToNow(): void {
  rangeEnd = Date.now();
  for (const listener of rangeEndListeners) listener();
}

/** The shared range end. A read that opens after it has aged past `STALE_MS` first moves it to
 * now, during that render, so the reads a page opens with all see the same end. */
function useRangeEnd(): number {
  useState(() => {
    if (Date.now() - rangeEnd > STALE_MS) rangeEnd = Date.now();
  });
  return useSyncExternalStore(subscribeToRangeEnd, () => rangeEnd);
}

/** What the pages read, as the URL picks it: a range up to now (`?range=1h`) or a fixed one
 * (`?from=&to=`, in milliseconds), and one agent (`?agent=`), person (`?user=`) and repository
 * (`?repo=`), or all of them. */
export interface Selection {
  /** The preset, or undefined for a fixed range. */
  preset: PresetId | undefined;
  /** The default demo range follows the last key use when the replay stops. */
  recentSample: boolean;
  range: TimeRange;
  agent: string | undefined;
  /** The person, as agents report them (`user_id`). */
  user: string | undefined;
  repo: string | undefined;
  /** The URL query that keeps this selection, for links between the pages. */
  search: string;
  /** The API query for this selection. */
  query: URLSearchParams;
}

/**
 * The URL's selection, and ways to change it. A range up to now ends at the pages' shared clock,
 * so a page reads one fixed range until it refreshes.
 */
export function useSelection(): Selection & {
  setPreset: (preset: PresetId) => void;
  setRange: (range: TimeRange) => void;
  setAgent: (agent: string | undefined) => void;
  setUser: (user: string | undefined) => void;
  setRepo: (repo: string | undefined) => void;
  /** Moves every range up to now to now, and reads again. */
  refresh: () => void;
} {
  const [params, setParams] = useSearchParams();
  const end = useRangeEnd();
  const { current } = useProjects();
  const rangeParam = params.get("range");
  // A deploy can pause the demo. Keep its last active interval available on an
  // unfiltered visit. Explicit time choices always keep their usual meaning.
  const latest = current?.isDemo ? current.lastExportAt : undefined;
  const span = DEFAULT_PRESET.ms;
  const recentSample = latest !== undefined && latest < end - span &&
    !rangeParam && !params.has("from") && !params.has("to");
  // The key timestamp can precede the last export by the key cache's ten seconds.
  const to = recentSample ? latest + 10_000 : Number(params.get("to"));
  const from = recentSample ? to - span : Number(params.get("from"));
  const agent = params.get("agent") || undefined;
  const user = params.get("user") || undefined;
  const repo = params.get("repo") || undefined;
  const isFixed = Number.isFinite(from) && Number.isFinite(to) && from > 0 && to > from;
  const preset = isFixed ? undefined : (PRESETS.find((p) => p.id === rangeParam)?.id ?? DEFAULT_PRESET.id);
  const range = useMemo<TimeRange>(
    () => (preset === undefined ? { fromMs: from, toMs: to } : { fromMs: end - PRESETS.find((p) => p.id === preset)!.ms, toMs: end }),
    [preset, from, to, end],
  );

  const update = (change: (next: URLSearchParams) => void) => {
    const next = new URLSearchParams(params);
    change(next);
    setParams(next, { replace: true });
  };
  const kept = new URLSearchParams();
  if (preset !== undefined && (preset !== DEFAULT_PRESET.id || current?.isDemo)) kept.set("range", preset);
  if (preset === undefined) {
    kept.set("from", String(from));
    kept.set("to", String(to));
  }
  const query = new URLSearchParams({ from_ms: String(Math.floor(range.fromMs)), to_ms: String(Math.ceil(range.toMs)) });
  for (const [name, value] of [["agent", agent], ["user", user], ["repo", repo]] as const) {
    if (!value) continue;
    kept.set(name, value);
    query.set(name, value);
  }
  const setFilter = (name: "agent" | "user" | "repo") => (value: string | undefined) =>
    update((next) => {
      if (value) next.set(name, value);
      else next.delete(name);
    });
  return {
    preset,
    recentSample,
    range,
    agent,
    user,
    repo,
    search: kept.size ? `?${kept}` : "",
    query,
    setPreset: (id) =>
      update((next) => {
        next.delete("from");
        next.delete("to");
        if (id === DEFAULT_PRESET.id && !current?.isDemo) next.delete("range");
        else next.set("range", id);
      }),
    setRange: ({ fromMs, toMs }) =>
      update((next) => {
        next.delete("range");
        next.set("from", String(Math.floor(fromMs)));
        next.set("to", String(Math.ceil(toMs)));
      }),
    setAgent: setFilter("agent"),
    setUser: setFilter("user"),
    setRepo: setFilter("repo"),
    // A fixed query keeps the same cache key. Reload its data and the demo timestamp.
    refresh: isFixed ? () => window.location.reload() : moveRangeEndToNow,
  };
}
