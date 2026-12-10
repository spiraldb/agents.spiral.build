import { Card } from "@spiraldb/react/controls";
import type { CSSProperties } from "react";

import type { Transitions } from "../data/sessionViews.ts";
import { compact } from "../format.ts";

/**
 * Which tool followed which, as a matrix: a row for the tool called, a column for the tool called
 * next, each cell shaded by how often.
 */
export function ToolTransitions({ transitions }: { transitions: Transitions }) {
  const { tools, counts, max, total } = transitions;
  return (
    <Card className="at-view at-transitions" title={findingText(transitions.finding)} description={`${compact(total)} steps from one tool call to the next, within each session`}>
      <div className="at-table-scroll">
        <table className="at-matrix">
          <thead>
            <tr>
              <th scope="col" className="at-matrix-corner">Then →</th>
              {tools.map((t) => (
                <th key={t} scope="col" className={`at-matrix-to${t.endsWith(" ✗") ? " is-failed" : ""}`}><span>{t}</span></th>
              ))}
            </tr>
          </thead>
          <tbody>
            {tools.map((from, i) => (
              <tr key={from}>
                <th scope="row" className={from.endsWith(" ✗") ? "is-failed" : undefined}>{from}</th>
                {counts[i].map((count, j) => (
                  <td key={tools[j]} style={{ "--share": count ? `${Math.round(12 + (count / max) * 60)}%` : "0%" } as CSSProperties} title={count ? `${from} → ${tools[j]}: ${count}` : undefined}>
                    {count > 0 && compact(count)}
                  </td>
                ))}
              </tr>
            ))}
          </tbody>
        </table>
      </div>
    </Card>
  );
}

function findingText({ from, to, count, isAfterFailure }: Transitions["finding"]): string {
  const times = count === 1 ? "once" : `${compact(count)} times`;
  if (!isAfterFailure) return `${from} then ${to} is the most common step, ${times}`;
  const failed = from.replace(/ ✗$/, "");
  const next = to.endsWith(" ✗") ? `another ${to.replace(/ ✗$/, "")} that failed` : to;
  return `After a failed ${failed}, the agent most often called ${next} (${times})`;
}
