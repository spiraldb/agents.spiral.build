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
): Promise<{ events: TraceEvent[]; through: number | undefined }> {
  const query = after === undefined ? "" : `?after=${after}`;
  const result = await api<{ events: Columns; through: number | null }>(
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
  return { events, through: result.through ?? after };
}

/** The session of the subagent a `Task` call started, in session `sessionId`. */
export function subagentOf(sessionId: string, event: TraceEvent): string | undefined {
  return event.type === "TOOL" && event.name === "Task" && event.correlationId ? `${sessionId}:${event.correlationId}` : undefined;
}

/** Prompts, model turns and tool calls; everything else is harness bookkeeping. */
export function isConversation(event: TraceEvent): boolean {
  return event.type === "TOOL" || event.name === "user_prompt" || event.name === "assistant_response";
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
