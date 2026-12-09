import { Page } from "@spiraldb/appkit";
import { Link } from "react-router-dom";

import { ChartCard, EmptyRange, LoadState, ReadTime, SelectionBar } from "../components/Dashboard.tsx";
import {
  agentOf,
  agentsIn,
  colorOf,
  hasCost,
  measures,
  modelOf,
  seriesBy,
  seriesOf,
  total,
  totalsBy,
  useActivity,
  type Activity,
  type ActivityGroup,
} from "../data/activity.ts";
import { compact, count, usd } from "../format.ts";
import { TruncatedNote } from "./OverviewPage.tsx";

/** One model's figures in the range. */
interface ModelTotals {
  llmCalls: number;
  inputTokens: number;
  outputTokens: number;
  cacheReadTokens: number;
  cacheWriteTokens: number;
  cost: number;
  agents: Set<string>;
}

const empty = (): ModelTotals => ({ llmCalls: 0, inputTokens: 0, outputTokens: 0, cacheReadTokens: 0, cacheWriteTokens: 0, cost: 0, agents: new Set() });

function add(sum: ModelTotals, g: ActivityGroup): ModelTotals {
  sum.llmCalls += g.llmCalls;
  sum.inputTokens += g.inputTokens;
  sum.outputTokens += g.outputTokens;
  sum.cacheReadTokens += g.cacheReadTokens;
  sum.cacheWriteTokens += g.cacheWriteTokens;
  sum.cost += g.costUsd ?? 0;
  if (g.llmCalls && g.agent) sum.agents.add(agentOf(g));
  return sum;
}

/** The models the agents called: how often, how many tokens each took, and what it cost. */
export function ModelsPage() {
  const { selection, loaded, activity } = useActivity();
  return (
    <Page layout="workspace" title="Models" description="The models your agents called in the range, and the tokens each one read and wrote.">
      <SelectionBar selection={selection} agents={agentsIn(activity?.groups ?? [])}>
        <ReadTime loaded={loaded} />
      </SelectionBar>
      <LoadState loaded={loaded} what="model usage" />
      {activity && (total(activity.groups, measures.llmCalls) === 0 ? <EmptyRange what="model calls" /> : <Models activity={activity} search={selection.search} />)}
    </Page>
  );
}

function Models({ activity, search }: { activity: Activity; search: string }) {
  const { groups, buckets } = activity;
  const withCost = hasCost(groups);
  const models = [...totalsBy(groups, modelOf, add, empty)].filter(([, t]) => t.llmCalls > 0).sort((a, b) => b[1].llmCalls - a[1].llmCalls);
  const isCached = models.some(([, t]) => t.cacheReadTokens + t.cacheWriteTokens > 0);
  const tokenTypes = [
    seriesOf(activity, "Input", measures.inputTokens, "var(--sp-chart-1)"),
    seriesOf(activity, "Output", measures.outputTokens, "var(--sp-chart-2)"),
    seriesOf(activity, "Cache read", measures.cacheReadTokens, "var(--sp-chart-3)"),
    seriesOf(activity, "Cache write", measures.cacheWriteTokens, "var(--sp-chart-4)"),
  ].filter((s) => s.total > 0);
  return (
    <>
      {activity.isTruncated && <TruncatedNote />}
      <div className="at-charts">
        <ChartCard title="LLM calls" figure={compact(total(groups, measures.llmCalls))} buckets={buckets} series={seriesBy(activity, "models", modelOf, measures.llmCalls)} stacked />
        <ChartCard title="Tokens" figure={compact(total(groups, measures.tokens))} buckets={buckets} series={seriesBy(activity, "models", modelOf, measures.tokens)} stacked />
        <ChartCard title="Token types" buckets={buckets} series={tokenTypes} stacked />
        {withCost && <ChartCard title="Cost" figure={usd(total(groups, measures.cost))} buckets={buckets} series={seriesBy(activity, "models", modelOf, measures.cost)} stacked />}
      </div>
      <div className="at-table-scroll">
        <table className="at-table">
          <thead>
            <tr>
              <th>Model</th>
              <th>Agents</th>
              <th className="is-num">LLM calls</th>
              <th className="is-num">Input tokens</th>
              <th className="is-num">Output tokens</th>
              {isCached && <th className="is-num">Cache read</th>}
              {isCached && <th className="is-num">Cache write</th>}
              <th className="is-num">Output per call</th>
              {withCost && <th className="is-num">Cost</th>}
            </tr>
          </thead>
          <tbody>
            {models.map(([model, t]) => (
              <tr key={model}>
                <td className="is-name at-mono">
                  <Link className="at-row-link" to={callsPath(search, { model })}>
                    <span className="at-swatch" style={{ background: colorOf("models", model) }} aria-hidden="true" />
                    {model}
                  </Link>
                </td>
                <td className="at-muted">{[...t.agents].join(", ")}</td>
                <td className="is-num">{count(t.llmCalls)}</td>
                <td className="is-num">{compact(t.inputTokens)}</td>
                <td className="is-num">{compact(t.outputTokens)}</td>
                {isCached && <td className="is-num">{compact(t.cacheReadTokens)}</td>}
                {isCached && <td className="is-num">{compact(t.cacheWriteTokens)}</td>}
                <td className="is-num">{compact(t.outputTokens / t.llmCalls)}</td>
                {withCost && <td className="is-num">{usd(t.cost)}</td>}
              </tr>
            ))}
          </tbody>
        </table>
      </div>
    </>
  );
}

/** The Calls page for the selection, of one model or tool, or only failed calls. */
export function callsPath(search: string, filter: { model?: string; tool?: string; failed?: boolean }): string {
  const params = new URLSearchParams(search);
  params.set("type", filter.tool !== undefined || filter.failed ? "tool" : "llm");
  if (filter.model) params.set("model", filter.model);
  if (filter.tool) params.set("tool", filter.tool);
  if (filter.failed) params.set("failed", "true");
  return `/calls?${params}`;
}
