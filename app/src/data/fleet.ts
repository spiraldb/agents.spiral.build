import { api } from "../spiral/session.ts";
import { conversationTitle } from "./conversations.ts";
import { num, rowsOf, str, useLoad, type Loaded } from "./load.ts";
import { projectApi } from "./projects.ts";
import { withRollupSwitch } from "./rollups.ts";

/** Session rows the fleet timeline draws at most. */
export const FLEET_ROWS = 30;

/** What a session was doing over a stretch of time: `waiting` is human wait, the agent waiting on
 * its developer. */
export type SegmentKind = "model" | "tool" | "failed" | "waiting";

export interface Segment {
  kind: SegmentKind;
  start: number;
  end: number;
}

/** A row of the fleet timeline: one session, under the session that started it. */
export interface FleetRow {
  sessionId: string;
  /** The conversation the session belongs to, which a click opens. */
  rootId: string;
  depth: number;
  label: string;
  /** Whether the label is the conversation's title rather than a stand-in. */
  isTitled: boolean;
  agent?: string;
  /** When the session's first and last drawn work began and ended. */
  startedAt: number;
  lastAt: number;
  segments: Segment[];
}

/** A row the read returned: one prompt, response, model request or tool result. */
interface FleetEvent {
  sessionId: string;
  parentSessionId?: string;
  rootId: string;
  agent?: string;
  agentType?: string;
  kind: string;
  at: number;
  durationMs?: number;
  toolFailed: boolean;
}

export interface Fleet {
  /** How many conversations had rows in the range, when the read counted them. */
  total?: number;
  /** Whether more conversations had rows in the range than the read returned. */
  hasMore: boolean;
  /** Whether the read dropped the range's oldest rows to stay within its limit. */
  isTruncated: boolean;
  /** Conversations the read returned, most recently active first. */
  conversations: number;
  events: FleetEvent[];
  titles: Map<string, string | undefined>;
}

/** The selection's fleet, read again when it changes, the last one kept on screen meanwhile. */
export function useFleet(query: URLSearchParams): Loaded<Fleet> {
  const url = fleetUrl(query);
  return useLoad(url, () => loadFleet(url), { keepPrevious: true });
}

export function fleetUrl(query: URLSearchParams): string {
  return projectApi(`/fleet?${withRollupSwitch(new URLSearchParams(query))}`);
}

export async function loadFleet(url: string): Promise<Fleet> {
  const got = await api<{ total: number | null; hasMore: boolean; isTruncated: boolean; rows: Record<string, unknown[]>; titles: Record<string, unknown[]> }>(url);
  const events = rowsOf(got.rows).flatMap((r): FleetEvent[] => {
    const sessionId = str(r.session_id);
    const rootId = str(r.root_session_id) ?? sessionId;
    const at = num(r.event_time) ?? num(r.observed_time);
    if (!sessionId || !rootId || at === undefined) return [];
    return [{
      sessionId,
      parentSessionId: str(r.parent_session_id),
      rootId,
      agent: str(r.agent),
      agentType: str(r.agent_type),
      kind: str(r.kind) ?? "other",
      at,
      durationMs: num(r.duration_ms),
      toolFailed: r.tool_failed === true,
    }];
  });
  events.sort((a, b) => a.at - b.at);
  const titles = new Map(rowsOf(got.titles).map((t) => [str(t.root_session_id) ?? "", conversationTitle({ title: str(t.title), firstPrompt: str(t.first_prompt) })]));
  return { total: got.total ?? undefined, hasMore: got.hasMore, isTruncated: got.isTruncated, conversations: titles.size, events, titles };
}

/**
 * A session's events as segments: each model request and tool call over the time it took, and
 * each human wait, from a response to the developer's next prompt when nothing ran between them. A model
 * request without a duration covers the time since the session's last prompt, tool result or
 * model request, so the requests of one turn follow each other rather than each reaching back to
 * the turn's start and covering the rest. A request and the response it returned can share a
 * time, so neither depends on which of the two comes first.
 */
