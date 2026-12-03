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

/** A prompt close to a phrase in meaning, and the replay of its session on now, if one is. */
export interface SimilarMatch {
  sessionId: string | null;
  sourceSessionId: string;
  seq: number | null;
  snippet: string;
  /** Cosine similarity, from 0 to 1. */
  score: number;
}

/** The prompts nearest `query` in meaning across every recorded session, and the sessions replaying them. */
export async function searchSimilar(
  query: string,
  signal?: AbortSignal,
): Promise<{ matches: SimilarMatch[]; sessions: Map<string, Session> }> {
  const params = new URLSearchParams({ q: query });
  const got = await api<{ matches: SimilarMatch[]; sessions: Record<string, WireSession> }>(`/api/search/similar?${params}`, { signal });
  return { matches: got.matches, sessions: new Map(Object.entries(got.sessions ?? {}).map(([id, s]) => [id, fromWire(s)])) };
}

/** A session like another, with its replay on now, if one is. */
export interface SimilarSession {
  session: Session | null;
  sourceSessionId: string;
  title: string | null;
  snippet: string;
  score: number;
}

/** The sessions most like session `id`, each recorded conversation once. */
export async function similarSessions(id: string, signal?: AbortSignal): Promise<SimilarSession[]> {
  type Wire = Omit<SimilarSession, "session"> & { session: WireSession | null };
  const got = await api<{ sessions: Wire[] }>(`/api/sessions/${encodeURIComponent(id)}/similar`, { signal });
  return got.sessions.map((s) => ({ ...s, session: s.session ? fromWire(s.session) : null }));
}
