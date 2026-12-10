import { Page, PagePanel } from "@spiraldb/appkit";
import { Card, DescriptionItem, DescriptionList, Metric, SegmentedControl } from "@spiraldb/react/controls";
import { useState, type ReactNode } from "react";
import { Link, useSearchParams } from "react-router-dom";

import { conversationPath } from "../components/ConversationTable.tsx";
import { ChartCard, EmptyRange, LoadState, ReadTime, SelectionBar, TruncatedNote, staleClass } from "../components/Dashboard.tsx";
import { ChartSkeleton, ListSkeleton, TilesSkeleton } from "../components/Skeletons.tsx";
import {
  OTHER,
  activityUrl,
  agentOf,
  agentsIn,
  hasCost,
  loadActivity,
  measures,
  modelOf,
  seriesBy,
  seriesOf,
  total,
  totalsBy,
  useActivity,
  type Activity,
  type ActivityBy,
  type ActivityGroup,
  type Measure,
  type NamedSeries,
} from "../data/activity.ts";
import { callsUrl, loadCalls, type Call, type CallFilter, type CallsOf } from "../data/calls.ts";
import { useLoad, type Loaded } from "../data/load.ts";
import type { Selection } from "../data/selection.ts";
import { agentName, clock, compact, count, repoName, shortId, took, usd } from "../format.ts";

type MeasureId = "runs" | "llm" | "tokens" | "tools" | "errors" | "cost";
type ById = "agent" | "model" | "tool" | "user" | "repo" | "tokenTypes";

/** One of the page's totals: what it counts, and the rows behind it. */
interface MeasureSpec {
  id: MeasureId;
  label: string;
  measure: Measure;
  format: (value: number) => string;
  /** The rows `/calls` lists behind the figure. */
  of: CallsOf;
  /** The plural the side panel names those rows by. */
  rows: string;
  /** The breakdowns that split this measure, the first one by default. */
  by: readonly ById[];
  empty: string;
}

const NO_USAGE = "No agent reported a model request's usage in this range.";

const MEASURES: readonly MeasureSpec[] = [
  { id: "runs", label: "Agent runs", measure: measures.agentRuns, format: compact, of: "prompt", rows: "agent runs", by: ["agent", "user", "repo"], empty: "No agent run started in this range." },
  { id: "llm", label: "LLM calls", measure: measures.llmCalls, format: compact, of: "llm", rows: "LLM calls", by: ["agent", "model", "user", "repo"], empty: NO_USAGE },
  { id: "tokens", label: "Tokens", measure: measures.tokens, format: compact, of: "llm", rows: "LLM calls", by: ["agent", "model", "tokenTypes", "user", "repo"], empty: NO_USAGE },
  { id: "tools", label: "Tool calls", measure: measures.toolCalls, format: compact, of: "tool", rows: "tool calls", by: ["agent", "tool", "user", "repo"], empty: "No tool returned in this range." },
  { id: "errors", label: "Errors", measure: measures.errors, format: compact, of: "error", rows: "errors", by: ["agent", "tool", "user", "repo"], empty: "No tool or model request failed in this range." },
  { id: "cost", label: "Cost", measure: measures.cost, format: usd, of: "llm", rows: "LLM calls", by: ["agent", "model", "user", "repo"], empty: "No agent reported a cost in this range." },
];

const BY_LABELS: Record<ById, string> = {
  agent: "Agent",
  model: "Model",
  tool: "Tool",
  user: "Person",
  repo: "Repository",
  tokenTypes: "Token types",
};

/** The read each breakdown needs besides the page's own, which groups by model and tool. */
const BY_READS: Partial<Record<ById, ActivityBy>> = { user: "user", repo: "repo" };

/** Series names that stand for no value of their column. */
const NOT_REPORTED = "\u0000not-reported";
const MODEL_REQUESTS = "\u0000model-requests";

/** One measure split by one breakdown: the series, how they read, and the rows behind each. */
interface Breakdown {
  series: NamedSeries[];
  label: (name: string) => string;
  /** The rows behind a series; undefined for one that names no one thing, such as Other. */
  rowsOf: (name: string) => { of: CallsOf; filter: CallFilter } | undefined;
  note?: string;
}