export function segmentsOf(events: readonly FleetEvent[]): Segment[] {
  const segments: Segment[] = [];
  let since: number | undefined;
  let answered: number | undefined;
  let worked = -Infinity;
  for (const e of events) {
    if (e.kind === "api_request") {
      segments.push({ kind: "model", start: e.durationMs !== undefined ? e.at - e.durationMs : (since ?? e.at), end: e.at });
      worked = Math.max(worked, e.at);
      since = e.at;
    } else if (e.kind === "tool_result") {
      segments.push({ kind: e.toolFailed ? "failed" : "tool", start: e.at - (e.durationMs ?? 0), end: e.at });
      worked = Math.max(worked, e.at);
      since = e.at;
    } else if (e.kind === "response") {
      answered = e.at;
    } else if (e.kind === "prompt") {
      if (answered !== undefined && worked <= answered && answered < e.at) segments.push({ kind: "waiting", start: answered, end: e.at });
      answered = undefined;
      since = e.at;
    }
  }
  return segments;
}

/**
 * The fleet's sessions as rows, at most `limit`, with how many top-level sessions (a session and
 * its subagents, as the list counts them) the rows draw and how many had rows in the range but
 * are not drawn, when the read counted them: conversations most recently active first, each
 * top-level session followed by the subagents it started, indented under it, by when they began.
 */
export function fleetRows(fleet: Fleet, limit = FLEET_ROWS): { rows: FleetRow[]; drawn: number; notDrawn: number | undefined } {
  const bySession = new Map<string, FleetEvent[]>();
  for (const e of fleet.events) {
    let events = bySession.get(e.sessionId);
    if (!events) bySession.set(e.sessionId, (events = []));
    events.push(e);
  }
  const sessions = [...bySession].map(([id, events]) => {
    const segments = segmentsOf(events);
    const first = events[0];
    return {
      id,
      rootId: first.rootId,
      parentId: events.find((e) => e.parentSessionId)?.parentSessionId,
      agent: events.find((e) => e.agent)?.agent,
      agentType: events.find((e) => e.agentType)?.agentType,
      startedAt: Math.min(...events.map((e) => e.at - (e.durationMs ?? 0)), ...segments.map((s) => s.start)),
      lastAt: events[events.length - 1].at,
      segments,
    };
  });
  const children = new Map<string, typeof sessions>();
  const tops: typeof sessions = [];
  for (const s of sessions) {
    // A subagent whose parent has no rows in the read nests under its conversation's own row.
    const parent = s.parentId && bySession.has(s.parentId) ? s.parentId : s.id !== s.rootId && bySession.has(s.rootId) ? s.rootId : undefined;
    if (parent) {
      let list = children.get(parent);
      if (!list) children.set(parent, (list = []));
      list.push(s);
    } else tops.push(s);
  }
  // A conversation's activity is its latest session's.
  const lastOf = new Map<string, number>();
  for (const s of sessions) lastOf.set(s.rootId, Math.max(lastOf.get(s.rootId) ?? -Infinity, s.lastAt));
  tops.sort((a, b) => (lastOf.get(b.rootId) ?? 0) - (lastOf.get(a.rootId) ?? 0) || b.lastAt - a.lastAt);

  const rows: FleetRow[] = [];
  const add = (s: (typeof sessions)[number], depth: number) => {
    if (rows.length >= limit) return;
    const title = depth === 0 && s.id === s.rootId ? fleet.titles.get(s.rootId) : undefined;
    rows.push({
      sessionId: s.id,
      rootId: s.rootId,
      depth,
      label: title ?? (depth > 0 || s.id !== s.rootId ? (s.agentType ?? "Subagent") : `Session ${s.id.slice(0, 8)}`),
      isTitled: title !== undefined,
      agent: s.agent,
      startedAt: s.startedAt,
      lastAt: s.lastAt,
      segments: s.segments,
    });
    for (const child of (children.get(s.id) ?? []).sort((a, b) => a.startedAt - b.startedAt)) add(child, depth + 1);
  };
  for (const s of tops) add(s, 0);
  const drawn = new Set(rows.map((r) => r.rootId)).size;
  const counted = fleet.total ?? (fleet.hasMore ? undefined : fleet.conversations);
  return { rows, drawn, notDrawn: counted === undefined ? undefined : Math.max(0, counted - drawn) };
}

/** How the drawn rows spent their time in the range: model requests, tools and human waits, in ms. */
export function timeSpent(rows: readonly FleetRow[], fromMs: number, toMs: number): Record<"model" | "tool" | "waiting", number> {
  const spent = { model: 0, tool: 0, waiting: 0 };
  for (const row of rows) {
    for (const s of row.segments) {
      const ms = Math.max(0, Math.min(s.end, toMs) - Math.max(s.start, fromMs));
      spent[s.kind === "failed" ? "tool" : s.kind] += ms;
    }
  }
  return spent;
}
