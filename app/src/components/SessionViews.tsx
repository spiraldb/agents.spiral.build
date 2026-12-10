import { Card } from "@spiraldb/react/controls";
import { useMemo, useState } from "react";

import type { ConversationSession } from "../data/conversations.ts";
import { filesTouched, sessionOverTime, toolTransitions } from "../data/sessionViews.ts";
import { FilesTouched } from "./FilesTouched.tsx";
import { SessionOverTime, overTimeTitle, type TransitionRef } from "./SessionOverTime.tsx";
import { ToolTransitions } from "./ToolTransitions.tsx";
import { startOf, timeOf } from "./Transcript.tsx";

/** A transition someone points at, and where: in the matrix it lights the calls it leads to in the
 * lane; in the lane it marks its cell. */
interface Pointed {
  transition: TransitionRef;
  source: "matrix" | "lane";
}

/**
 * A session's views beside its facts: the session over time across the page, then which tool
 * followed which beside the files it touched. The over-time lane and the matrix answer each
 * other's pointer. Each shows only when the session has the data for it; none leaves no band.
 * `sessions` are the conversation's sessions, the top-level one first.
 */
export function SessionViews({ sessions }: { sessions: readonly ConversationSession[] }) {
  const series = useMemo(() => sessionOverTime(sessions), [sessions]);
  const transitions = useMemo(() => toolTransitions(sessions), [sessions]);
  const files = useMemo(() => filesTouched(sessions), [sessions]);
  const { origin, end } = useMemo(() => {
    let origin = Infinity;
    let end = -Infinity;
    for (const s of sessions) for (const e of s.events) {
      origin = Math.min(origin, startOf(e));
      end = Math.max(end, timeOf(e));
    }
    return { origin, end };
  }, [sessions]);
  const [pointed, setPointed] = useState<Pointed>();
  const fold = transitions?.fold ?? ((label: string) => label);
  if (!series && !transitions && !files) return null;
  const heading = series ? overTimeTitle(series, origin, end) : undefined;
  return (
    <div className="at-session-views">
      {series && heading && (
        <Card className="at-view" title={heading.title} description={heading.description}>
          <SessionOverTime
            series={series}
            origin={origin}
            end={end}
            fold={fold}
            highlight={pointed?.source === "matrix" ? pointed.transition : undefined}
            onCall={(transition) => setPointed(transition ? { transition, source: "lane" } : undefined)}
          />
        </Card>
      )}
      {(transitions || files) && (
        <div className="at-session-pair">
          {transitions && <ToolTransitions transitions={transitions} pointed={pointed?.transition} onPoint={(transition) => setPointed(transition ? { transition, source: "matrix" } : undefined)} />}
          {files && <FilesTouched files={files} />}
        </div>
      )}
    </div>
  );
}
