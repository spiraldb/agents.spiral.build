import { api } from "../spiral/session.ts";
import { num, rowsOf, str } from "./load.ts";
import { projectApi } from "./projects.ts";

/** An LLM request or a tool's result, as `/calls` sends it. */
export interface Call {
  observedAt: number;
  at?: number;
  durationMs?: number;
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
  costUsd?: number;
}

export type CallType = "llm" | "tool";

export function callsUrl(query: URLSearchParams, type: CallType, filters: { model?: string; tool?: string; failed?: boolean } = {}): string {
  const params = new URLSearchParams(query);
  params.set("type", type);
  if (filters.model) params.set("model", filters.model);
  if (filters.tool) params.set("tool", filters.tool);
  if (filters.failed) params.set("failed", "true");
  return projectApi(`/calls?${params}`);
}

export async function loadCalls(url: string): Promise<Call[]> {
  const got = await api<{ calls: Record<string, unknown[]> }>(url);
  return rowsOf(got.calls).map((c) => ({
    observedAt: num(c.observed_time) ?? 0,
    at: num(c.event_time),
    durationMs: num(c.duration_ms),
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
    costUsd: num(c.cost_usd),
  }));
}
