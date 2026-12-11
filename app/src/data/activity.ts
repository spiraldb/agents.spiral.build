import { agentName } from "../format.ts";
import { api } from "../spiral/session.ts";
import { num, rowsOf, str, useLoad } from "./load.ts";
import { projectApi } from "./projects.ts";
import { withRollupSwitch } from "./rollups.ts";
import { useSelection } from "./selection.ts";

/** The rows of one bucket, agent, kind, failure, model and tool, added up. */
export interface ActivityGroup {
  bucket: number;
  agent?: string;
  kind: string;
  model?: string;
  /** For tool results only: every agent reports a tool once it returned. */
  tool?: string;
  failed?: boolean;
  rows: number;
  /** Rows that report a model request's usage. */
  llmCalls: number;
  inputTokens: number;
  outputTokens: number;
  cacheReadTokens: number;
  cacheWriteTokens: number;
  /** The group's tokens at its model's list prices; undefined when the model has none, so its
   * tokens are unpriced. */
  estimatedCostUsd?: number;
  durationMs: number;
  /** Rows that reported a duration. */
  timed: number;
  maxDurationMs?: number;
}

export interface Activity {
  bucketMs: number;
  /** The day the list prices behind the estimated costs were checked. */
  pricesChecked: string;
  /** Whether the range had more groups than one read keeps apart. */
  isTruncated: boolean;
  groups: ActivityGroup[];
  /** Every bucket start in the range, oldest first. */
  buckets: number[];
}

/** What a breakdown's read groups by besides bucket and agent. */
export type ActivityBy = "user" | "repo";

/** The rows of one bucket, agent and person or repository, added up across kinds and models: a
 * read by person or repository counts the kinds of row the pages draw by person in each group,
 * and the backend prices each model's tokens before it adds them up. */
export interface BreakdownGroup {
  bucket: number;
  agent?: string;
  /** In a read by person: the person the agent reports. */
  user?: string;
  /** In a read by repository: the repository the agent reports. */
  repo?: string;
  rows: number;
  agentRuns: number;
  llmCalls: number;
  inputTokens: number;
  outputTokens: number;
  cacheReadTokens: number;
  cacheWriteTokens: number;
  /** The tokens of priced models at their list prices. */
  estimatedCostUsd: number;
  /** Tokens of models without list prices, which the estimate leaves out. */
  unpricedTokens: number;
  toolCalls: number;
  toolFailures: number;
  errors: number;
}

/** A read by person or repository. */
export interface BreakdownActivity {
  /** Whether the range had more groups than one read keeps apart. */
  isTruncated: boolean;
  groups: BreakdownGroup[];
  /** Every bucket start in the range, oldest first. */
  buckets: number[];
  /** The sessions of each person or repository, by its value; rows that report none count under
   * undefined. */
  sessions: Map<string | undefined, number>;
}

export function activityUrl(query: URLSearchParams, by?: ActivityBy): string {
  const params = new URLSearchParams(query);
  if (by) params.set("by", by);
  return projectApi(`/activity?${withRollupSwitch(params)}`);
}

export async function loadActivity(url: string, query: URLSearchParams): Promise<Activity> {
  const got = await api<{
    bucketMs: number;
    pricesChecked: string;
    isTruncated: boolean;
    groups: Record<string, unknown[]>;
  }>(url);
  const groups = rowsOf(got.groups).map(
    (g): ActivityGroup => ({
      bucket: num(g.bucket) ?? 0,
      agent: str(g.agent),
      kind: str(g.kind) ?? "other",
      model: str(g.model),
      tool: str(g.tool_name),
      failed: typeof g.tool_failed === "boolean" ? g.tool_failed : undefined,
      rows: num(g.rows) ?? 0,
      llmCalls: num(g.llm_calls) ?? 0,
      inputTokens: num(g.input_tokens) ?? 0,
      outputTokens: num(g.output_tokens) ?? 0,
      cacheReadTokens: num(g.cache_read_tokens) ?? 0,
      cacheWriteTokens: num(g.cache_write_tokens) ?? 0,
      estimatedCostUsd: num(g.estimated_cost_usd),
      durationMs: num(g.duration_ms) ?? 0,
      timed: num(g.timed) ?? 0,
      maxDurationMs: num(g.max_duration_ms),
    }),
  );
  return { bucketMs: got.bucketMs, pricesChecked: got.pricesChecked, isTruncated: got.isTruncated, groups, buckets: bucketsOf(query, got.bucketMs) };
}

