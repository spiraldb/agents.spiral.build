import { api } from "../spiral/api.ts";
import { projectApi } from "./projects.ts";

/** A trace: one top-level prompt of a session and the turn that answered it, subagents included. */
export interface Trace {
  id: string;
  promptOnly: boolean;
  sessionId: string;
  agent?: string;
  user?: string;
  repo?: string;
  startedAt: number;
  endedAt: number;
  /** Its prompts and answer, their first few hundred characters. */
  prompt: string;
  response?: string;
  toolCalls: number;
  toolFailures: number;
  /** Whether a search found it by meaning, and whether its text holds every word searched. */
  byMeaning: boolean;
  byWords: boolean;
  /** How many of the traces found ask what it asks, itself included. */
  alike: number;
}

interface TraceJson {
  trace_id: string;
  root_session_id: string;
  agent: string | null;
  user_id: string | null;
  repo: string | null;
  started_at: number;
  ended_at: number;
  prompt: string;
  response: string | null;
  tool_calls: number;
  tool_failures: number;
  by_meaning: boolean;
  by_words: boolean;
  alike: number;
}

function traceOf(t: TraceJson, promptOnly = false): Trace {
  return {
    id: t.trace_id,
    promptOnly,
    sessionId: t.root_session_id,
    agent: t.agent ?? undefined,
    user: t.user_id ?? undefined,
    repo: t.repo ?? undefined,
    startedAt: t.started_at,
    endedAt: t.ended_at,
    prompt: t.prompt,
    response: t.response ?? undefined,
    toolCalls: t.tool_calls,
    toolFailures: t.tool_failures,
    byMeaning: t.by_meaning,
    byWords: t.by_words,
    alike: t.alike,
  };
}

/** The traces in the selection's range, agent, person and repository that do what `q` asks. */
export function searchUrl(query: URLSearchParams, q: string): string {
  const params = new URLSearchParams(query);
  params.set("q", q);
  return projectApi(`/traces?${params}`);
}

export function traceUrl(id: string, project?: string): string {
  return projectApi(`/traces/${encodeURIComponent(id)}`, project);
}

/** The traces nearest a trace by meaning, in any range, that ask something else. */
export function similarUrl(id: string, project?: string): string {
  return projectApi(`/traces/${encodeURIComponent(id)}/similar`, project);
}

type SearchMode = "hybrid" | "semantic" | "words" | "prompts";

export async function loadTraces(url: string) {
  const { traces, mode = "hybrid" } = await api<{ traces: TraceJson[]; mode?: SearchMode }>(url);
  return { mode, traces: traces.map((t) => traceOf(t, mode === "prompts")) };
}

export async function loadTrace(url: string): Promise<Trace> {
  return traceOf(await api<TraceJson>(url));
}
