import { api } from "../spiral/session.ts";

export interface TraceEvent {
  seq: number;
  /** When the event started in the replay; harness bookkeeping rows often have none. */
  at?: number;
  type: string;
  name: string;
  /** Pairs a tool call with its result; for a `Task` call, its subagent's session is `<session>:<this>`. */
  correlationId?: string;
  model?: string;
  input?: string;
  output?: string;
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
 * A session's events in `observations_live`, those after row ID `after` when it is given, and the
 * newest row ID read. The backend finds them by session ID: the table's bloom filter on
 * `session_id` lets the scan skip every file without the session.
 */
export async function loadSessionEvents(
  sessionId: string,
  after: number | undefined,
  signal?: AbortSignal,
): Promise<{ events: TraceEvent[]; through: number | undefined; outcome?: SessionOutcome }> {
  const query = after === undefined ? "" : `?after=${after}`;
  const result = await api<{ events: Columns; through: number | null; outcome: SessionOutcome | null }>(
    `/api/sessions/${encodeURIComponent(sessionId)}/events${query}`,
    { signal },
  );
  const c = result.events;
  const events: TraceEvent[] = (c.session_seq ?? []).map((seq, i) => ({
    seq: typeof seq === "number" ? seq : 0,
    at: typeof c.start_time[i] === "number" ? (c.start_time[i] as number) : undefined,
    type: text(c.type[i]) ?? "",
    name: text(c.name[i]) ?? "",
    correlationId: text(c.correlation_id[i]),
    model: text(c.provided_model_name[i]),
    input: content(text(c.input[i])),
    output: content(text(c.output[i])),
  }));
  return { events, through: result.through ?? after, outcome: result.outcome ?? undefined };
}

/** The session of the subagent a `Task` call started, in session `sessionId`. */
export function subagentOf(sessionId: string, event: TraceEvent): string | undefined {
  return event.type === "TOOL" && event.name === "Task" && event.correlationId ? `${sessionId}:${event.correlationId}` : undefined;
}

/** A transcript row: an event, and for a tool call, its result once it has arrived. */
export interface Step {
  event: TraceEvent;
  result?: TraceEvent;
}

/**
 * `events` as transcript rows: each tool call with its result, which `correlationId` pairs with
 * it, and every other event `keep` selects. A paired result shows with its call, not on its own.
 */
export function steps(events: readonly TraceEvent[], keep: (event: TraceEvent) => boolean): Step[] {
  const calls = new Set(events.filter((e) => e.type === "TOOL" && e.correlationId).map((e) => e.correlationId));
  const results = new Map<string, TraceEvent>();
  for (const e of events) if (e.type !== "TOOL" && e.correlationId && calls.has(e.correlationId)) results.set(e.correlationId, e);
  const rows: Step[] = [];
  for (const e of events) {
    if (e.type !== "TOOL" && e.correlationId && calls.has(e.correlationId)) continue;
    if (!keep(e)) continue;
    rows.push({ event: e, result: e.type === "TOOL" && e.correlationId ? results.get(e.correlationId) : undefined });
  }
  return rows;
}

/** Whether a tool's result reports a failure: a tool error, or a command's nonzero exit code. */
export function isFailure(result: TraceEvent | undefined): boolean {
  const output = result?.output ?? result?.input;
  return output !== undefined && (output.startsWith("<tool_use_error>") || /^Exit code [1-9]/.test(output));
}

/**
 * What a marker event says, for the two kinds of harness event a transcript marks: Claude Code's
 * summary of a compacted stretch of the conversation, and a prompt the user queued while the agent
 * was working.
 */
export function markerText(event: TraceEvent): { label: string; text: string } | undefined {
  if (event.name !== "summary" && event.name !== "queue_operation") return undefined;
  let entry: { summary?: unknown; operation?: unknown; content?: unknown } = {};
  try {
    entry = JSON.parse(event.output ?? "{}") as typeof entry;
  } catch {
    return undefined;
  }
  if (event.name === "summary" && typeof entry.summary === "string") return { label: "context summary", text: entry.summary };
  if (entry.operation === "enqueue" && typeof entry.content === "string") return { label: "queued prompt", text: entry.content };
  return undefined;
}

/** Prompts, model turns, tool calls and marked harness events; the rest is harness bookkeeping. */
export function isConversation(event: TraceEvent): boolean {
  return event.type === "TOOL" || event.name === "user_prompt" || event.name === "assistant_response" || markerText(event) !== undefined;
}

/** The `content` of a payload's JSON text, or the text itself when it is not that shape. */
function content(payload: string | undefined): string | undefined {
  if (!payload) return undefined;
  try {
    const value = JSON.parse(payload) as { content?: unknown };
    return typeof value.content === "string" ? value.content : payload;
  } catch {
    return payload;
  }
}
