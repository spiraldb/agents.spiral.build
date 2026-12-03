import { api } from "../spiral/session.ts";
import { fromWire, type Session, type WireSession } from "./liveStore.ts";
import { projectApi } from "./projects.ts";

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
  return api<Insights>(
    projectApi(`/insights?since_ms=${Math.floor(sinceMs)}`), { signal });
}

/** The newest matches, and the sessions they are in. */
export async function search(
  query: string,
  sinceMs: number,
  signal?: AbortSignal,
): Promise<{ matches: SearchMatch[]; sessions: Map<string, Session> }> {
  const params = new URLSearchParams({ q: query, since_ms: String(Math.floor(sinceMs)) });
  const got = await api<{ matches: SearchMatch[]; sessions: Record<string, WireSession> }>(
    projectApi(`/search?${params}`), { signal });
  return { matches: got.matches, sessions: new Map(Object.entries(got.sessions ?? {}).map(([id, s]) => [id, fromWire(s)])) };
}

/** A prompt close to a phrase in meaning, and the live session it came in. */
export interface SimilarMatch {
  sessionId: string;
  at: number | null;
  snippet: string;
  /** Cosine similarity, from 0 to 1. */
  score: number;
}

/** The prompts since `sinceMs` nearest `query` in meaning, each text once, and their sessions. */
export async function searchSimilar(
  query: string,
  sinceMs: number,
  signal?: AbortSignal,
): Promise<{ matches: SimilarMatch[]; sessions: Map<string, Session> }> {
  const params = new URLSearchParams({ q: query, since_ms: String(Math.floor(sinceMs)) });
  const got = await api<{ matches: SimilarMatch[]; sessions: Record<string, WireSession> }>(
    projectApi(`/search/similar?${params}`), { signal });
  return { matches: got.matches, sessions: new Map(Object.entries(got.sessions ?? {}).map(([id, s]) => [id, fromWire(s)])) };
}

/** A live session like another. */
export interface SimilarSession {
  sessionId: string;
  session: Session | null;
  title: string | null;
  snippet: string;
  score: number;
}

/** The sessions of the last hour most like session `id`, each recorded conversation once; not
 * `indexed` until the session's first prompt has a vector. */
export async function similarSessions(id: string, signal?: AbortSignal): Promise<{ sessions: SimilarSession[]; indexed: boolean }> {
  type Wire = Omit<SimilarSession, "session"> & { session: WireSession | null };
  const got = await api<{ sessions: Wire[]; indexed: boolean }>(
    projectApi(`/sessions/${encodeURIComponent(id)}/similar`), { signal });
  return { indexed: got.indexed, sessions: got.sessions.map((s) => ({ ...s, session: s.session ? fromWire(s.session) : null })) };
}
