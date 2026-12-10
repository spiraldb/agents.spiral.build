import { api } from "../spiral/session.ts";
import { num, rowsOf, str } from "./load.ts";
import { projectApi } from "./projects.ts";

/** A row behind a figure, as `/calls` sends it: an LLM request, a tool's result, a prompt or a
 * failed model request. */
export interface Call {
  observedAt: number;
  at?: number;
  durationMs?: number;
  kind?: string;
  agent?: string;
  sessionId?: string;
  conversationId?: string;
  model?: string;
  tool?: string;
  failed?: boolean;
  inputTokens?: number;
  outputTokens?: number;
  cacheReadTokens?: number;
  cacheWriteTokens?: number;
}

/** The calls a conversation's timeline can open. */
export type CallType = "llm" | "tool";

/** What `/calls` lists: LLM calls, tool calls, prompts, errors (failed tool calls and failed model
 * requests) or failed model requests alone. */
export type CallsOf = CallType | "prompt" | "error" | "api_error";

/** What `/calls` filters on one value of: the `agent`, `model`, `tool`, `user` or `repo` column,
 * or, for the Exposure page, a tool's `file`, its command's `program` or `flag`, or its
 * `mcp_server` and `mcp_tool`. */
export type CallFilter = Partial<Record<"agent" | "model" | "tool" | "user" | "repo" | "file" | "program" | "flag" | "mcp_server" | "mcp_tool", string>>;

export function callsUrl(query: URLSearchParams, of: CallsOf, filter: CallFilter = {}): string {
  const params = new URLSearchParams(query);
  params.set("type", of);
  for (const [name, value] of Object.entries(filter)) if (value) params.set(name, value);
  return projectApi(`/calls?${params}`);
}

export async function loadCalls(url: string): Promise<Call[]> {
  const got = await api<{ calls: Record<string, unknown[]> }>(url);
  return rowsOf(got.calls).map((c) => ({
    observedAt: num(c.observed_time) ?? 0,
    at: num(c.event_time),
    durationMs: num(c.duration_ms),
    kind: str(c.kind),
    agent: str(c.agent),
    sessionId: str(c.session_id),
    conversationId: str(c.root_session_id),
    model: str(c.model),
    tool: str(c.tool_name),
    failed: typeof c.tool_failed === "boolean" ? c.tool_failed : undefined,
    inputTokens: num(c.input_tokens),
    outputTokens: num(c.output_tokens),
    cacheReadTokens: num(c.cache_read_tokens),
    cacheWriteTokens: num(c.cache_write_tokens),
  }));
}