async function loadBreakdown(url: string, query: URLSearchParams): Promise<BreakdownActivity> {
  const got = await api<{ bucketMs: number; isTruncated: boolean; groups: Record<string, unknown[]>; sessions: Record<string, unknown[]> }>(url);
  const groups = rowsOf(got.groups).map(
    (g): BreakdownGroup => ({
      bucket: num(g.bucket) ?? 0,
      agent: str(g.agent),
      user: str(g.user_id),
      repo: str(g.repo),
      rows: num(g.rows) ?? 0,
      agentRuns: num(g.agent_runs) ?? 0,
      llmCalls: num(g.llm_calls) ?? 0,
      inputTokens: num(g.input_tokens) ?? 0,
      outputTokens: num(g.output_tokens) ?? 0,
      cacheReadTokens: num(g.cache_read_tokens) ?? 0,
      cacheWriteTokens: num(g.cache_write_tokens) ?? 0,
      estimatedCostUsd: num(g.estimated_cost_usd) ?? 0,
      unpricedTokens: num(g.unpriced_tokens) ?? 0,
      toolCalls: num(g.tool_calls) ?? 0,
      toolFailures: num(g.tool_failures) ?? 0,
      errors: num(g.errors) ?? 0,
    }),
  );
  const sessions = new Map(rowsOf(got.sessions).map((r) => [str(r.user_id ?? r.repo), num(r.sessions) ?? 0]));
  return { isTruncated: got.isTruncated, groups, buckets: bucketsOf(query, got.bucketMs), sessions };
}

/** Every bucket start in the query's range, oldest first. */
function bucketsOf(query: URLSearchParams, bucketMs: number): number[] {
  const fromMs = Number(query.get("from_ms"));
  const toMs = Number(query.get("to_ms"));
  const buckets: number[] = [];
  for (let at = Math.floor(fromMs / bucketMs) * bucketMs; at < toMs; at += bucketMs) buckets.push(at);
  return buckets;
}

function allTokens(g: ActivityGroup): number {
  return g.inputTokens + g.outputTokens + g.cacheReadTokens + g.cacheWriteTokens;
}

/** What the pages count, the same way on every page and in every read. */
export const measures = {
  /** An agent run starts with a prompt, the developer's or a subagent's. */
  agentRuns: (g: ActivityGroup) => (g.kind === "prompt" ? g.rows : 0),
  /** A request to a model: agents report each one's usage once, on the request or on the first row
   * of the message the model returned. */
  llmCalls: (g: ActivityGroup) => g.llmCalls,
  toolCalls: (g: ActivityGroup) => (g.kind === "tool_result" ? g.rows : 0),
  toolFailures: (g: ActivityGroup) => (g.kind === "tool_result" && g.failed ? g.rows : 0),
  /** Failed tools and failed model requests. */
  errors: (g: ActivityGroup) => ((g.kind === "tool_result" && g.failed) || g.kind === "api_error" ? g.rows : 0),
  /** Input and output tokens; cached input counts apart. */
  tokens: (g: ActivityGroup) => g.inputTokens + g.outputTokens,
  inputTokens: (g: ActivityGroup) => g.inputTokens,
  outputTokens: (g: ActivityGroup) => g.outputTokens,
  cacheReadTokens: (g: ActivityGroup) => g.cacheReadTokens,
  cacheWriteTokens: (g: ActivityGroup) => g.cacheWriteTokens,
  /** Estimated: each model's tokens at its list prices. */
  cost: (g: ActivityGroup) => g.estimatedCostUsd ?? 0,
  /** Tokens of every type, cached included: what a cost is estimated from. */
  allTokens,
  /** Tokens of a model without list prices, which no estimate includes. */
  unpricedTokens: (g: ActivityGroup) => (g.estimatedCostUsd === undefined ? allTokens(g) : 0),
  /** Failed model requests: they report no usage, so they are not LLM calls. */
  failedRequests: (g: ActivityGroup) => (g.kind === "api_error" ? g.rows : 0),
} satisfies Record<string, (g: ActivityGroup) => number>;

