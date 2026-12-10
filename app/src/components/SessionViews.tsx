import { useMemo } from "react";

import type { ConversationSession } from "../data/conversations.ts";
import { contextCurve, filesTouched, toolTransitions } from "../data/sessionViews.ts";
import { ContextCurve } from "./ContextCurve.tsx";
import { FilesTouched } from "./FilesTouched.tsx";
import { ToolTransitions } from "./ToolTransitions.tsx";

/**
 * A session's views beside its facts: how its context grew, which tool followed which, and the
 * files it touched. Each shows only when the session has the data for it; none leaves no band.
 * `sessions` are the conversation's sessions, the top-level one first.
 */
export function SessionViews({ sessions }: { sessions: readonly ConversationSession[] }) {
  const curve = useMemo(() => (sessions[0] ? contextCurve(sessions[0].events) : undefined), [sessions]);
  const transitions = useMemo(() => toolTransitions(sessions), [sessions]);
  const files = useMemo(() => filesTouched(sessions), [sessions]);
  if (!curve && !transitions && !files) return null;
  return (
    <div className="at-session-views">
      {curve && <ContextCurve curve={curve} />}
      {transitions && <ToolTransitions transitions={transitions} />}
      {files && <FilesTouched files={files} />}
    </div>
  );
}
