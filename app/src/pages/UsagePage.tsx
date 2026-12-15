import { Page, PagePanel } from "@spiraldb/appkit";
import { Card, DescriptionItem, DescriptionList, Metric, SegmentedControl } from "@spiraldb/react/controls";
import { useState, type ReactNode } from "react";
import { Link, useSearchParams } from "react-router-dom";

import { conversationPath } from "../components/ConversationTable.tsx";
import { ChartCard, EmptyRange, EventsUnavailable, LoadState, ReadTime, SelectionBar, TruncatedNote, staleClass } from "../components/Dashboard.tsx";
import { ChartSkeleton, ListSkeleton, TilesSkeleton } from "../components/Skeletons.tsx";
import {
  OTHER,
  agentOf,
  agentsIn,
  breakdownMeasures,
  colorOf,
  measures,
  modelOf,
  seriesBy,
  seriesOf,
  total,
  totalsBy,
  unpricedShare,
  useActivity,
  useBreakdown,
  useBreakdownValues,
  type Activity,
  type ActivityBy,
  type ActivityGroup,
  type BreakdownActivity,
  type BreakdownGroup,
  type Measure,
  type NamedSeries,
} from "../data/activity.ts";
import { callsUrl, loadCalls, type Call, type CallFilter, type CallsOf } from "../data/calls.ts";
import { useLoad, type Loaded } from "../data/load.ts";
import type { Selection } from "../data/selection.ts";
import { agentName, clock, compact, compactUsd, count, personName, repoName, shortId, took, usd } from "../format.ts";

type MeasureId = "cost" | "people" | "runs" | "llm" | "tokens" | "tools" | "errors";
type ById = "agent" | "model" | "tool" | "user" | "repo" | "tokenTypes";

