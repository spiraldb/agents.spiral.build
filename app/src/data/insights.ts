import { api } from "../spiral/session.ts";

/** What `/api/insights` reports for the rows observed since a time. */
export interface Insights {
  tools: { name: string | null; calls: number; failures: number }[];
  /** Failed tool results of subagents, whose results do not name their tool. */
  subagentFailures: number;
  bash: { category: string | null; count: number }[];
  prompts: { intent: string | null; pushback: string | null; count: number }[];
  files: { repo: string | null; file: string; reads: number; changes: number }[];
}

export interface SearchMatch {
  sessionId: string | null;
  at: number;
  name: string | null;
  snippet: string;
}

export function loadInsights(sinceMs: number, signal?: AbortSignal): Promise<Insights> {
  return api<Insights>(`/api/insights?since_ms=${Math.floor(sinceMs)}`, { signal });
}

export async function search(query: string, sinceMs: number, signal?: AbortSignal): Promise<SearchMatch[]> {
  const params = new URLSearchParams({ q: query, since_ms: String(Math.floor(sinceMs)) });
  return (await api<{ matches: SearchMatch[] }>(`/api/search?${params}`, { signal })).matches;
}
