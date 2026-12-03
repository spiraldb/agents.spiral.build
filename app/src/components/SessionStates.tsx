import { Metric } from "@spiraldb/react/controls";

import { KINDS, KIND_LABELS, kindColor, type Kind } from "../data/kinds.ts";
import { compact } from "../format.ts";

/**
 * The sessions working as one figure, and what they are doing as one bar split by state. The
 * legend lists every state with its count, so color never carries a value alone.
 */
export function SessionStates({ sessions, subagents, counts }: {
  sessions: number;
  subagents: number;
  counts: Readonly<Record<Kind, number>>;
}) {
  const working = KINDS.filter((kind) => counts[kind] > 0);
  const described = working.map((kind) => `${KIND_LABELS[kind].state} ${counts[kind]}`).join(", ");
  return (
    <Metric
      className="at-states"
      label="Sessions working"
      value={compact(sessions)}
      unit={subagents > 0 ? `and ${compact(subagents)} ${subagents === 1 ? "subagent" : "subagents"}` : undefined}
    >
      <div className="at-states-bar" role="img" aria-label={described ? `By state: ${described}` : "No session is working"}>
        {working.map((kind) => (
          <span key={kind} style={{ flexGrow: counts[kind], background: kindColor(kind) }} title={`${KIND_LABELS[kind].state}: ${counts[kind]}`} />
        ))}
      </div>
      <ul className="at-states-legend">
        {KINDS.map((kind) => (
          <li key={kind}>
            <i style={{ background: kindColor(kind) }} aria-hidden="true" />
            {KIND_LABELS[kind].state}
            <b>{compact(counts[kind])}</b>
          </li>
        ))}
      </ul>
    </Metric>
  );
}
