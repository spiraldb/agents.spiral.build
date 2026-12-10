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
 * a compacted stretch of the conversation, and a prompt the developer queued while the agent worked.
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
