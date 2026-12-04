/**
 * A stand-in backend for developing the Live page without one: `?simulate=5000` answers the
 * page's requests with as many sessions replaying at the replay's natural pace, folded into
 * rollups as the backend reads them. Only dev builds load it.
 */

import { KINDS, type Kind } from "../data/kinds.ts";

/** Events a session sends per second: the pool's average once rescaled to 30 minutes. */
const EVENTS_PER_SECOND = 0.195;
const SESSION_MS = 30 * 60_000;
const BATCH_MS = 10_000;
/** How often folds land, and how far behind the clock the newest folded batch ends. */
const FOLD_EVERY_MS = 15_000;
const FOLD_LAG_MS = 10_000;
const RECENT_MS = 5 * 60_000;
/** Each kind's share of events. */
/** How long the simulation keeps the events of a session that started lately, so a new lane has its start. */
const RECORD_MS = 10 * 60_000;
/** As the backend: sessions the lanes follow, and how long a quiet one keeps its lane. */
const FOLLOWED = 14;
const FOLLOW_QUIET_MS = 2 * 60_000;
/** The `events.kind` each kind of activity the simulation plays records, as the lanes read it. */
const EVENT_KINDS: Record<Kind, string> = {
  prompt: "prompt",
  thinking: "thinking",
  reply: "response",
  tool: "tool_call",
  result: "tool_result",
  error: "tool_result",
  other: "other",
};
const MIX: Record<Kind, number> ={ prompt: 0.02, thinking: 0.15, reply: 0.2, tool: 0.28, result: 0.28, error: 0.02, other: 0.05 };
const HARNESSES = ["claude_code", "codex"];
const MODELS = ["claude-sonnet-4-5", "claude-opus-4-1", "gpt-5-codex"];
const REPOS = ["spiraldb/spiraldb", "vortex-data/vortex", "apache/datafusion", "pola-rs/polars", "astral-sh/uv"];
const PROMPTS = [
  "Fix the flaky test in the scheduler",
  "Add pagination to the sessions endpoint",
  "Why does the build take so long?",
  "Refactor the config loader to use defaults in code",
  "Write a benchmark for the scan path",
];

interface SimSession {
  id: string;
  start: number;
  harness: string;
  model: string;
  repo: string;
  prompt: string;
}

/** One event a simulated session sent, as the lanes draw it. */
interface SimEvent {
  rowId: number;
  sessionId: string;
  at: number;
  kind: Kind;
}

interface Delta {
  firstSeen: number;
  lastSeen: number;
  events: number;
  toolCalls: number;
  llmTurns: number;
  errors: number;
  state?: Kind;
  stateAt?: number;
}

/** A Poisson draw with mean `mean`, which stays small here. */
function poisson(mean: number): number {
  const limit = Math.exp(-mean);
  let k = 0;
  for (let p = Math.random(); p > limit; p *= Math.random()) k++;
  return k;
}

function pickKind(): Kind {
  let u = Math.random();
  for (const kind of KINDS) {
    u -= MIX[kind];
    if (u <= 0) return kind;
  }
  return "other";
}

const pick = <T,>(values: readonly T[]) => values[Math.floor(Math.random() * values.length)];

class Simulation {
  private readonly sessions: SimSession[] = [];
  private next = 0;
  /** The events of sessions that started lately or that the lanes follow, by session. */
  private readonly recorded = new Map<string, SimEvent[]>();
  private readonly lastSeen = new Map<string, number>();
  private followedIds: string[] = [];
  private rowId = 0;
  /** Folded batches: their sequence numbers start at 1 at the epoch. */
  private readonly epoch: number;
  private batches: { activity: [number, string, number, number][]; sessions: Map<string, Delta> }[] = [];
  private foldedBatches = 0;
  private lastFold = 0;

  constructor(private readonly size: number) {
    const now = Date.now();
    this.epoch = Math.floor((now - RECENT_MS) / BATCH_MS) * BATCH_MS;
    for (let i = 0; i < size; i++) this.sessions.push(this.newSession(now - Math.random() * SESSION_MS));
    this.fold(now);
  }

  private newSession(start: number): SimSession {
    return {
      id: `sim-${(this.next++).toString(36)}-${Math.random().toString(36).slice(2, 8)}`,
      start,
      harness: pick(HARNESSES),
      model: pick(MODELS),
      repo: pick(REPOS),
      prompt: pick(PROMPTS),
    };
  }

  /** Plays every batch that ends by `now - FOLD_LAG_MS` and is not yet folded. */
  private fold(now: number): void {
    const end = Math.floor((now - FOLD_LAG_MS - this.epoch) / BATCH_MS);
    for (let seq = this.foldedBatches + 1; seq <= end; seq++) this.batches[seq] = this.play(this.epoch + (seq - 1) * BATCH_MS);
    this.foldedBatches = Math.max(this.foldedBatches, end);
    this.lastFold = now;
  }

