import { api } from "../spiral/session.ts";
import { isKind, type Kind } from "./kinds.ts";
import { Playhead } from "./playhead.ts";
import { pollLoop } from "./poll.ts";

/** How far before the shown time the store keeps activity, unless a view asks for more (`retain`). */
const DEFAULT_RETAIN_MS = 30 * 60_000;
/** Throughput is counted in buckets this long; a view sums them into its own steps. */
export const BUCKET_MS = 10_000;
/** A session quiet this long before the kept range ends is forgotten. */
const FORGET_AFTER_MS = 5 * 60_000;
/** The most feed items the store keeps. */
const FEED_ITEMS = 80;
/** How long merging a read's sessions runs before it lets the page draw a frame. */
const SLICE_MS = 8;

const nextTask = () => new Promise<void>((resolve) => setTimeout(resolve, 0));

/** A session as the backend adds up its rollup rows. */
export interface Session {
  id: string;
  /** The SWE-chat session it replays. */
  sourceSessionId?: string;
  /** For a subagent: the session whose `Task` call started it. */
  parentId?: string;
  /** For a subagent: its type as the `Task` call names it, such as `Explore` or `Plan`. */
  agentType?: string;
  harness?: string;
  model?: string;
  repo?: string;
  /** The SWE-chat user who ran the session. */
  user?: string;
  /** What the session's latest telling event put it to, and when. */
  state?: Kind;
  stateAt?: number;
  /** SWE-chat's verdict, once the session has ended. */
  outcome?: Outcome;
  aiTitle?: string;
  firstPrompt?: string;
  firstSeen: number;
  lastSeen: number;
  events: number;
  toolCalls: number;
  llmTurns: number;
  errors: number;
  tokensIn: number;
  tokensOut: number;
}

/** What SWE-chat says a session came to, from the span it writes when the session ends. */
export interface Outcome {
  endedAt?: number;
  /** SWE-chat's success score, 0 to 100. */
  success?: number;
  persona?: string;
  /** The share of the session's committed lines the agent wrote, 0 to 100. */
  agentShare?: number;
}

export interface Bucket {
  /** Start time, a multiple of BUCKET_MS. */
  start: number;
  events: number;
  toolCalls: number;
  tokens: number;
}

/** Events of one second, by kind. */
export interface Second {
  at: number;
  counts: Partial<Record<Kind, number>>;
}

/** One event of a followed session. */
export interface LiveEvent {
  rowId: number;
  sessionId: string;
  at: number;
  type: string;
  name: string;
  /** SWE-chat's turn type, such as `tool_use`, `tool_result` or `progress`. */
  turn?: string;
}

/** Something a session did that the feed tells. */
export interface FeedItem {
  key: string;
  at: number;
  sessionId: string;
  what: "started" | "prompted" | "failed" | "ended";
  /** The prompt's text, or the outcome's score. */
  detail?: string;
}

export interface LiveSnapshot {
  status: "connecting" | "waiting" | "live" | "error";
  error?: string;
  /** Wall time this page last read new rollup rows, after its first read. */
  rowsSeenAt?: number;
  /** The newest event time the rollups hold: how far folds and the roller reach. */
  foldedThrough?: number;
  /** How long the last read took, in milliseconds. */
  readMs?: number;
  /** The sessions active in the kept range, most recently active first. */
  sessions: Session[];
  byId: ReadonlyMap<string, Session>;
  /** Each parent's subagents, in the order they started. */
  subagents: ReadonlyMap<string, readonly Session[]>;
  /** Throughput in BUCKET_MS buckets, in time order. */
  buckets: Bucket[];
  /** Events per second and kind, in time order. */
  seconds: Second[];
  /** What sessions did lately, newest first. */
  feed: FeedItem[];
}

export const EMPTY: LiveSnapshot = {
  status: "connecting",
  sessions: [],
  byId: new Map(),
  subagents: new Map(),
  buckets: [],
  seconds: [],
  feed: [],
};

