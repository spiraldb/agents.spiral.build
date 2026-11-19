import { useEffect, useRef, useState } from "react";

import { api } from "../spiral/session.ts";
import type { LiveEvent } from "./liveStore.ts";
import { pollLoop } from "./poll.ts";

/** What `/api/live/ticks` returns: the followed sessions' events from a row ID on. */
interface Ticks {
  newestRow: number | null;
  events: Record<string, unknown[]> | null;
}

const text = (value: unknown): string => (typeof value === "string" ? value : "");
const num = (value: unknown): number => (typeof value === "number" ? value : 0);

/**
 * The events of the followed sessions `ids`, and of the subagents they start, since `sinceMs`,
 * in time order: the ribbon's lanes and the feed draw them. Polled every two seconds from the
 * newest row read; a new set of sessions reads their window again.
 */
export function useFollowedEvents(ids: readonly string[], sinceMs: number): LiveEvent[] {
  const key = ids.join(",");
  const since = useRef(sinceMs);
  since.current = sinceMs;
  const [events, setEvents] = useState<LiveEvent[]>([]);
  useEffect(() => {
    setEvents([]);
    if (!key) return;
    let after = 0;
    let kept: LiveEvent[] = [];
    let cancelled = false;
    const stop = pollLoop(
      async () => {
        const params = new URLSearchParams({ ids: key, since_ms: String(Math.floor(since.current)), after: String(after) });
        const got = await api<Ticks>(`/api/live/ticks?${params}`);
        if (cancelled || got.newestRow === null) return;
        const c = got.events ?? {};
        const added: LiveEvent[] = (c.session_id ?? []).map((id, i) => ({
          rowId: num(c._row_id?.[i]),
          sessionId: text(id),
          at: num(c.observed_time?.[i]),
          type: text(c.type?.[i]),
          name: text(c.name?.[i]),
          turn: text(c.event_name?.[i]) || undefined,
        }));
        kept = kept
          .concat(added)
          .filter((e) => e.at >= since.current)
          .sort((a, b) => a.at - b.at || a.rowId - b.rowId);
        after = got.newestRow + 1;
        setEvents(kept);
      },
      { minIntervalMs: 2_000 },
    );
    return () => {
      cancelled = true;
      stop();
    };
  }, [key]);
  return events;
}