function breakdown(spec: MeasureSpec, by: ById, activity: Activity, read: Activity | undefined): Breakdown {
  const plain = (name: string) => name;
  const one = (name: string, filter: CallFilter) => (name === OTHER ? undefined : { of: spec.of, filter });
  switch (by) {
    case "agent": {
      // The chart names agents as people read them; the calls read filters by the agent's own name.
      const raw = new Map(activity.groups.filter((g) => g.agent).map((g) => [agentOf(g), g.agent!]));
      return {
        series: seriesBy(activity, "agents", (g) => (g.agent ? agentOf(g) : undefined), spec.measure),
        label: plain,
        rowsOf: (name) => (raw.has(name) ? one(name, { agent: raw.get(name) }) : undefined),
      };
    }
    case "model":
      return { series: seriesBy(activity, "models", modelOf, spec.measure), label: plain, rowsOf: (name) => one(name, { model: name }) };
    case "tool": {
      // Failed model requests are errors of no tool.
      const toolOf = (g: ActivityGroup) => (spec.id === "errors" && g.kind === "api_error" ? MODEL_REQUESTS : g.tool);
      return {
        series: seriesBy(activity, "tools", toolOf, spec.measure),
        label: (name) => (name === MODEL_REQUESTS ? "Model requests" : name),
        rowsOf: (name) => (name === MODEL_REQUESTS ? { of: "api_error", filter: {} } : one(name, { tool: name })),
      };
    }
    case "user":
    case "repo": {
      const isUser = by === "user";
      const valueOf = (g: ActivityGroup) => (isUser ? g.user : g.repo);
      return {
        series: read ? seriesBy(read, isUser ? "people" : "repos", (g) => valueOf(g) ?? NOT_REPORTED, spec.measure) : [],
        label: (name) => (name === NOT_REPORTED ? "Not reported" : isUser ? name : (repoName(name) ?? name)),
        rowsOf: (name) => (name === NOT_REPORTED ? undefined : one(name, isUser ? { user: name } : { repo: name })),
        note: isUser ? undefined : "Agents send the repository only when it is configured to, so most rows may report none.",
      };
    }
    case "tokenTypes":
      return {
        series: [
          seriesOf(activity, "Input", measures.inputTokens, "var(--sp-chart-1)"),
          seriesOf(activity, "Output", measures.outputTokens, "var(--sp-chart-2)"),
          seriesOf(activity, "Cache read", measures.cacheReadTokens, "var(--sp-chart-3)"),
          seriesOf(activity, "Cache write", measures.cacheWriteTokens, "var(--sp-chart-4)"),
        ].filter((s) => s.total > 0),
        label: plain,
        rowsOf: () => undefined,
        note: "Tokens counts input and output; cache reads and writes are counted apart.",
      };
  }
}

/** What the agents used in the range: a total per measure, each the selector of one chart that
 * splits it, and the newest rows behind any part of it. */
export function UsagePage() {
  const { selection, loaded, activity } = useActivity();
  const [params, setParams] = useSearchParams();
  const withCost = activity !== undefined && hasCost(activity.groups);
  const offered = MEASURES.filter((m) => m.id !== "cost" || withCost);
  const spec = offered.find((m) => m.id === params.get("measure")) ?? offered[0];
  const by = spec.by.find((b) => b === params.get("by")) ?? spec.by[0];
  const [picked, setPicked] = useState<{ key: string; name: string }>();
  const pickKey = `${spec.id}/${by}/${selection.query}`;
  const pickedName = picked?.key === pickKey ? picked.name : undefined;
  const set = (name: "measure" | "by", value: string | undefined) =>
    setParams(
      (prev) => {
        const next = new URLSearchParams(prev);
        if (value) next.set(name, value);
        else next.delete(name);
        if (name === "measure") next.delete("by");
        return next;
      },
      { replace: true },
    );

  const byRead = BY_READS[by];
  const byUrl = byRead ? activityUrl(selection.query, byRead) : undefined;
  const byLoaded = useLoad(byUrl, () => loadActivity(byUrl!, selection.query));
  const read = byLoaded.status === "ready" ? byLoaded.value : undefined;
  const split = activity && breakdown(spec, by, activity, read);
  const rows = pickedName !== undefined ? split?.rowsOf(pickedName) : undefined;

  return (
    <Page
      layout="workspace"
      title="Usage"
      description="What your agents used in the range, added up from their events when you open the page."
      panel={
        split && pickedName !== undefined && rows && (
          <PagePanel title={split.label(pickedName)} onClose={() => setPicked(undefined)}>
            <RowsPanel spec={spec} by={by} name={pickedName} activity={activity} selection={selection} rows={rows} />
          </PagePanel>
        )
      }
    >
      <SelectionBar selection={selection} agents={agentsIn(activity?.groups ?? [])}>
        <ReadTime loaded={loaded} />
      </SelectionBar>
      <LoadState loaded={loaded} what="activity" />
      {loaded.status === "loading" && (
        <>
          <TilesSkeleton count={MEASURES.length - 1} />
          <ChartSkeleton title={spec.label} className="at-usage-chart" />
        </>
      )}
      {activity &&
        (activity.groups.length === 0 ? (
          <EmptyRange what="agent activity" />
        ) : (
          <div className={["at-usage", staleClass(loaded)].filter(Boolean).join(" ")}>
            {(activity.isTruncated || read?.isTruncated) && <TruncatedNote />}
            <div className="at-metrics" role="group" aria-label="Measures">
              {offered.map((m) => (
                <Metric
                  key={m.id}
                  className="at-tile"
                  label={m.label}
                  value={m.format(total(activity.groups, m.measure))}
                  role="button"
                  tabIndex={0}
                  aria-pressed={m.id === spec.id}
                  onClick={() => set("measure", m.id === offered[0].id ? undefined : m.id)}
                  onKeyDown={(e) => {
                    if (e.key !== "Enter" && e.key !== " ") return;
                    e.preventDefault();
                    set("measure", m.id === offered[0].id ? undefined : m.id);
                  }}
                />
              ))}
            </div>
            <UsageChart
              spec={spec}
              split={split!}
              buckets={activity.buckets}
              loaded={byRead ? byLoaded : undefined}
              picked={pickedName}
              onPick={(name) => setPicked({ key: pickKey, name })}
              control={
                <SegmentedControl
                  label="Break down by"
                  size="sm"
                  value={by}
                  onValueChange={(value) => set("by", value === spec.by[0] ? undefined : value)}
                  options={spec.by.map((b) => ({ value: b, label: BY_LABELS[b] }))}
                />
              }
            />
          </div>
        ))}
    </Page>
  );
}