/** How many of `events`, sorted by time, happened at or before `at`. */
export function countThrough(events: readonly { at: number }[], at: number): number {
  let lo = 0;
  let hi = events.length;
  while (lo < hi) {
    const mid = (lo + hi) >>> 1;
    if (events[mid].at <= at) lo = mid + 1;
    else hi = mid;
  }
  return lo;
}

/** What `/api/live` returns: the rollups gained after each cursor. */
interface LivePoll {
  afterActivity: number;
  afterSessions: number;
  /** `[second (ms), kind, events, tokens]`. */
  activity: [number, string, number, number][];
  sessions: WireSession[];
}

export type WireSession = Omit<Session, "state" | "outcome"> & { state?: string | null; outcome?: Outcome | null };

/** A session as the backend sends it, with the fields it gives as null absent. */
export function fromWire(wire: WireSession): Session {
  const session = { ...wire } as Record<string, unknown>;
  for (const [key, value] of Object.entries(session)) if (value === null) delete session[key];
  const s = session as unknown as Session;
  if (!isKind(wire.state)) delete s.state;
  return s;
}

/**
 * Follows the rollups of `observations_live` through the backend: polls back to back, at most
 * once a second. Each read takes only what the rollup tables gained after the batches it has, so
 * what it reads grows with the seconds and sessions on screen, never with the events. It keeps
 * the activity per second of the last half hour, or of a longer range a view asks for, and the
 * sessions active in it.
 */
export class LiveStore {
  /** The time the Live page shows, trailing the newest folded row. */
  readonly playhead = new Playhead();
  private snapshot = EMPTY;
  private readonly listeners = new Set<() => void>();
  private readonly deltaListeners = new Set<(delta: Session) => void>();
  private readonly sessions = new Map<string, Session>();
  /** Events per kind and tokens, by the second they came in. */
  private readonly seconds = new Map<number, Partial<Record<Kind, number>>>();
  private readonly tokens = new Map<number, number>();
  private feed: FeedItem[] = [];
  private afterActivity = -1;
  private afterSessions = -1;
  private foldedThrough: number | undefined;
  private retainMs = DEFAULT_RETAIN_MS;
  private heldAt: number | undefined;
  /** Increases when the store starts over, so a read begun before then is dropped. */
  private generation = 0;
  private stopPolling: (() => void) | undefined;

  getSnapshot = (): LiveSnapshot => this.snapshot;

  subscribe = (listener: () => void): (() => void) => {
    this.listeners.add(listener);
    return () => this.listeners.delete(listener);
  };

  /**
   * Calls `listener` with each session's rows as reads after the first bring them: what the
   * session did in the batches folded since the previous read, for views that show each event.
   */
  subscribeDeltas = (listener: (delta: Session) => void): (() => void) => {
    this.deltaListeners.add(listener);
    return () => this.deltaListeners.delete(listener);
  };

  start(): void {
    this.stopPolling ??= pollLoop(() => this.read());
  }

  stop(): void {
    this.stopPolling?.();
    this.stopPolling = undefined;
  }

  /**
   * Keeps at least `ms` of activity before the shown time. A longer range reads the activity of
   * the whole range again; the current snapshot stays until that read lands.
   */
  retain(ms: number): void {
    if (ms <= this.retainMs) return;
    this.retainMs = ms;
    this.generation++;
    this.seconds.clear();
    this.tokens.clear();
    this.afterActivity = -1;
  }

  /** While a paused page shows time `at`, keeps the activity before it too; undefined releases it. */
  hold(at: number | undefined): void {
    this.heldAt = at;
  }

  /** The oldest time the store keeps. */
  private cutoff(): number {
    return Math.min(Date.now(), this.heldAt ?? Infinity) - this.retainMs;
  }

  private async read(): Promise<void> {
    const started = Date.now();
    try {
      await this.poll(started);
      if (this.foldedThrough !== undefined) this.playhead.observe(this.foldedThrough, started, Date.now());
    } catch (error) {
      this.publishStatus({ status: "error", error: error instanceof Error ? error.message : String(error) });
      throw error;
    }
  }