export type Measure = (g: ActivityGroup) => number;

/** The same measures over a read by person or repository, which counts them in each group. */
export const breakdownMeasures = {
  agentRuns: (g: BreakdownGroup) => g.agentRuns,
  llmCalls: (g: BreakdownGroup) => g.llmCalls,
  toolCalls: (g: BreakdownGroup) => g.toolCalls,
  toolFailures: (g: BreakdownGroup) => g.toolFailures,
  errors: (g: BreakdownGroup) => g.errors,
  tokens: (g: BreakdownGroup) => g.inputTokens + g.outputTokens,
  cost: (g: BreakdownGroup) => g.estimatedCostUsd,
  allTokens: (g: BreakdownGroup) => g.inputTokens + g.outputTokens + g.cacheReadTokens + g.cacheWriteTokens,
  unpricedTokens: (g: BreakdownGroup) => g.unpricedTokens,
} satisfies Record<string, (g: BreakdownGroup) => number>;

export function total(groups: readonly ActivityGroup[], measure: Measure): number {
  let sum = 0;
  for (const g of groups) sum += measure(g);
  return sum;
}

/** The share of the groups' tokens whose model has no list price, 0 when they used none. */
export function unpricedShare(groups: readonly ActivityGroup[]): number {
  const tokens = total(groups, measures.allTokens);
  return tokens ? total(groups, measures.unpricedTokens) / tokens : 0;
}

/** A measure per bucket for one name. */
export interface NamedSeries {
  name: string;
  values: number[];
  total: number;
  color: string;
}

/** The name the series of the rest is drawn under. */
export const OTHER = "Other";
/** Series a chart draws apart; the rest add up under OTHER. */
const MOST_SERIES = 6;
const SLOTS = 6;
const OTHER_COLOR = "var(--sp-ink-muted)";
/** Each name's color slot, kept for as long as the page is open: a range or filter that changes
 * which names a chart draws does not repaint the names it keeps. Agents start with the colors the
 * rest of the app gives them. */
const slots = new Map<string, Map<string, number>>([
  [
    "agents",
    new Map([
      [agentName("claude_code"), 1],
      [agentName("codex"), 4],
    ]),
  ],
]);

/** The color of `name` among the names of `family`, such as models or tools: its slot's, or
 * undefined when every slot is taken by another name. A name in `drawn`, the names one chart
 * draws apart, may take the slot of a name that chart does not draw. */
function slotColor(family: string, name: string, drawn?: ReadonlySet<string>): string | undefined {
  let names = slots.get(family);
  if (!names) slots.set(family, (names = new Map()));
  let slot = names.get(name);
  if (slot === undefined) {
    const used = new Set(names.values());
    slot = Array.from({ length: SLOTS }, (_, i) => i).find((i) => !used.has(i));
    if (slot === undefined && drawn) {
      const [other, freed] = [...names].find(([held]) => !drawn.has(held)) ?? [];
      if (other !== undefined) names.delete(other);
      slot = freed;
    }
    if (slot === undefined) return undefined;
    names.set(name, slot);
  }
  return `var(--sp-chart-${slot + 1})`;
}

/** The color of `name` among the names of `family`; a name without a slot of its own takes
 * OTHER's. */
export function colorOf(family: string, name: string): string {
  return (name !== OTHER && slotColor(family, name)) || OTHER_COLOR;
}

/**
 * `measure` per bucket for each name that `nameOf` gives a group, the largest MOST_SERIES apart
 * and the rest under OTHER. A name keeps its color on every chart of its family for as long as
 * the charts draw it; one that a chart draws takes over the color of a name that chart does not.
 * Groups without a name are left out.
 */
