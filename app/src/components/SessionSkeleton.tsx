import { Skeleton } from "@spiraldb/react/controls";

import { ChartSkeleton, ListSkeleton } from "./Skeletons.tsx";

/** Facts the session page shows first, as placeholders in their row. */
const FACTS = ["Agent", "Repository", "Started", "Duration", "Prompts", "LLM calls", "Tool calls", "Errors", "Tokens"];

/** The session page while its rows are read: its facts, its views and its transcript as
 * placeholders the size of what replaces them. */
export function SessionSkeleton() {
  return (
    <>
      <dl className="at-facts" aria-busy="true" aria-label="Reading the session">
        {FACTS.map((label) => (
          <div key={label}>
            <dt>{label}</dt>
            <dd><Skeleton width={label === "Repository" ? "140px" : "56px"} /></dd>
          </div>
        ))}
      </dl>
      <div className="at-session-views">
        <ChartSkeleton className="at-view at-over-time-skeleton" />
        <div className="at-session-pair">
          <ChartSkeleton className="at-view" />
          <ChartSkeleton className="at-view" />
        </div>
      </div>
      <ListSkeleton rows={6} />
    </>
  );
}
