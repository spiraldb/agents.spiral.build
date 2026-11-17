import { column as field, eq, literal, type ConnectedClient } from "@spiraldb/sdk";

import { config, TABLES } from "../config.ts";
import { column, text, toBigInt, toMillis, toNumber } from "./arrow.ts";

export interface TraceEvent {
  seq: number;
  /** When the event started in the replay; harness bookkeeping rows often have none. */
  at?: number;
  type: string;
  name: string;
  model?: string;
  input?: string;
  output?: string;
}

const COLUMNS = ["session_seq", "start_time", "type", "name", "provided_model_name", "input", "output"];
const LANES = 8;
const ROW_ID = "_row_id";
const END = (1n << 64n) - 1n;

/**
 * A session's events in `observations_live`, those after row ID `after` when it is given, and the
 * newest row ID read. The filter alone finds them: the table is sorted by `session_id`, so each
 * file's statistics rule out the files and zones that cannot hold the session.
 */
export async function loadSessionEvents(
  client: ConnectedClient,
  sessionId: string,
  after: bigint | undefined,
  signal?: AbortSignal,
): Promise<{ events: TraceEvent[]; through: bigint | undefined }> {
  const project = client.project(config.projectId);
  const head = await project.branch("main", signal);
  const table = await project.table(head, [TABLES.observations], signal);
  if (!table) return { events: [], through: after };
  const scan = await table.scan({
    columns: COLUMNS,
    filter: eq(field("session_id"), literal({ type: "utf8", value: sessionId })),
    rowIdColumn: ROW_ID,
    ...(after === undefined ? {} : { rowIds: [{ start: after + 1n, end: END }] }),
    lanes: LANES,
    signal,
  });
  const rows = await scan.toArrow(signal);
  if (!rows) return { events: [], through: after };
  const rowId = column(rows, ROW_ID);
  let through = after;
  for (let i = 0; i < rows.numRows; i++) {
    const id = toBigInt(rowId(i));
    if (through === undefined || id > through) through = id;
  }
  const [seq, start, type, name, model, input, output] = COLUMNS.map((c) => column(rows, c));
  const events: TraceEvent[] = [];
  for (let i = 0; i < rows.numRows; i++) {
    events.push({
      seq: toNumber(seq(i)),
      at: toMillis(start(i)),
      type: text(type(i)) ?? "",
      name: text(name(i)) ?? "",
      model: text(model(i)),
      input: content(text(input(i))),
      output: content(text(output(i))),
    });
  }
  return { events, through };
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
