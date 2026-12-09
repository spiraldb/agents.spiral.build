import { Page } from "@spiraldb/appkit";
import { Link } from "react-router-dom";

import { ChartCard, EmptyRange, LoadState, ReadTime, SelectionBar } from "../components/Dashboard.tsx";
import { agentOf, agentsIn, colorOf, measures, seriesBy, total, totalsBy, useActivity, type Activity, type ActivityGroup } from "../data/activity.ts";
import { compact, count, took } from "../format.ts";
import { callsPath } from "./ModelsPage.tsx";
import { TruncatedNote } from "./OverviewPage.tsx";

/** One tool's figures in the range. */
interface ToolTotals {
  calls: number;
  failures: number;
  durationMs: number;
  timed: number;
  maxDurationMs: number;
  agents: Set<string>;
}

const empty = (): ToolTotals => ({ calls: 0, failures: 0, durationMs: 0, timed: 0, maxDurationMs: 0, agents: new Set() });

function add(sum: ToolTotals, g: ActivityGroup): ToolTotals {
  sum.calls += g.rows;
  if (g.failed) sum.failures += g.rows;
  sum.durationMs += g.durationMs;
  sum.timed += g.timed;
  sum.maxDurationMs = Math.max(sum.maxDurationMs, g.maxDurationMs ?? 0);
  if (g.agent) sum.agents.add(agentOf(g));
  return sum;
}

/** The tools the agents called: how often, how often they failed, and how long they took. */
export function ToolsPage() {
  const { selection, loaded, activity } = useActivity();
  return (
    <Page layout="workspace" title="Tools" description="The tools your agents called in the range, counted by the results they returned.">
      <SelectionBar selection={selection} agents={agentsIn(activity?.groups ?? [])}>
        <ReadTime loaded={loaded} />
      </SelectionBar>
      <LoadState loaded={loaded} what="tool calls" />
      {activity && (total(activity.groups, measures.toolCalls) === 0 ? <EmptyRange what="tool calls" /> : <Tools activity={activity} search={selection.search} />)}
    </Page>
  );
}

function Tools({ activity, search }: { activity: Activity; search: string }) {
  const { groups, buckets } = activity;
  const toolOf = (g: ActivityGroup) => (g.kind === "tool_result" ? g.tool : undefined);
  const tools = [...totalsBy(groups, toolOf, add, empty)].sort((a, b) => b[1].calls - a[1].calls);
  const isTimed = tools.some(([, t]) => t.timed > 0);
  const failures = total(groups, measures.toolFailures);
  return (
    <>
      {activity.isTruncated && <TruncatedNote />}
      <div className="at-charts">
        <ChartCard title="Tool calls" figure={compact(total(groups, measures.toolCalls))} buckets={buckets} series={seriesBy(activity, "tools", toolOf, measures.toolCalls)} stacked />
        <ChartCard
          title="Failures"
          figure={compact(failures)}
          buckets={buckets}
          series={seriesBy(activity, "tools", toolOf, measures.toolFailures)}
          stacked
          note="No tool failed in this range."
        />
      </div>
      <div className="at-table-scroll">
        <table className="at-table">
          <thead>
            <tr>
              <th>Tool</th>
              <th>Agents</th>
              <th className="is-num">Calls</th>
              <th className="is-num">Failures</th>
              <th className="is-num">Failure rate</th>
              {isTimed && <th className="is-num">Average time</th>}
              {isTimed && <th className="is-num">Longest</th>}
            </tr>
          </thead>
          <tbody>
            {tools.map(([tool, t]) => (
              <tr key={tool}>
                <td className="is-name">
                  <Link className="at-row-link" to={callsPath(search, { tool })}>
                    <span className="at-swatch" style={{ background: colorOf("tools", tool) }} aria-hidden="true" />
                    {tool}
                  </Link>
                </td>
                <td className="at-muted">{[...t.agents].join(", ")}</td>
                <td className="is-num">{count(t.calls)}</td>
                <td className="is-num">
                  {t.failures ? <Link className="at-row-link at-error-count" to={callsPath(search, { tool, failed: true })}>{count(t.failures)}</Link> : <span className="at-empty">0</span>}
                </td>
                <td className="is-num">{percent(t.failures / t.calls)}</td>
                {isTimed && <td className="is-num">{t.timed ? took(t.durationMs / t.timed) : <span className="at-empty">—</span>}</td>}
                {isTimed && <td className="is-num">{t.timed ? took(t.maxDurationMs) : <span className="at-empty">—</span>}</td>}
              </tr>
            ))}
          </tbody>
        </table>
      </div>
    </>
  );
}

function percent(share: number): string {
  if (share === 0) return "0%";
  return share < 0.001 ? "<0.1%" : `${(share * 100).toFixed(share < 0.1 ? 1 : 0)}%`;
}