  private async poll(started: number): Promise<void> {
    const generation = this.generation;
    const firstRead = this.afterSessions < 0;
    const params = new URLSearchParams({
      since_ms: String(this.cutoff()),
      after_activity: String(this.afterActivity),
      after_sessions: String(this.afterSessions),
    });
    const got = await api<LivePoll>(`/api/live?${params}`);
    const readMs = Date.now() - started;
    if (generation !== this.generation) return;
    for (const [second, kind, events, tokens] of got.activity) {
      if (!isKind(kind)) continue;
      const counts = this.seconds.get(second) ?? {};
      counts[kind] = (counts[kind] ?? 0) + events;
      this.seconds.set(second, counts);
      this.tokens.set(second, (this.tokens.get(second) ?? 0) + tokens);
    }
    // A fold of many sessions merges in slices, so frames keep coming while it does.
    let slice = performance.now();
    for (const wire of got.sessions) {
      const delta = fromWire(wire);
      if (!firstRead) for (const listener of this.deltaListeners) listener(delta);
      this.merge(delta, firstRead);
      if (performance.now() - slice > SLICE_MS) {
        await nextTask();
        slice = performance.now();
      }
    }
    const gained = got.afterActivity > this.afterActivity || got.afterSessions > this.afterSessions;
    // A longer range asked for while this read merged reads the activity again.
    if (generation === this.generation) this.afterActivity = got.afterActivity;
    this.afterSessions = got.afterSessions;
    const patch = { status: "live" as const, readMs, rowsSeenAt: !firstRead && gained ? Date.now() : undefined };
    // Most reads find no new fold: they change the status alone, not the sessions and counts.
    if (firstRead || gained || got.activity.length > 0 || got.sessions.length > 0) {
      this.forget();
      this.publish(patch);
    } else {
      this.publishStatus(patch);
    }
  }

  /** Adds what a session gained to what the store has of it, and tells the feed what changed. */
  private merge(delta: Session, firstRead: boolean): void {
    const s = this.sessions.get(delta.id);
    this.foldedThrough = Math.max(this.foldedThrough ?? delta.lastSeen, delta.lastSeen);
    if (!s) {
      this.sessions.set(delta.id, delta);
      if (!firstRead && !delta.parentId) this.tell(delta.id, "started", delta.firstSeen);
      if (!firstRead) this.tellChanges(delta, delta);
      return;
    }
    s.events += delta.events;
    s.toolCalls += delta.toolCalls;
    s.llmTurns += delta.llmTurns;
    s.errors += delta.errors;
    s.tokensIn += delta.tokensIn;
    s.tokensOut += delta.tokensOut;
    s.firstSeen = Math.min(s.firstSeen, delta.firstSeen);
    s.lastSeen = Math.max(s.lastSeen, delta.lastSeen);
    if (delta.state && (s.stateAt === undefined || (delta.stateAt ?? 0) >= s.stateAt)) {
      s.state = delta.state;
      s.stateAt = delta.stateAt;
    }
    s.parentId ??= delta.parentId;
    s.agentType ??= delta.agentType;
    s.harness ??= delta.harness;
    s.repo ??= delta.repo;
    s.user ??= delta.user;
    s.sourceSessionId ??= delta.sourceSessionId;
    s.model = delta.model ?? s.model;
    s.firstPrompt ??= delta.firstPrompt;
    s.aiTitle = delta.aiTitle ?? s.aiTitle;
    const ended = !s.outcome && delta.outcome;
    s.outcome = delta.outcome ?? s.outcome;
    if (!firstRead) this.tellChanges(s, { ...delta, outcome: ended ? delta.outcome : undefined });
  }

