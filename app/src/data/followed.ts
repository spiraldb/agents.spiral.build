import { useEffect, useRef, useState } from "react";

import { api } from "../spiral/session.ts";
import type { LiveEvent } from "./liveStore.ts";
import { pollLoop } from "./poll.ts";
import { projectApi } from "./projects.ts";

/** What `/api/live/followed` returns: the sessions the lanes follow and their events, as columns. */
interface FollowedReply {
  ids: string[];
  /** Null until the backend has read the sessions it follows. */
  events: Record<string, unknown[]> | null;
}

export interface Followed {
  /** The followed sessions, in the order the backend keeps them. */
  ids: string[];
  /** Their events and their subagents', in time order. */
  events: LiveEvent[];
  /** Whether the backend has answered with its sessions yet. */
  isReady: boolean;
}

/** How often the lanes read again; the backend brings its events up to date about as often. */
const READ_EVERY_MS = 3_000;

const text = (value: unknown): string => (typeof value === "string" ? value : "");
const num = (value: unknown): number => (typeof value === "number" ? value : 0);

/**
 * The sessions the lanes follow and their events since `sinceMs`. The backend picks them for
 * every viewer, the newest still working, each kept while it works, and holds their events, so
 * a read returns them whole: a lane keeps its events while its session is followed.
 */
export function useFollowedSessions(sinceMs: number, isFollowed = true): Followed {
  const since = useRef(sinceMs);
  since.current = sinceMs;
  const [followed, setFollowed] = useState<Followed>({ ids: [], events: [], isReady: false });
  useEffect(
    () =>
      !isFollowed ? undefined : pollLoop(
        async () => {
          const got = await api<FollowedReply>(
    projectApi(`/live/followed?since_ms=${Math.floor(since.current)}`));
          if (!got.events) return;
          const c = got.events;
          const events: LiveEvent[] = (c.session_id ?? [])
            .map((id, i) => ({
              rowId: num(c._row_id?.[i]),
              sessionId: text(id),
              at: num(c.observed_time?.[i]),
              kind: text(c.kind?.[i]),
            }))
            .sort((a, b) => a.at - b.at || a.rowId - b.rowId);
          setFollowed({ ids: got.ids, events, isReady: true });
        },
        { minIntervalMs: READ_EVERY_MS },
      ),
    [isFollowed],
  );
  return followed;
}
