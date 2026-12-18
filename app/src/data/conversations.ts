import { promptTitle } from "../sessionTitle.ts";
import { api } from "../spiral/api.ts";
import { num, rowsOf, str } from "./load.ts";
import { projectApi } from "./projects.ts";
import { withRollupSwitch } from "./rollups.ts";
import type { SessionOutcome, TraceEvent } from "./sessionEvents.ts";

/** How the list orders conversations, most first. */
export const ORDERS = [
  { id: "recent", label: "Newest" },
  { id: "cost", label: "Most cost" },
  { id: "tokens", label: "Most tokens" },
  { id: "errors", label: "Most failures" },
  { id: "longest", label: "Longest" },
] as const;
export type Order = (typeof ORDERS)[number]["id"];

/** A conversation's rows in the range, added up. */
export interface ConversationSummary {
  id: string;
  title?: string;
  firstPrompt?: string;
  agent?: string;
  user?: string;
  repo?: string;
  /** When its first and last rows in the range arrived. */
  firstSeen: number;
  lastSeen: number;
  /** When the agent says its first and last events happened. */
  startedAt?: number;
  endedAt?: number;
  events: number;
  prompts: number;
  responses: number;
  llmCalls: number;
  toolCalls: number;
  errors: number;
  inputTokens: number;
  outputTokens: number;
  cacheReadTokens: number;
  /** Its priced models' tokens at their list prices; undefined when every token it used is of a
   * model without one. */
  estimatedCostUsd?: number;
  /** Tokens of models without list prices, which the estimate leaves out. */
  unpricedTokens: number;
  tools: { name: string; calls: number; failures: number }[];
}

export interface ConversationPage {
  /** How many conversations the order ranks, when the read counted them; the latest are picked
   * from the range's newest rows without counting the rest. */
  total?: number;
  offset: number;
  pageSize: number;
  hasMore: boolean;
  isTruncated: boolean;
  conversations: ConversationSummary[];
}

export function conversationsUrl(query: URLSearchParams, order: Order, offset: number): string {
  const params = new URLSearchParams(query);
  if (order !== "recent") params.set("order", order);
  if (offset) params.set("offset", String(offset));
  return projectApi(`/conversations?${withRollupSwitch(params)}`);
}

export async function loadConversations(url: string): Promise<ConversationPage> {
  const got = await api<Omit<ConversationPage, "conversations" | "total"> & { total: number | null; conversations: Record<string, unknown[]> }>(url);
  const conversations = rowsOf(got.conversations).map(
    (c): ConversationSummary => ({
      id: str(c.root_session_id) ?? "",
      title: str(c.title),
      firstPrompt: str(c.first_prompt),
      agent: str(c.agent),
      user: str(c.user_id),
      repo: str(c.repo),
      firstSeen: num(c.first_seen) ?? 0,
      lastSeen: num(c.last_seen) ?? 0,
      startedAt: num(c.started_at),
      endedAt: num(c.ended_at),
      events: num(c.rows) ?? 0,
      prompts: num(c.prompts) ?? 0,
      responses: num(c.responses) ?? 0,
      llmCalls: num(c.llm_calls) ?? 0,
      toolCalls: num(c.tool_calls) ?? 0,
      errors: num(c.errors) ?? 0,
      inputTokens: num(c.input_tokens) ?? 0,
      outputTokens: num(c.output_tokens) ?? 0,
      cacheReadTokens: num(c.cache_read_tokens) ?? 0,
      estimatedCostUsd: num(c.estimated_cost_usd),
      unpricedTokens: num(c.unpriced_tokens) ?? 0,
      tools: Array.isArray(c.tools) ? (c.tools as ConversationSummary["tools"]) : [],
    }),
  );
  return { ...got, total: got.total ?? undefined, conversations };
}

/** How long a conversation ran: by the agent's own times when it reports them. */
export function lasted(c: Pick<ConversationSummary, "startedAt" | "endedAt" | "firstSeen" | "lastSeen">): number {
  return (c.endedAt ?? c.lastSeen) - (c.startedAt ?? c.firstSeen);
}

/** What a conversation is called: its AI title, else its first prompt that states intent. */
export function conversationTitle(c: Pick<ConversationSummary, "title" | "firstPrompt">): string | undefined {
  return c.title ?? promptTitle(c.firstPrompt);
}

/** An event of a conversation, of its top-level session or of a subagent's. */
export interface ConversationEvent extends TraceEvent {
  sessionId: string;
  parentSessionId?: string;
  /** The subagent's type, such as `Explore`, for a subagent's rows. */
  agentType?: string;
  agent?: string;
  promptId?: string;
  /** When the row arrived. */
  observedAt: number;
  durationMs?: number;
  inputTokens?: number;
  outputTokens?: number;
  cacheReadTokens?: number;
  cacheWriteTokens?: number;
  costUsd?: number;
  user?: string;
  repo?: string;
  /** The file a tool call's input names, where the agent reports tool input. */
  filePath?: string;
}

export interface Conversation {
  id: string;
  /** The Project that holds it: its address names none, so the backend finds it. */
  project: string;
  /** Every event, its sessions' rows in their own order, sessions by when they began. */
  events: ConversationEvent[];
  outcome?: SessionOutcome;
}

/**
 * The read of conversation `id`, from `fromMs` on when the list knows when it began. Its address
 * names no Project: the backend looks in the Projects the viewer can open, `hint` first.
 */