/** The chart of the picked measure, split as the reader asked, with a key that opens each part. */
function UsageChart({ spec, split, buckets, loaded, picked, onPick, control }: {
  spec: MeasureSpec;
  split: Breakdown;
  buckets: readonly number[];
  /** The breakdown's own read, when it needs one. */
  loaded: Loaded<Activity> | undefined;
  picked: string | undefined;
  onPick: (name: string) => void;
  control: ReactNode;
}) {
  const actions = (
    <span className="at-chart-control">
      <span className="at-note">Break down by</span>
      {control}
    </span>
  );
  if (loaded?.status === "loading") return <ChartSkeleton title={spec.label} actions={actions} className="at-usage-chart" />;
  if (loaded?.status === "error") {
    return (
      <Card className="at-chart at-usage-chart" title={spec.label} actions={actions}>
        <LoadState loaded={loaded} what="the breakdown" />
      </Card>
    );
  }
  return (
    <>
      <ChartCard
        className="at-usage-chart"
        title={spec.label}
        actions={actions}
        buckets={buckets}
        series={split.series}
        stacked
        note={spec.empty}
        legend={{
          label: split.label,
          format: spec.format,
          picked,
          onPick: (name) => (split.rowsOf(name) ? () => onPick(name) : undefined),
        }}
      />
      {split.note && <p className="at-note">{split.note}</p>}
    </>
  );
}

/** The side panel of one part of a chart: its figures, for a model or a tool, and the newest rows
 * behind it, each linked to its session. */
function RowsPanel({ spec, by, name, activity, selection, rows }: {
  spec: MeasureSpec;
  by: ById;
  name: string;
  activity: Activity;
  selection: Selection;
  rows: { of: CallsOf; filter: CallFilter };
}) {
  const url = callsUrl(selection.query, rows.of, rows.filter);
  const loaded = useLoad(url, () => loadCalls(url));
  return (
    <div className="at-rows-panel">
      {by === "model" && <ModelFacts groups={activity.groups.filter((g) => modelOf(g) === name)} />}
      {by === "tool" && name !== MODEL_REQUESTS && <ToolFacts groups={activity.groups.filter((g) => g.kind === "tool_result" && g.tool === name)} />}
      <h3 className="at-panel-heading">Newest {rows.of === "api_error" ? "failed model requests" : spec.rows}</h3>
      <LoadState loaded={loaded} what={spec.rows} />
      {loaded.status === "loading" && <ListSkeleton rows={8} />}
      {loaded.status === "ready" &&
        (loaded.value.length === 0 ? (
          <p className="at-note">None in this range.</p>
        ) : (
          <>
            <ul className="at-list at-calls">
              {loaded.value.map((call, i) => (
                <li key={`${call.sessionId}-${call.observedAt}-${i}`}>
                  <CallRow call={call} />
                </li>
              ))}
            </ul>
            <p className="at-note">The {compact(loaded.value.length)} newest in the range.</p>
          </>
        ))}
    </div>
  );
}

