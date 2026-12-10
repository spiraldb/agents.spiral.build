import { Card } from "@spiraldb/react/controls";
import type { CSSProperties } from "react";

import type { Transitions } from "../data/sessionViews.ts";
import { compact } from "../format.ts";
import type { TransitionRef } from "./SessionOverTime.tsx";

/** Characters a column's label keeps; the whole name is its tooltip. */
const COLUMN_CHARS = 6;

/**
 * Which tool followed which, as a matrix: a row for the tool called, a column for the tool called
 * next, each cell shaded by how often. Pointing at a cell reports its transition; `pointed` marks
 * the cell of a transition pointed at elsewhere.
 */
export function ToolTransitions({ transitions, pointed, onPoint }: {
  transitions: Transitions;
  pointed?: TransitionRef;
  onPoint: (transition: TransitionRef | undefined) => void;
}) {
  const { tools, counts, max, total } = transitions;
  const count = pointed ? (counts[tools.indexOf(pointed.from)]?.[tools.indexOf(pointed.to)] ?? 0) : 0;
  return (
    <Card
      className="at-view at-transitions"
      title={findingText(transitions.finding)}
      description={pointed ? <span className="at-transition-pointed">{pointed.from} → {pointed.to} · {times(count)}</span> : `${compact(total)} steps from one tool call to the next, within each session`}
    >
      <div className="at-table-scroll">
        <table className="at-matrix" onPointerLeave={() => onPoint(undefined)}>
          <thead>
            <tr>
              <th scope="col" className="at-matrix-corner">Then →</th>
              {tools.map((t) => (
                <th key={t} scope="col" title={t} className={t.endsWith(" ✗") ? "is-failed" : undefined}>{short(t)}</th>
              ))}
            </tr>
          </thead>
          <tbody>
            {tools.map((from, i) => (
              <tr key={from}>
                <th scope="row" className={from.endsWith(" ✗") ? "is-failed" : undefined}>{from}</th>
                {counts[i].map((n, j) => {
                  const to = tools[j];
                  const isPointed = pointed?.from === from && pointed.to === to;
                  return (
                    <td
                      key={to}
                      className={isPointed ? "is-pointed" : undefined}
                      style={{ "--share": n ? `${Math.round(12 + (n / max) * 60)}%` : "0%" } as CSSProperties}
                      title={n ? `${from} → ${to}: ${times(n)}` : undefined}
                      onPointerEnter={() => onPoint(n ? { from, to } : undefined)}
                    >
                      {n > 0 && compact(n)}
                    </td>
                  );
                })}
              </tr>
            ))}
          </tbody>
        </table>
      </div>
    </Card>
  );
}

/** A column's label: the tool's name to a few characters, keeping a failure's mark. */
function short(label: string): string {
  const failed = label.endsWith(" ✗");
  const name = failed ? label.slice(0, -2) : label;
  const cut = name.length > COLUMN_CHARS ? `${name.slice(0, COLUMN_CHARS - 1)}…` : name;
  return failed ? `${cut} ✗` : cut;
}

function times(n: number): string {
  return n === 1 ? "once" : `${compact(n)} times`;
}

function findingText({ from, to, count, isAfterFailure }: Transitions["finding"]): string {
  if (!isAfterFailure) return `${from} then ${to} is the most common step, ${times(count)}`;
  const failed = from.replace(/ ✗$/, "");
  const next = to.endsWith(" ✗") ? `another ${to.replace(/ ✗$/, "")} that failed` : to;
  return `After a failed ${failed}, the agent most often called ${next} (${times(count)})`;
}