  /** Tells the feed a new prompt, failed tools and an ending among what `delta` brought. */
  private tellChanges(s: Session, delta: Session): void {
    if (delta.firstPrompt) this.tell(s.id, "prompted", delta.stateAt ?? delta.lastSeen, delta.firstPrompt);
    if (delta.errors > 0) this.tell(s.id, "failed", delta.lastSeen, delta.errors === 1 ? undefined : `${delta.errors} tools`);
    if (delta.outcome) {
      const score = delta.outcome.success;
      this.tell(s.id, "ended", delta.outcome.endedAt ?? delta.lastSeen, score === undefined ? undefined : `success ${Math.round(score)}`);
    }
  }

  private tell(sessionId: string, what: FeedItem["what"], at: number, detail?: string): void {
    this.feed.push({ key: `${sessionId}|${what}|${at}`, at, sessionId, what, detail });
  }

  /** Drops activity before the kept range, sessions long quiet, and the feed's oldest items. */
  private forget(): void {
    const cutoff = this.cutoff();
    for (const second of this.seconds.keys()) {
      if (second < cutoff) {
        this.seconds.delete(second);
        this.tokens.delete(second);
      }
    }
    for (const [id, s] of this.sessions) if (s.lastSeen < cutoff - FORGET_AFTER_MS) this.sessions.delete(id);
    // A fold's items come ahead of the shown time, often more than the cap: keep them all until
    // they show, and the newest of those already shown.
    const shownAt = this.heldAt ?? this.playhead.timeAt(Date.now());
    this.feed.sort((a, b) => b.at - a.at);
    const ahead = this.feed.findIndex((item) => item.at <= shownAt);
    this.feed = this.feed.slice(0, (ahead < 0 ? this.feed.length : ahead) + FEED_ITEMS);
  }

  /** Publishes `patch`, keeping the sessions and counts of the previous snapshot. */
  private publishStatus(patch: Partial<LiveSnapshot>): void {
    this.snapshot = {
      ...this.snapshot,
      ...patch,
      rowsSeenAt: patch.rowsSeenAt ?? this.snapshot.rowsSeenAt,
      readMs: patch.readMs ?? this.snapshot.readMs,
    };
    if (patch.status !== "error") delete this.snapshot.error;
    for (const listener of this.listeners) listener();
  }

  private publish(patch: Partial<LiveSnapshot>): void {
    const sessions = [...this.sessions.values()].sort((a, b) => b.lastSeen - a.lastSeen);
    const subagents = new Map<string, Session[]>();
    for (const s of sessions) {
      if (!s.parentId) continue;
      const siblings = subagents.get(s.parentId);
      if (siblings) siblings.push(s);
      else subagents.set(s.parentId, [s]);
    }
    for (const siblings of subagents.values()) siblings.sort((a, b) => a.firstSeen - b.firstSeen);
    const seconds: Second[] = [...this.seconds].map(([at, counts]) => ({ at, counts })).sort((a, b) => a.at - b.at);
    const buckets = new Map<number, Bucket>();
    for (const { at, counts } of seconds) {
      const start = Math.floor(at / BUCKET_MS) * BUCKET_MS;
      const bucket = buckets.get(start) ?? { start, events: 0, toolCalls: 0, tokens: 0 };
      for (const count of Object.values(counts)) bucket.events += count ?? 0;
      bucket.toolCalls += counts.tool ?? 0;
      bucket.tokens += this.tokens.get(at) ?? 0;
      buckets.set(start, bucket);
    }
    this.snapshot = {
      ...this.snapshot,
      ...patch,
      rowsSeenAt: patch.rowsSeenAt ?? this.snapshot.rowsSeenAt,
      readMs: patch.readMs ?? this.snapshot.readMs,
      foldedThrough: this.foldedThrough,
      sessions,
      byId: new Map(this.sessions),
      subagents,
      buckets: [...buckets.values()].sort((a, b) => a.start - b.start),
      seconds,
      feed: this.feed,
    };
    if (patch.status !== "error") delete this.snapshot.error;
    for (const listener of this.listeners) listener();
  }
}