/** One of the page's totals: what it counts, and the rows behind it. */
interface MeasureSpec {
  id: MeasureId;
  label: string;
  measure: Measure;
  /** The same measure over a read by person or repository. */
  split: (g: BreakdownGroup) => number;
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
const NO_PEOPLE = "No agent reported who ran it in this range.";

const MEASURES: readonly MeasureSpec[] = [
  { id: "cost", label: "Cost", measure: measures.cost, split: breakdownMeasures.cost, format: compactUsd, of: "llm", rows: "LLM calls", by: ["user", "repo", "model", "agent"], empty: NO_USAGE },
  { id: "people", label: "Active people", measure: () => 0, split: () => 0, format: compact, of: "prompt", rows: "agent runs", by: ["agent"], empty: NO_PEOPLE },
  { id: "runs", label: "Agent runs", measure: measures.agentRuns, split: breakdownMeasures.agentRuns, format: compact, of: "prompt", rows: "agent runs", by: ["agent", "user", "repo"], empty: "No agent run started in this range." },
  { id: "llm", label: "LLM calls", measure: measures.llmCalls, split: breakdownMeasures.llmCalls, format: compact, of: "llm", rows: "LLM calls", by: ["agent", "model", "user", "repo"], empty: NO_USAGE },
  { id: "tokens", label: "Tokens", measure: measures.tokens, split: breakdownMeasures.tokens, format: compact, of: "llm", rows: "LLM calls", by: ["agent", "model", "tokenTypes", "user", "repo"], empty: NO_USAGE },
  { id: "tools", label: "Tool calls", measure: measures.toolCalls, split: breakdownMeasures.toolCalls, format: compact, of: "tool", rows: "tool calls", by: ["agent", "tool", "user", "repo"], empty: "No tool returned in this range." },
  { id: "errors", label: "Errors", measure: measures.errors, split: breakdownMeasures.errors, format: compact, of: "error", rows: "errors", by: ["agent", "tool", "user", "repo"], empty: "No tool or model request failed in this range." },
];

/** Cost opens the page while list prices cover at least this share of the range's tokens. */
const MOST_TOKENS_PRICED = 0.5;

const BY_LABELS: Record<ById, string> = {
  agent: "Agent",
  model: "Model",
  tool: "Tool",
  user: "Person",
  repo: "Repository",
  tokenTypes: "Token types",
};

/** The read a measure's breakdown needs besides the page's own, which groups by model and tool:
 * people are counted in the read by person. */
function byRead(spec: MeasureSpec, by: ById): ActivityBy | undefined {
  if (spec.id === "people") return "user";
  return by === "user" || by === "repo" ? by : undefined;
}

/** Series names that stand for no value of their column. */
const NOT_REPORTED = "\u0000not-reported";
const MODEL_REQUESTS = "\u0000model-requests";

/** One measure split by one breakdown: the series, how they read, and the rows behind each. */
interface Breakdown {
  series: NamedSeries[];
  /** The bucket starts of the read the series come from, one per value. While another range
   * loads, the page's read and a breakdown's own read may each still hold the previous range. */
  buckets: readonly number[];
  label: (name: string) => string;
  /** The rows behind a series; undefined for one that names no one thing, such as Other. */
  rowsOf: (name: string) => { of: CallsOf; filter: CallFilter } | undefined;
  note?: string;
}

function breakdown(spec: MeasureSpec, by: ById, activity: Activity, read: BreakdownActivity | undefined): Breakdown {
  const plain = (name: string) => name;
  const one = (name: string, filter: CallFilter) => (name === OTHER ? undefined : { of: spec.of, filter });
  // The chart names agents as people read them; the calls read filters by the agent's own name.
  const rawAgents = new Map(activity.groups.filter((g) => g.agent).map((g) => [agentOf(g), g.agent!]));
  const agentRows = (name: string) => (rawAgents.has(name) ? one(name, { agent: rawAgents.get(name) }) : undefined);
  const readBuckets = read?.buckets ?? activity.buckets;
  if (spec.id === "people") {
    return {
      series: read ? peopleBy(read, "agents", (g) => (g.agent ? agentOf(g) : undefined)) : [],
      buckets: readBuckets,
      label: plain,
      rowsOf: agentRows,
      note: "Each bar counts the people with activity in its bucket; each key entry, the people in the whole range.",
    };
  }
  switch (by) {
    case "agent":
      return {
        series: seriesBy(activity, "agents", (g) => (g.agent ? agentOf(g) : undefined), spec.measure),
        buckets: activity.buckets,
        label: plain,
        rowsOf: agentRows,
      };
    case "model":
      return {
        series: seriesBy(activity, "models", modelOf, spec.measure),
        buckets: activity.buckets,
        label: plain,
        rowsOf: (name) => one(name, { model: name }),
      };
    case "tool": {
      // Failed model requests are errors of no tool.
      const toolOf = (g: ActivityGroup) => (spec.id === "errors" && g.kind === "api_error" ? MODEL_REQUESTS : g.tool);
      return {
        series: seriesBy(activity, "tools", toolOf, spec.measure),
        buckets: activity.buckets,
        label: (name) => (name === MODEL_REQUESTS ? "Model requests" : name),
        rowsOf: (name) => (name === MODEL_REQUESTS ? { of: "api_error", filter: {} } : one(name, { tool: name })),
      };
    }
    case "user":
    case "repo": {
      const isUser = by === "user";
      const valueOf = (g: BreakdownGroup) => (isUser ? g.user : g.repo);
      return {
        series: read ? seriesBy(read, isUser ? "people" : "repos", (g) => valueOf(g) ?? NOT_REPORTED, spec.split) : [],
        buckets: readBuckets,
        label: (name) => (name === NOT_REPORTED ? "Not reported" : isUser ? personName(name) : (repoName(name) ?? name)),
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
        buckets: activity.buckets,
        label: plain,
        rowsOf: () => undefined,
        note: "Tokens counts input and output; cache reads and writes are counted apart.",
      };
  }
}

/** What the team's agents used in the range: a total per measure, each the selector of one chart
 * that splits it, the newest rows behind any part of it, and how often tools and models failed. */
export function UsagePage() {
  const { selection, loaded, activity } = useActivity();
  const [params, setParams] = useSearchParams();
  // The read by person counts the range's people, and names them for the filter.
  const people = useBreakdown("user");
  const repos = useBreakdownValues("repo");
  const unpriced = activity ? unpricedShare(activity.groups) : 0;
  const isCostDefault = activity !== undefined && total(activity.groups, measures.allTokens) > 0 && 1 - unpriced >= MOST_TOKENS_PRICED;
  const fallback = MEASURES.find((m) => m.id === (isCostDefault ? "cost" : "tokens"))!;
  const spec = MEASURES.find((m) => m.id === params.get("measure")) ?? fallback;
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

  const needs = byRead(spec, by);
  const byLoaded = useBreakdown(needs === "user" ? undefined : needs);
  if (loaded.status === "error" && loaded.httpStatus === 404) {
    return <EventsUnavailable title="Usage" onRetry={selection.refresh} />;
  }
  const readLoaded = needs === "user" ? people : needs ? byLoaded : undefined;
  const read = readLoaded?.status === "ready" ? readLoaded.value : undefined;
  const peopleRead = people.status === "ready" ? people.value : undefined;
  const split = activity && breakdown(spec, by, activity, read);
  const rows = pickedName !== undefined ? split?.rowsOf(pickedName) : undefined;
  const figure = (m: MeasureSpec): string => {
    if (m.id !== "people") return m.format(total(activity!.groups, m.measure));
    return peopleRead ? compact(distinct(peopleRead.groups, (g) => g.user).size) : "—";
  };

  return (
    <Page
      layout="workspace"
      title="Usage"
      description={`What the team's agents used in the range, added up from their events when the page opens. Cost is estimated from each model's tokens at list prices checked on ${activity?.pricesChecked ?? "…"}; tokens of models without a list price are counted apart.`}
      panel={
        split && pickedName !== undefined && rows && (
          <PagePanel title={split.label(pickedName)} onClose={() => setPicked(undefined)}>
            <RowsPanel spec={spec} by={by} name={pickedName} activity={activity} selection={selection} rows={rows} />
          </PagePanel>
        )
      }
    >
      <SelectionBar selection={selection} agents={agentsIn(activity?.groups ?? [])} people={peopleRead ? [...valuesOf(peopleRead.groups, (g) => g.user)] : []} repos={repos}>
        <ReadTime reads={[loaded, people, readLoaded]} />
      </SelectionBar>
      <LoadState loaded={loaded} what="activity" />
      {loaded.status === "loading" && (
        <>
          <TilesSkeleton count={MEASURES.length} />
          <ChartSkeleton title={spec.label} className="at-usage-chart" />
        </>
      )}
      {activity &&
        (activity.groups.length === 0 ? (
          <EmptyRange what="agent activity" />
        ) : (
          <div className={["at-usage", staleClass(loaded)].filter(Boolean).join(" ")}>
            {(activity.isTruncated || read?.isTruncated || peopleRead?.isTruncated) && <TruncatedNote />}
            <div className="at-metrics" role="group" aria-label="Measures">
              {MEASURES.map((m) => (
                <Metric
                  key={m.id}
                  className="at-tile"
                  label={m.label}
                  value={figure(m)}
                  change={m.id === "cost" && unpriced > 0 ? `${percent(unpriced)} of tokens unpriced` : undefined}
                  role="button"
                  tabIndex={0}
                  aria-pressed={m.id === spec.id}
                  onClick={() => set("measure", m.id === fallback.id ? undefined : m.id)}
                  onKeyDown={(e) => {
                    if (e.key !== "Enter" && e.key !== " ") return;
                    e.preventDefault();
                    set("measure", m.id === fallback.id ? undefined : m.id);
                  }}
                />
              ))}
            </div>
            <UsageChart
              spec={spec}
              split={split!}
              loaded={readLoaded}
              picked={pickedName}
              onPick={(name) => setPicked({ key: pickKey, name })}
              control={
                spec.by.length > 1 && (
                  <SegmentedControl
                    label="Break down by"
                    size="sm"
                    value={by}
                    onValueChange={(value) => set("by", value === spec.by[0] ? undefined : value)}
                    options={spec.by.map((b) => ({ value: b, label: BY_LABELS[b] }))}
                  />
                )
              }
            />
            {(by === "user" || by === "repo") && spec.id !== "people" && read && <TeamTable by={by} read={read} />}
            <Reliability groups={activity.groups} />
          </div>
        ))}
    </Page>
  );
}

/** The values `valueOf` gives the groups, most rows first. */
function valuesOf(groups: readonly BreakdownGroup[], valueOf: (g: BreakdownGroup) => string | undefined): string[] {
  const rows = totalsBy(groups, valueOf, (sum: number, g) => sum + g.rows, () => 0);
  return [...rows].sort((a, b) => b[1] - a[1]).map(([value]) => value);
}

/** The distinct values `valueOf` gives the groups; groups without one are left out. */
function distinct(groups: readonly BreakdownGroup[], valueOf: (g: BreakdownGroup) => string | undefined): Set<string> {
  return new Set(groups.map(valueOf).filter((v): v is string => v !== undefined));
}

/** People per bucket for each name `nameOf` gives a group, the most in the range first. Each
 * series' total is its people in the whole range, not the sum of its buckets: one person active in
 * two buckets is one person. */
function peopleBy(read: BreakdownActivity, family: string, nameOf: (g: BreakdownGroup) => string | undefined): NamedSeries[] {
  const index = new Map(read.buckets.map((at, i) => [at, i]));
  const byName = new Map<string, { buckets: Set<string>[]; all: Set<string> }>();
  for (const g of read.groups) {
    const name = nameOf(g);
    const i = index.get(g.bucket);
    if (name === undefined || g.user === undefined || i === undefined) continue;
    let sets = byName.get(name);
    if (!sets) byName.set(name, (sets = { buckets: read.buckets.map(() => new Set()), all: new Set() }));
    sets.buckets[i].add(g.user);
    sets.all.add(g.user);
  }
  return [...byName]
    .map(([name, sets]) => ({ name, values: sets.buckets.map((s) => s.size), total: sets.all.size, color: colorOf(family, name) }))
    .sort((a, b) => b.total - a.total);
}

/** The chart of the picked measure, split as the reader asked, with a key that opens each part. */
function UsageChart({ spec, split, loaded, picked, onPick, control }: {
  spec: MeasureSpec;
  split: Breakdown;
  /** The breakdown's own read, when it needs one. */
  loaded: Loaded<BreakdownActivity> | undefined;
  picked: string | undefined;
  onPick: (name: string) => void;
  control: ReactNode;
}) {
  const actions = control && (
    <span className="at-chart-control">
      <span className="at-note">Break down by</span>
      {control}
    </span>
  );
  if (loaded?.status === "loading") return <ChartSkeleton title={spec.label} actions={actions || undefined} className="at-usage-chart" />;
  if (loaded?.status === "error") {
    return (
      <Card className="at-chart at-usage-chart" title={spec.label} actions={actions || undefined}>
        <LoadState loaded={loaded} what="the breakdown" />
      </Card>
    );
  }
  return (
    <>
      <ChartCard
        className="at-usage-chart"
        title={spec.label}
        actions={actions || undefined}
        buckets={split.buckets}
        series={split.series}
        // One person may use two agents in a bucket, so people per agent are not stacked.
        stacked={spec.id !== "people"}
        mark={spec.id === "people" ? "line" : "bar"}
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

/** A person's or repository's figures in the range. */
interface TeamRow {
  name: string | undefined;
  sessions: number;
  cost: number;
  /** Input and output, as the Tokens total counts them. */
  tokens: number;
  /** Every type, cached included, which the unpriced share is a share of. */
  allTokens: number;
  unpricedTokens: number;
  toolCalls: number;
  toolFailures: number;
}

/** Every person or repository in the range with its sessions, estimated cost, tokens and tool
 * failure rate, the most cost first. */
function TeamTable({ by, read }: { by: "user" | "repo"; read: BreakdownActivity }) {
  const isUser = by === "user";
  const valueOf = (g: BreakdownGroup) => (isUser ? g.user : g.repo);
  const sums = new Map<string | undefined, TeamRow>();
  for (const g of read.groups) {
    const name = valueOf(g);
    let row = sums.get(name);
    if (!row) sums.set(name, (row = { name, sessions: read.sessions.get(name) ?? 0, cost: 0, tokens: 0, allTokens: 0, unpricedTokens: 0, toolCalls: 0, toolFailures: 0 }));
    row.cost += breakdownMeasures.cost(g);
    row.tokens += breakdownMeasures.tokens(g);
    row.allTokens += breakdownMeasures.allTokens(g);
    row.unpricedTokens += breakdownMeasures.unpricedTokens(g);
    row.toolCalls += breakdownMeasures.toolCalls(g);
    row.toolFailures += breakdownMeasures.toolFailures(g);
  }
  const rows = [...sums.values()].sort((a, b) => b.cost - a.cost || b.tokens - a.tokens);
  const label = (name: string | undefined) => (name === undefined ? "Not reported" : isUser ? personName(name) : (repoName(name) ?? name));
  const totalCost = rows.reduce((sum, r) => sum + r.cost, 0);
  const top = rows[0];
  const title =
    top && totalCost > 0
      ? `${label(top.name)} accounts for ${percent(top.cost / totalCost)} of the estimated cost`
      : `${compact(rows.length)} ${isUser ? (rows.length === 1 ? "person" : "people") : rows.length === 1 ? "repository" : "repositories"} in this range`;
  return (
    <Card className="at-chart at-team" title={title}>
      <div className="at-table-scroll">
        <table className="at-table">
          <thead>
            <tr>
              <th>{isUser ? "Person" : "Repository"}</th>
              <th className="is-num">Sessions</th>
              <th className="is-num">Cost</th>
              <th className="is-num">Tokens</th>
              <th className="is-num">Unpriced tokens</th>
              <th className="is-num">Tool calls</th>
              <th className="is-num">Tool failures</th>
            </tr>
          </thead>
          <tbody>
            {rows.map((r) => (
              <tr key={r.name ?? NOT_REPORTED}>
                <td className={r.name === undefined ? "at-muted" : "is-name"}>{label(r.name)}</td>
                <td className="is-num">{compact(r.sessions)}</td>
                <td className="is-num">{r.allTokens > 0 && r.unpricedTokens === r.allTokens ? <span className="at-muted">Unpriced</span> : usd(r.cost)}</td>
                <td className="is-num">{compact(r.tokens)}</td>
                <td className="is-num">{r.unpricedTokens ? percent(r.unpricedTokens / r.allTokens) : <span className="at-muted">—</span>}</td>
                <td className="is-num">{compact(r.toolCalls)}</td>
                <td className="is-num">{r.toolCalls ? percent(r.toolFailures / r.toolCalls) : <span className="at-muted">—</span>}</td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>
    </Card>
  );
}

/** Rows a reliability table lists, the most failures first. */
const RELIABILITY_ROWS = 8;

/** How often tools and model requests failed in the range, by tool and by model. */
function Reliability({ groups }: { groups: readonly ActivityGroup[] }) {
  const tools = rates(groups, (g) => (g.kind === "tool_result" ? g.tool : undefined), measures.toolCalls, measures.toolFailures);
  // A failed request reports no usage, so a model's requests are its LLM calls and its failures.
  const models = rates(groups, modelOf, (g) => measures.llmCalls(g) + measures.failedRequests(g), measures.failedRequests);
  if (tools.calls === 0 && models.calls === 0) return null;
  const parts = [
    tools.calls > 0 && `tool calls failed ${percent(tools.failures / tools.calls)} of the time`,
    models.calls > 0 && `model requests ${percent(models.failures / models.calls)}`,
  ].filter(Boolean);
  const title = parts.join(", ").replace(/^./, (c) => c.toUpperCase());
  return (
    <Card className="at-chart at-reliability" title={title}>
      <div className="at-reliability-tables">
        {tools.calls > 0 && <RateTable what="Tool" calls="Calls" rows={tools.rows} />}
        {models.calls > 0 && <RateTable what="Model" calls="Requests" rows={models.rows} />}
      </div>
    </Card>
  );
}

interface Rate {
  name: string;
  calls: number;
  failures: number;
}

/** Calls and failures per name `nameOf` gives a group, the most failures first, then the most calls. */
function rates(groups: readonly ActivityGroup[], nameOf: (g: ActivityGroup) => string | undefined, calls: Measure, failures: Measure) {
  const sums = totalsBy(groups, nameOf, (sum: Rate, g) => ({ ...sum, calls: sum.calls + calls(g), failures: sum.failures + failures(g) }), () => ({ name: "", calls: 0, failures: 0 }));
  const rows = [...sums].map(([name, r]) => ({ ...r, name })).filter((r) => r.calls > 0);
  rows.sort((a, b) => b.failures - a.failures || b.calls - a.calls);
  return { rows, calls: total(groups, calls), failures: total(groups, failures) };
}

function RateTable({ what, calls, rows }: { what: string; calls: string; rows: readonly Rate[] }) {
  const shown = rows.slice(0, RELIABILITY_ROWS);
  return (
    <div className="at-table-scroll">
      <table className="at-table">
        <thead>
          <tr>
            <th>{what}</th>
            <th className="is-num">{calls}</th>
            <th className="is-num">Failed</th>
            <th className="is-num">Rate</th>
          </tr>
        </thead>
        <tbody>
          {shown.map((r) => (
            <tr key={r.name}>
              <td className="is-name">{r.name}</td>
              <td className="is-num">{compact(r.calls)}</td>
              <td className={`is-num${r.failures ? " at-error-count" : ""}`}>{compact(r.failures)}</td>
              <td className="is-num">{percent(r.failures / r.calls)}</td>
            </tr>
          ))}
          {rows.length > shown.length && (
            <tr>
              <td className="at-muted" colSpan={4}>{compact(rows.length - shown.length)} more without more failures</td>
            </tr>
          )}
        </tbody>
      </table>
    </div>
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

/** One call behind a figure, linked to its session's timeline. */
export function CallRow({ call }: { call: Call }) {
  const at = call.at ?? call.observedAt;
  const kind = call.kind === "tool_result" ? "tool" : call.kind === "prompt" || call.kind === "api_error" ? undefined : "llm";
  const what = call.kind === "prompt" ? "Prompt" : call.kind === "api_error" ? `Failed request${call.model ? ` to ${call.model}` : ""}` : (call.tool ?? call.model ?? "Call");
  const figure =
    call.kind === "tool_result"
      ? [call.failed ? "Failed" : "Returned", call.durationMs !== undefined ? took(call.durationMs) : undefined]
      : [call.inputTokens !== undefined || call.outputTokens !== undefined ? `${compact((call.inputTokens ?? 0) + (call.outputTokens ?? 0))} tokens` : undefined];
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
      {cost > 0 && <DescriptionItem term="Estimated cost">{usd(cost)}</DescriptionItem>}
      {sum(measures.unpricedTokens) > 0 && <DescriptionItem term="Unpriced">No list price for this model</DescriptionItem>}
      {sum(measures.failedRequests) > 0 && <DescriptionItem term="Failed requests">{count(sum(measures.failedRequests))}</DescriptionItem>}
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