  /** The rollup rows of the batch that starts at `from`. */
  private play(from: number) {
    const seconds = new Map<string, number>();
    const sessions = new Map<string, Delta>();
    for (let i = 0; i < this.sessions.length; i++) {
      let s = this.sessions[i];
      if (from >= s.start + SESSION_MS) s = this.sessions[i] = this.newSession(from);
      if (from + BATCH_MS <= s.start) continue;
      const count = poisson((EVENTS_PER_SECOND * BATCH_MS) / 1000);
      if (count === 0) continue;
      const delta: Delta = { firstSeen: Infinity, lastSeen: -Infinity, events: count, toolCalls: 0, llmTurns: 0, errors: 0 };
      for (let e = 0; e < count; e++) {
        const at = Math.max(from, s.start) + Math.random() * (from + BATCH_MS - Math.max(from, s.start));
        const kind = pickKind();
        this.lastSeen.set(s.id, Math.max(this.lastSeen.get(s.id) ?? 0, at));
        if (s.start >= from - RECORD_MS || this.followedIds.includes(s.id)) {
          const events = this.recorded.get(s.id) ?? [];
          events.push({ rowId: ++this.rowId, sessionId: s.id, at, kind });
          this.recorded.set(s.id, events);
        }
        if (kind === "tool") delta.toolCalls++;
        if (kind === "reply") delta.llmTurns++;
        if (kind === "error") delta.errors++;
        delta.firstSeen = Math.min(delta.firstSeen, at);
        if (at >= delta.lastSeen) {
          delta.lastSeen = at;
          delta.state = kind;
          delta.stateAt = at;
        }
        const key = `${Math.floor(at / 1000) * 1000}|${kind}`;
        seconds.set(key, (seconds.get(key) ?? 0) + 1);
      }
      sessions.set(s.id, delta);
    }
    const activity: [number, string, number, number][] = [...seconds].map(([key, events]) => {
      const [second, kind] = key.split("|");
      return [Number(second), kind, events, events * 900];
    });
    return { activity, sessions };
  }

  private wire(s: SimSession, d: Delta, first: boolean) {
    return {
      id: s.id,
      harness: s.harness,
      model: s.model,
      repo: s.repo,
      user: "simulated",
      firstSeen: d.firstSeen,
      lastSeen: d.lastSeen,
      state: d.state,
      stateAt: d.stateAt,
      events: d.events,
      toolCalls: d.toolCalls,
      llmTurns: d.llmTurns,
      errors: d.errors,
      tokensIn: d.events * 600,
      tokensOut: d.events * 300,
      firstPrompt: first ? s.prompt : undefined,
      aiTitle: first ? s.prompt : undefined,
    };
  }

  live(url: URL) {
    const now = Date.now();
    if (now - this.lastFold >= FOLD_EVERY_MS) this.fold(now);
    const since = Number(url.searchParams.get("since_ms") ?? now - RECENT_MS);
    const afterActivity = Number(url.searchParams.get("after_activity") ?? -1);
    const afterSessions = Number(url.searchParams.get("after_sessions") ?? -1);
    const byId = new Map(this.sessions.map((s) => [s.id, s]));
    const activity: [number, string, number, number][] = [];
    const deltas = new Map<string, Delta>();
    const firstRead = afterSessions < 0;
    for (let seq = 1; seq <= this.foldedBatches; seq++) {
      const batch = this.batches[seq];
      if (!batch) continue;
      if (seq > afterActivity) for (const cell of batch.activity) if (cell[0] >= since) activity.push(cell);
      if (seq <= afterSessions) continue;
      for (const [id, d] of batch.sessions) {
        const sum = deltas.get(id);
        if (!sum) deltas.set(id, { ...d });
        else {
          sum.events += d.events;
          sum.toolCalls += d.toolCalls;
          sum.llmTurns += d.llmTurns;
          sum.errors += d.errors;
          sum.firstSeen = Math.min(sum.firstSeen, d.firstSeen);
          if (d.lastSeen >= sum.lastSeen) Object.assign(sum, { lastSeen: d.lastSeen, state: d.state, stateAt: d.stateAt });
        }
      }
    }
    const sessions = [];
    for (const [id, d] of deltas) {
      const s = byId.get(id);
      if (!s || (firstRead && d.lastSeen < now - RECENT_MS)) continue;
      sessions.push(this.wire(s, d, firstRead || d.firstSeen - s.start < BATCH_MS));
    }
    // Batches older than the longest range a page keeps are not read again.
    for (let seq = 1; seq < this.foldedBatches - 100; seq++) delete this.batches[seq];
    return { afterActivity: this.foldedBatches, afterSessions: this.foldedBatches, activity, sessions, measuredAt: now };
  }