export function conversationUrl(id: string, fromMs: number | undefined, hint: string | undefined): string {
  const query = new URLSearchParams();
  if (fromMs !== undefined) query.set("from_ms", String(Math.floor(fromMs)));
  if (hint) query.set("project", hint);
  return `/api/sessions/${encodeURIComponent(id)}${query.size ? `?${query}` : ""}`;
}

export async function loadConversation(id: string, url: string): Promise<Conversation> {
  const got = await api<{ rows: Record<string, unknown[]>; outcome: SessionOutcome | null; project: string }>(url);
  const events = rowsOf(got.rows).map(
    (r, i): ConversationEvent => ({
      seq: num(r.sequence) ?? i,
      at: num(r.event_time),
      kind: str(r.kind) ?? "other",
      eventName: str(r.event_name),
      toolName: str(r.tool_name),
      toolCallId: str(r.tool_call_id),
      toolFailed: typeof r.tool_failed === "boolean" ? r.tool_failed : undefined,
      model: str(r.model),
      prompt: str(r.prompt_text),
      response: str(r.response_text),
      toolInput: str(r.tool_input),
      toolOutput: str(r.tool_output),
      sessionId: str(r.session_id) ?? id,
      parentSessionId: str(r.parent_session_id),
      agentType: str(r.agent_type),
      agent: str(r.agent),
      promptId: str(r.prompt_id),
      observedAt: num(r.observed_time) ?? 0,
      durationMs: num(r.duration_ms),
      inputTokens: num(r.input_tokens),
      outputTokens: num(r.output_tokens),
      cacheReadTokens: num(r.cache_read_tokens),
      cacheWriteTokens: num(r.cache_write_tokens),
      costUsd: num(r.cost_usd),
      user: str(r.user_id),
      repo: str(r.repo),
      filePath: str(r.file_path),
    }),
  );
  // Rows of one export share their arrival, so the agent's time orders them, then its sequence.
  events.sort((a, b) => (a.at ?? a.observedAt) - (b.at ?? b.observedAt) || a.seq - b.seq);
  return { id, project: got.project, events, outcome: got.outcome ?? undefined };
}

/** One session of a conversation: the top-level one or a subagent's. */
export interface ConversationSession {
  id: string;
  parentId?: string;
  /** The subagent's type, such as `Explore`. */
  agentType?: string;
  events: ConversationEvent[];
}

/** A conversation's sessions: the top-level one first, then its subagents by when they began. */
export function sessionsOf(conversation: Conversation): ConversationSession[] {
  const byId = new Map<string, ConversationEvent[]>();
  for (const e of conversation.events) {
    let events = byId.get(e.sessionId);
    if (!events) byId.set(e.sessionId, (events = []));
    events.push(e);
  }
  return [...byId]
    .map(([id, events]) => ({ id, parentId: events.find((e) => e.parentSessionId)?.parentSessionId, agentType: events.find((e) => e.agentType)?.agentType, events }))
    .sort((a, b) => Number(b.id === conversation.id) - Number(a.id === conversation.id) || (a.events[0].at ?? a.events[0].observedAt) - (b.events[0].at ?? b.events[0].observedAt));
}

/** A run: a prompt and everything the agent did until the next prompt. */
export interface Run {
  prompt?: ConversationEvent;
  events: ConversationEvent[];
  startedAt: number;
  endedAt: number;
}

/** A session's events cut into runs at each prompt. Events before the first prompt form a run
 * without one. A timed event is reported once it finished, so its duration runs back from its
 * time. */
export function runsOf(events: readonly ConversationEvent[]): Run[] {
  const runs: Run[] = [];
  for (const e of events) {
    const at = e.at ?? e.observedAt;
    const last = runs[runs.length - 1];
    if (e.kind === "prompt" || !last) {
      runs.push({ prompt: e.kind === "prompt" ? e : undefined, events: [e], startedAt: at - (e.durationMs ?? 0), endedAt: at });
    } else {
      last.events.push(e);
      last.endedAt = Math.max(last.endedAt, at);
    }
  }
  return runs;
}

/** The conversation as Markdown: prompts, answers, and tool calls with their input and result. */
export function transcriptMarkdown(title: string, events: readonly ConversationEvent[]): string {
  const results = new Map(events.filter((e) => e.kind === "tool_result" && e.toolCallId).map((e) => [e.toolCallId!, e]));
  const lines = [`# ${title}`, ""];
  const fence = (text: string) => {
    const ticks = "`".repeat(Math.max(3, ...[...text.matchAll(/`+/g)].map((m) => m[0].length + 1)));
    return [ticks, text, ticks];
  };
  for (const e of events) {
    if (e.kind === "prompt" && e.prompt) lines.push("## User", "", e.prompt, "");
    else if (e.kind === "queued_prompt" && e.prompt) lines.push("## User (queued)", "", e.prompt, "");
    else if (e.kind === "response" && e.response) lines.push("## Assistant", "", e.response, "");
    else if (e.kind === "compaction" && e.response) lines.push("## Context summary", "", e.response, "");
    else if (e.kind === "tool_call" || (e.kind === "tool_result" && !events.some((c) => c.kind === "tool_call" && c.toolCallId === e.toolCallId))) {
      const result = e.kind === "tool_call" && e.toolCallId ? results.get(e.toolCallId) : e;
      lines.push(`### Tool: ${e.toolName ?? "unknown"}${result?.toolFailed ? " (failed)" : ""}`, "");
      if (e.toolInput) lines.push(...fence(e.toolInput), "");
      if (result?.toolOutput) lines.push(...fence(result.toolOutput), "");
    }
  }
  return lines.join("\n");
}
