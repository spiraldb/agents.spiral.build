import { api } from "../spiral/session.ts";
import { fromWire, type Session, type WireSession } from "./liveStore.ts";

/** What `/api/insights` reports for the rows observed since a time. */
export interface Insights {
  tools: { name: string | null; calls: number; failures: number }[];
  /** Failed tool results of subagents, whose results do not name their tool. */
  subagentFailures: number;
  bash: { category: string | null; count: number }[];
  prompts: { intent: string | null; pushback: string | null; count: number }[];
  files: { repo: string | null; file: string; reads: number; changes: number }[];
  /** What the window's sessions came to. */
  outcomes: {
    /** Each ended session: its score, user persona, model and whether it started subagents. */
    ended: { success: number; persona: string | null; model: string | null; usedSubagents: boolean }[];
    subagentTypes: { type: string; count: number }[];
  };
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

/** The newest matches, and the sessions they are in. */
export async function search(
  query: string,
  sinceMs: number,
  signal?: AbortSignal,
): Promise<{ matches: SearchMatch[]; sessions: Map<string, Session> }> {
  const params = new URLSearchParams({ q: query, since_ms: String(Math.floor(sinceMs)) });
  const got = await api<{ matches: SearchMatch[]; sessions: Record<string, WireSession> }>(`/api/search?${params}`, { signal });
  return { matches: got.matches, sessions: new Map(Object.entries(got.sessions ?? {}).map(([id, s]) => [id, fromWire(s)])) };
}