  /** What `/api/live/followed` returns, picked as the backend picks: kept while working, then the newest. */
  followed(url: URL) {
    const now = Date.now();
    if (now - this.lastFold >= FOLD_EVERY_MS) this.fold(now);
    const since = Number(url.searchParams.get("since_ms") ?? now - RECENT_MS);
    const working = this.sessions.filter((s) => (this.lastSeen.get(s.id) ?? 0) >= now - FOLLOW_QUIET_MS);
    const workingIds = new Set(working.map((s) => s.id));
    const kept = this.followedIds.filter((id) => workingIds.has(id));
    const newest = working
      .filter((s) => s.start <= now - FOLLOW_QUIET_MS && !kept.includes(s.id))
      .sort((a, b) => b.start - a.start)
      .slice(0, Math.max(0, FOLLOWED - kept.length))
      .map((s) => s.id);
    this.followedIds = kept.concat(newest);
    for (const [id, events] of this.recorded) {
      const s = this.sessions.find((x) => x.id === id);
      if (!this.followedIds.includes(id) && (!s || s.start < now - RECORD_MS - BATCH_MS)) this.recorded.delete(id);
      else this.recorded.set(id, events.filter((e) => e.at >= now - 60 * 60_000));
    }
    const shown = this.followedIds.flatMap((id) => this.recorded.get(id) ?? []).filter((e) => e.at >= since && e.at <= now - FOLD_LAG_MS);
    return {
      ids: this.followedIds,
      events: {
        _row_id: shown.map((e) => e.rowId),
        session_id: shown.map((e) => e.sessionId),
        observed_time: shown.map((e) => Math.round(e.at)),
        kind: shown.map((e) => EVENT_KINDS[e.kind]),
      },
    };
  }

  replayer() {
    const now = Date.now();
    const perSecond = this.size * EVENTS_PER_SECOND;
    return {
      running: true,
      activeSessions: this.size,
      revision: 1,
      active: true,
      lastBatch: { batchSeq: this.foldedBatches, rows: Math.round(perSecond * 10), ingestedAt: now },
      rowsPerSecond: { lastMinute: perSecond, last15Minutes: perSecond },
      fold: { batch: this.foldedBatches, waitingBatches: 0, lagMs: FOLD_LAG_MS, measuredAt: now },
      canChange: false,
    };
  }
}

const json = (body: unknown, status = 200) =>
  new Response(JSON.stringify(body), { status, headers: { "content-type": "application/json" } });

/** Enough of the viewer's other Projects that the pickers search and scroll, as in a large Organization. */
const SIMULATED_PROJECTS = ["autumn", "billing", "caselaw", "demo", "evals", "fleet", "gallery", "robotics", "search", "vectors"]
  .flatMap((name) => [1, 2, 3, 4].map((n) => `${name}-${String(100000 + n * 7919).slice(0, 6)}`));

/** A connected tenant Project's keys; an agent starts exporting with a new key a few seconds on. */
class SimulatedConnect {
  private keys: { id: string; prefix: string; createdBy: string; createdAt: number; lastUsedAt: number | null }[] = [];

  status() {
    return { ready: true, canManage: true, endpoint: `${window.location.origin}/v1/logs`, keys: this.keys };
  }

  createKey() {
    const key = `agt_simulated${Math.random().toString(36).slice(2, 12)}`;
    const record = { id: crypto.randomUUID(), prefix: key.slice(0, 12), createdBy: "simulated", createdAt: Date.now(), lastUsedAt: null as number | null };
    this.keys = [record, ...this.keys];
    setTimeout(() => (record.lastUsedAt = Date.now()), 8000);
    return { id: record.id, prefix: record.prefix, key };
  }
}

/** Answers the page's requests from a simulation of `size` sessions. */
export function simulate(size: number): void {
  const simulation = new Simulation(size);
  const connect = new SimulatedConnect();
  const passThrough = window.fetch.bind(window);
  window.fetch = async (input, init) => {
    const url = new URL(typeof input === "string" ? input : input instanceof URL ? input.href : input.url, window.location.href);
    if (url.origin !== window.location.origin || !url.pathname.startsWith("/api/")) return passThrough(input, init);
    // The simulation is the demo Project: its pages' routes answer under any Project's path.
    switch (url.pathname.replace(/^\/api\/projects\/[^/]+\//, "/api/")) {
      case "/api/browser/session":
        return json({ user: "simulated", organization: "simulated", project: `${size} simulated sessions`, accessExpiry: Date.now() / 1000 + 3600 });
      case "/api/projects":
        return json({
          projects: [
            { id: "simulated", isDemo: true },
            { id: "simulated-tenant", isDemo: false },
            ...SIMULATED_PROJECTS.map((id) => ({ id, isDemo: false })),
          ],
          demo: "simulated",
          access: { allProjects: false, configurationUrl: "https://studio.spiraldb.com/" },
        });
      case "/api/connect":
        return json(connect.status());
      case "/api/connect/keys":
        return json(connect.createKey());
      case "/api/live":
        return json(simulation.live(url));
      case "/api/live/followed":
        return json(simulation.followed(url));
      case "/api/replayer":
        return json(simulation.replayer());
      default:
        return json({ detail: "The simulation does not answer this request." }, 404);
    }
  };
}
