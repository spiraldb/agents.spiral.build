import { api } from "../spiral/session.ts";
import { projectApi } from "./projects.ts";

export interface TraceEvent {
  seq: number;
  /** When the agent says the event happened; harness bookkeeping rows often have none. */
  at?: number;
  /** What happened: `prompt`, `response`, `thinking`, `tool_call`, `tool_result`, `compaction`,
   * `queued_prompt`, `session` or `other`. */
  kind: string;
  /** The agent's own name for the event. */
  eventName?: string;
  toolName?: string;
  /** Pairs a tool call with its result; for a `Task` call, its subagent's session is `<session>:<this>`. */
  toolCallId?: string;
  toolFailed?: boolean;
  model?: string;
  /** The prompt, for a prompt or a queued prompt. */
  prompt?: string;
  /** The model's text, for a response, its reasoning, or a compaction's summary. */
  response?: string;
  toolInput?: string;
  toolOutput?: string;
}

type Columns = Record<string, unknown[]>;

/** A session's whole outcome, from the span SWE-chat writes when it ends. */
export interface SessionOutcome {
  endedAt: number | null;
  success: number | null;
  persona: string | null;
  agentShare: number | null;
  agentLines: number | null;
  humanLines: number | null;
  committedLines: number | null;
  files: string[];
  branch: string | null;
  prompts: number | null;
  toolCalls: number | null;
  checkpoints: number | null;
  intent: string | null;
  summary: string | null;
  friction: string[];
  openItems: string[];
  /** The session's transcript on Hugging Face. */
  source: string | null;
}

const text = (value: unknown): string | undefined => (typeof value === "string" && value.length > 0 ? value : undefined);

/**
 * A session's events in `events`, those after row ID `after` when it is given, and the
 * newest row ID read. The backend finds them by session ID, from the session's first event on.
 */
export async function loadSessionEvents(
  sessionId: string,
  after: number | undefined,
  signal?: AbortSignal,
): Promise<{ events: TraceEvent[]; through: number | undefined; outcome?: SessionOutcome }> {
  const query = after === undefined ? "" : `?after=${after}`;
  const result = await api<{ events: Columns; through: number | null; outcome: SessionOutcome | null }>(
    projectApi(`/sessions/${encodeURIComponent(sessionId)}/events${query}`),
    { signal },
  );
  const c = result.events;
  const events: TraceEvent[] = (c.sequence ?? []).map((seq, i) => ({
    seq: typeof seq === "number" ? seq : 0,
    at: typeof c.event_time[i] === "number" ? (c.event_time[i] as number) : undefined,
    kind: text(c.kind[i]) ?? "other",
    eventName: text(c.event_name[i]),
    toolName: text(c.tool_name[i]),
    toolCallId: text(c.tool_call_id[i]),
    toolFailed: typeof c.tool_failed[i] === "boolean" ? (c.tool_failed[i] as boolean) : undefined,
    model: text(c.model[i]),
    prompt: text(c.prompt_text[i]),
    response: text(c.response_text[i]),
    toolInput: text(c.tool_input[i]),
    toolOutput: text(c.tool_output[i]),
  }));
  return { events, through: result.through ?? after, outcome: result.outcome ?? undefined };
}

/** The session of the subagent a `Task` call started, in session `sessionId`. */
export function subagentOf(sessionId: string, event: TraceEvent): string | undefined {
  return event.kind === "tool_call" && event.toolName === "Task" && event.toolCallId ? `${sessionId}:${event.toolCallId}` : undefined;
}

/** A transcript row: an event, and for a tool call, its result once it has arrived. */
export interface Step {
  event: TraceEvent;
  result?: TraceEvent;
}

/**
 * `events` as transcript rows: each tool call with its result, which `toolCallId` pairs with it,
 * and every other event `keep` selects. A paired result shows with its call, not on its own.
 */
export function steps(events: readonly TraceEvent[], keep: (event: TraceEvent) => boolean): Step[] {
  const isCall = (e: TraceEvent) => e.kind === "tool_call" && e.toolCallId !== undefined;
  const calls = new Set(events.filter(isCall).map((e) => e.toolCallId));
  const isPairedResult = (e: TraceEvent) => !isCall(e) && e.toolCallId !== undefined && calls.has(e.toolCallId);
  const results = new Map<string, TraceEvent>();
  for (const e of events) if (isPairedResult(e)) results.set(e.toolCallId!, e);
  const rows: Step[] = [];
  for (const e of events) {
    if (isPairedResult(e) || !keep(e)) continue;
    rows.push({ event: e, result: isCall(e) ? results.get(e.toolCallId!) : undefined });
  }
  return rows;
}

/** Whether a tool's result reports a failure, as the backend recorded it at ingest. */
export function isFailure(result: TraceEvent | undefined): boolean {
  return result?.toolFailed === true;
}

/**
 * What a marker event says, for the two kinds of event a transcript marks: a summary that replaced
 * a compacted stretch of the conversation, and a prompt the user queued while the agent worked.
 */
export function markerText(event: TraceEvent): { label: string; text: string } | undefined {
  if (event.kind === "compaction" && event.response) return { label: "context summary", text: event.response };
  if (event.kind === "queued_prompt" && event.prompt) return { label: "queued prompt", text: event.prompt };
  return undefined;
}

/** Prompts, model responses, tool calls and marked events; the rest is harness bookkeeping. */
export function isConversation(event: TraceEvent): boolean {
  return event.kind === "tool_call" || event.kind === "prompt" || event.kind === "response" || markerText(event) !== undefined;
}