export function seriesBy<G extends { bucket: number }>(
  activity: { buckets: readonly number[]; groups: readonly G[] },
  family: string,
  nameOf: (g: G) => string | undefined,
  measure: (g: G) => number,
): NamedSeries[] {
  const index = new Map(activity.buckets.map((at, i) => [at, i]));
  const byName = new Map<string, number[]>();
  for (const g of activity.groups) {
    const value = measure(g);
    const name = value ? nameOf(g) : undefined;
    const i = index.get(g.bucket);
    if (name === undefined || i === undefined) continue;
    let values = byName.get(name);
    if (!values) byName.set(name, (values = new Array(activity.buckets.length).fill(0)));
    values[i] += value;
  }
  const ranked = [...byName].map(([name, values]) => ({ name, values, total: values.reduce((a, b) => a + b, 0) })).sort((a, b) => b.total - a.total);
  const drawn = new Set(ranked.slice(0, MOST_SERIES).map((r) => r.name));
  const kept: NamedSeries[] = [];
  const rest = new Array<number>(activity.buckets.length).fill(0);
  for (const r of ranked) {
    const color = drawn.has(r.name) ? slotColor(family, r.name, drawn) : undefined;
    if (color) kept.push({ ...r, color });
    else r.values.forEach((v, i) => (rest[i] += v));
  }
  const restTotal = rest.reduce((a, b) => a + b, 0);
  if (restTotal) kept.push({ name: OTHER, values: rest, total: restTotal, color: OTHER_COLOR });
  return kept;
}

/** One measure per bucket over every group. */
export function seriesOf(activity: Activity, name: string, measure: Measure, color: string): NamedSeries {
  const index = new Map(activity.buckets.map((at, i) => [at, i]));
  const values = new Array<number>(activity.buckets.length).fill(0);
  for (const g of activity.groups) {
    const i = index.get(g.bucket);
    if (i !== undefined) values[i] += measure(g);
  }
  return { name, values, total: values.reduce((a, b) => a + b, 0), color };
}

/** Totals per name that `nameOf` gives a group. */
export function totalsBy<T, G = ActivityGroup>(
  groups: readonly G[],
  nameOf: (g: G) => string | undefined,
  add: (sum: T, g: G) => T,
  empty: () => T,
): Map<string, T> {
  const sums = new Map<string, T>();
  for (const g of groups) {
    const name = nameOf(g);
    if (name === undefined) continue;
    sums.set(name, add(sums.get(name) ?? empty(), g));
  }
  return sums;
}

/** The agents in the groups, most rows first. */
export function agentsIn(groups: readonly ActivityGroup[]): string[] {
  const rows = totalsBy(groups, (g) => g.agent, (sum: number, g) => sum + g.rows, () => 0);
  return [...rows].sort((a, b) => b[1] - a[1]).map(([agent]) => agent);
}

/** The URL's selection and its activity, read once per range and shared by the pages that use it. */
export function useActivity() {
  const selection = useSelection();
  const url = activityUrl(selection.query);
  // Another range re-reads the same figures: keep the last ones on screen until it arrives.
  const loaded = useLoad(url, () => loadActivity(url, selection.query), { keepPrevious: true });
  return { selection, loaded, activity: loaded.status === "ready" ? loaded.value : undefined };
}

/** A group's model as the agent named it, the name the calls read filters by. Claude Code's
 * `<synthetic>` placeholder names none. */
export const modelOf = (g: ActivityGroup) => (g.model && g.model !== "<synthetic>" ? g.model : undefined);
/** A group's agent by its name. */
export const agentOf = (g: { agent?: string }) => agentName(g.agent);

/** The URL's selection read by person or repository, shared by the pages that use it. */
export function useBreakdown(by: ActivityBy | undefined) {
  const selection = useSelection();
  const url = by ? activityUrl(selection.query, by) : undefined;
  return useLoad(url, () => loadBreakdown(url!, selection.query), { keepPrevious: true });
}

/** The people or repositories with rows in the URL's selection, most rows first. */
export function useBreakdownValues(by: ActivityBy): string[] {
  const loaded = useBreakdown(by);
  if (loaded.status !== "ready") return [];
  const valueOf = (g: BreakdownGroup) => (by === "user" ? g.user : g.repo);
  const rows = totalsBy(loaded.value.groups, valueOf, (sum: number, g) => sum + g.rows, () => 0);
  return [...rows].sort((a, b) => b[1] - a[1]).map(([value]) => value);
}