function CallRow({ call }: { call: Call }) {
  const at = call.at ?? call.observedAt;
  const kind = call.kind === "tool_result" ? "tool" : call.kind === "prompt" || call.kind === "api_error" ? undefined : "llm";
  const what = call.kind === "prompt" ? "Prompt" : call.kind === "api_error" ? `Failed request${call.model ? ` to ${call.model}` : ""}` : (call.tool ?? call.model ?? "Call");
  const figure =
    call.kind === "tool_result"
      ? [call.failed ? "Failed" : "Returned", call.durationMs !== undefined ? took(call.durationMs) : undefined]
      : [call.inputTokens !== undefined || call.outputTokens !== undefined ? `${compact((call.inputTokens ?? 0) + (call.outputTokens ?? 0))} tokens` : undefined, call.costUsd ? usd(call.costUsd) : undefined];
  const body = (
    <>
      <span className="at-call-what">{what}</span>
      <span className="at-muted">{clock(at)}</span>
      <span className="at-call-detail">
        {agentName(call.agent)}
        {figure.filter(Boolean).map((f) => ` · ${f}`)}
        {call.conversationId && ` · session ${shortId(call.conversationId)}`}
      </span>
    </>
  );
  if (!call.conversationId) return <div className="at-call">{body}</div>;
  return (
    <Link className={`at-call${call.failed || call.kind === "api_error" ? " is-failed" : ""}`} to={conversationPath({ id: call.conversationId, firstSeen: call.observedAt, startedAt: undefined }, kind && { kind, at })}>
      {body}
    </Link>
  );
}

/** A model's figures in the range. */
function ModelFacts({ groups }: { groups: readonly ActivityGroup[] }) {
  const sum = (measure: Measure) => total(groups, measure);
  const calls = sum(measures.llmCalls);
  const cost = sum(measures.cost);
  const agents = [...totalsBy(groups, (g) => (g.llmCalls && g.agent ? agentOf(g) : undefined), () => 0, () => 0).keys()];
  return (
    <DescriptionList>
      <DescriptionItem term="LLM calls">{count(calls)}</DescriptionItem>
      <DescriptionItem term="Input tokens">{compact(sum(measures.inputTokens))}</DescriptionItem>
      <DescriptionItem term="Output tokens">{compact(sum(measures.outputTokens))}</DescriptionItem>
      {sum(measures.cacheReadTokens) + sum(measures.cacheWriteTokens) > 0 && (
        <>
          <DescriptionItem term="Cache read">{compact(sum(measures.cacheReadTokens))}</DescriptionItem>
          <DescriptionItem term="Cache write">{compact(sum(measures.cacheWriteTokens))}</DescriptionItem>
        </>
      )}
      {calls > 0 && <DescriptionItem term="Output per call">{compact(sum(measures.outputTokens) / calls)}</DescriptionItem>}
      {cost > 0 && <DescriptionItem term="Cost">{usd(cost)}</DescriptionItem>}
      <DescriptionItem term="Agents">{agents.join(", ")}</DescriptionItem>
    </DescriptionList>
  );
}

/** A tool's figures in the range. */
function ToolFacts({ groups }: { groups: readonly ActivityGroup[] }) {
  const calls = total(groups, (g) => g.rows);
  const failures = total(groups, measures.toolFailures);
  const timed = total(groups, (g) => g.timed);
  const longest = Math.max(0, ...groups.map((g) => g.maxDurationMs ?? 0));
  const agents = [...totalsBy(groups, (g) => (g.agent ? agentOf(g) : undefined), () => 0, () => 0).keys()];
  return (
    <DescriptionList>
      <DescriptionItem term="Calls">{count(calls)}</DescriptionItem>
      <DescriptionItem term="Failures">{count(failures)}</DescriptionItem>
      {calls > 0 && <DescriptionItem term="Failure rate">{percent(failures / calls)}</DescriptionItem>}
      {timed > 0 && <DescriptionItem term="Average time">{took(total(groups, (g) => g.durationMs) / timed)}</DescriptionItem>}
      {timed > 0 && <DescriptionItem term="Longest">{took(longest)}</DescriptionItem>}
      <DescriptionItem term="Agents">{agents.join(", ")}</DescriptionItem>
    </DescriptionList>
  );
}

function percent(share: number): string {
  if (share === 0) return "0%";
  return share < 0.001 ? "<0.1%" : `${(share * 100).toFixed(share < 0.1 ? 1 : 0)}%`;
}
