import { isBoilerplate } from "../sessionTitle.ts";
import { api } from "../spiral/session.ts";
import { Playhead } from "./playhead.ts";
import { pollLoop } from "./poll.ts";

/** How far before the shown time the store keeps rows, unless a view asks for more (`retain`). */
const DEFAULT_RETAIN_MS = 30 * 60_000;
/** Throughput is counted in buckets this long; a view sums them into its own steps. */
export const BUCKET_MS = 10_000;

export interface Session {
  id: string;
  /** The replay pass that produced this session, and the SWE-chat session it repeats. */
  replayPass: number;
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
  /** SWE-chat's verdict, once the session has ended. */
  outcome?: Outcome;
  aiTitle?: string;
  firstPrompt?: string;
  firstSeen: number;
  lastSeen: number;
  events: number;
  toolCalls: number;
  llmTurns: number;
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

export interface LiveEvent {
  rowId: number;
  sessionId: string;
  at: number;
  type: string;
  name: string;
  /** SWE-chat's turn type, such as `tool_use`, `tool_result` or `progress`. */
  turn?: string;
}

export interface LiveSnapshot {
  status: "connecting" | "waiting" | "live" | "error";
  error?: string;
  /** Wall time this page last read new rows, after its first read. */
  rowsSeenAt?: number;
  /** The newest event time in the table: how far the folds reach. */
  foldedThrough?: number;
  /** The newest replay pass in the table. */
  replayPass?: number;
  sessions: Session[];
  byId: ReadonlyMap<string, Session>;
  /** Each parent's subagents, in the order they started. */
  subagents: ReadonlyMap<string, readonly Session[]>;
  /** The newest `observations_live` row ID this page has read for each recently active session. */
  newestEventRow: ReadonlyMap<string, number>;
  /** Throughput of the kept rows, in time order. */
  buckets: Bucket[];
  /** The kept rows, in time order. */
  events: LiveEvent[];
}

export const EMPTY: LiveSnapshot = {
  status: "connecting",
  sessions: [],
  byId: new Map(),
  subagents: new Map(),
  newestEventRow: new Map(),
  buckets: [],
  events: [],
};

type Columns = Record<string, unknown[]>;

/** How many of `events`, sorted by time, happened at or before `at`. */
export function countThrough(events: readonly LiveEvent[], at: number): number {
  let lo = 0;
  let hi = events.length;
  while (lo < hi) {
    const mid = (lo + hi) >>> 1;
    if (events[mid].at <= at) lo = mid + 1;
    else hi = mid;
  }
  return lo;
}

/** What `observations_live` gained since a row ID, as the backend reads it for this user. */
type LiveRows =
  | { version: string; unchanged: true }
  | { version: string; newestRow: null }
  | { version: string; newestRow: number; sessions: Columns; texts: Columns; events: Columns; outcomes: Columns };

const text = (value: unknown): string | undefined => (typeof value === "string" && value.length > 0 ? value : undefined);
const num = (value: unknown): number => (typeof value === "number" ? value : 0);

/**
 * Follows `observations_live` through the backend: polls it back to back, at most once a second,
 * and whenever a fold has appended to the table, reads only the rows appended since the last read
 * (by row ID). The backend returns one aggregate per session, the prompt and title rows, and the
 * rows the store keeps: those of the last half hour, or of a longer range a view asks for.
 *
 * Each fold gives the rows it appends row IDs above every row already in the table, so reading
 * from the last row ID seen never misses a row.
 */
export class LiveStore {
  /** The time the Live page shows, trailing the newest folded row. */
  readonly playhead = new Playhead();
  private snapshot = EMPTY;
  private readonly listeners = new Set<() => void>();
  private readonly sessions = new Map<string, Session>();
  private readonly buckets = new Map<number, Bucket>();
  private readonly newestEventRow = new Map<string, number>();
  private events: LiveEvent[] = [];
  private nextRow = 0;
  private version = "";
  private foldedThrough: number | undefined;
  private replayPass: number | undefined;
  private firstRead = true;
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

  start(): void {
    this.stopPolling ??= pollLoop(() => this.read());
  }

  stop(): void {
    this.stopPolling?.();
    this.stopPolling = undefined;
  }

  /**
   * Keeps at least `ms` of rows before the shown time. The store has read only the rows it kept,
   * so a longer range reads the table again from its first row; the current snapshot stays until
   * that read lands.
   */
  retain(ms: number): void {
    if (ms <= this.retainMs) return;
    this.retainMs = ms;
    this.generation++;
    this.sessions.clear();
    this.buckets.clear();
    this.newestEventRow.clear();
    this.events = [];
    this.nextRow = 0;
    this.version = "";
    this.foldedThrough = undefined;
    this.replayPass = undefined;
    this.firstRead = true;
  }

  /** While a paused page shows time `at`, keeps the rows before it too; undefined releases them. */
  hold(at: number | undefined): void {
    this.heldAt = at;
  }

  /** The oldest row time the store keeps. */
  private cutoff(): number {
    return Math.min(Date.now(), this.heldAt ?? Infinity) - this.retainMs;
  }

  private async read(): Promise<void> {
    const started = Date.now();
    try {
      await this.poll();
      if (this.foldedThrough !== undefined) this.playhead.observe(this.foldedThrough, started, Date.now());
    } catch (error) {
      this.publish({ status: "error", error: error instanceof Error ? error.message : String(error) });
      throw error;
    }
  }

  private async poll(): Promise<void> {
    const generation = this.generation;
    const params = new URLSearchParams({ after: String(this.nextRow), version: this.version, since_ms: String(this.cutoff()) });
    const rows = await api<LiveRows>(`/api/live/rows?${params}`);
    if (generation !== this.generation || "unchanged" in rows) return;
    this.version = rows.version;
    let added = 0;
    if (rows.newestRow !== null) {
      added = this.addSessions(rows.sessions);
      this.addTexts(rows.texts);
      this.addEvents(rows.events);
      this.addOutcomes(rows.outcomes);
      this.nextRow = rows.newestRow + 1;
    }
    const firstRead = this.firstRead;
    this.firstRead = false;
    this.publish({ status: "live", rowsSeenAt: !firstRead && added > 0 ? Date.now() : undefined });
  }

  /** Adds per-session aggregates of new rows to their sessions; returns the rows they cover. */
  private addSessions(c: Columns): number {
    const ids = c.session_id ?? [];
    let added = 0;
    for (let i = 0; i < ids.length; i++) {
      const count = num(c["scandal.rows"][i]);
      added += count;
      const id = text(ids[i]);
      if (!id) continue;
      const seenFirst = num(c.first_observed_time[i]);
      const seenLast = num(c.last_observed_time[i]) || seenFirst;
      let s = this.sessions.get(id);
      if (!s) {
        s = {
          id, replayPass: num(c.replay_pass[i]), sourceSessionId: text(c.source_session_id[i]),
          firstSeen: seenFirst, lastSeen: seenLast,
          events: 0, toolCalls: 0, llmTurns: 0, tokensIn: 0, tokensOut: 0,
        };
        this.sessions.set(id, s);
      }
      s.parentId ??= text(c.parent_session_id[i]);
      s.agentType ??= text(c.agent_type[i]);
      // SWE-chat names the harness "unknown" on some rows of sessions whose other rows name it.
      const named = text(c.harness[i]);
      if (named !== "unknown") s.harness ??= named;
      s.repo ??= text(c.repo_id[i]);
      s.user ??= text(c.user_id?.[i]);
      s.model = text(c.model[i]) ?? s.model;
      s.firstSeen = Math.min(s.firstSeen, seenFirst);
      s.lastSeen = Math.max(s.lastSeen, seenLast);
      s.events += count;
      s.toolCalls += num(c.tool_calls[i]);
      s.llmTurns += num(c.llm_turns[i]);
      s.tokensIn += num(c.input_tokens[i]);
      s.tokensOut += num(c.output_tokens[i]);
      this.foldedThrough = Math.max(this.foldedThrough ?? seenLast, seenLast);
      this.replayPass = Math.max(this.replayPass ?? s.replayPass, s.replayPass);
    }
    return added;
  }

  /**
   * Gives sessions the newest title and the first prompt that states intent. A session's title
   * is its AI title, or for a subagent, the description of the `Task` call that started it, which
   * its prompt row carries.
   */
  private addTexts(c: Columns): void {
    const ids = c.session_id ?? [];
    const order = Array.from({ length: ids.length }, (_, i) => i).sort((a, b) => num(c.session_seq[a]) - num(c.session_seq[b]));
    for (const i of order) {
      const s = this.sessions.get(text(ids[i]) ?? "");
      if (!s) continue;
      s.aiTitle = text(c.ai_title[i]) ?? s.aiTitle;
      if (c.name[i] === "ai_title") continue;
      const p = text(c.prompt_text[i]);
      // A later prompt replaces harness boilerplate.
      if (p && (!s.firstPrompt || (isBoilerplate(s.firstPrompt) && !isBoilerplate(p)))) s.firstPrompt = p;
    }
  }

  /** Gives sessions that ended their outcome. */
  private addOutcomes(c: Columns | undefined): void {
    const ids = c?.session_id ?? [];
    for (let i = 0; i < ids.length; i++) {
      const s = this.sessions.get(text(ids[i]) ?? "");
      if (!s || !c) continue;
      const value = (column: string) => (typeof c[column][i] === "number" ? (c[column][i] as number) : undefined);
      s.outcome = { endedAt: value("ended_at"), success: value("success"), persona: text(c.persona[i]), agentShare: value("agent_share") };
    }
  }

  /** Adds the new rows the store keeps to the throughput buckets and the events. */
  private addEvents(c: Columns): void {
    const cutoff = this.cutoff();
    const ids = c.session_id ?? [];
    const added: LiveEvent[] = [];
    for (let i = 0; i < ids.length; i++) {
      const id = text(ids[i]);
      const when = c.observed_time[i];
      if (!id || typeof when !== "number") continue;
      const rowId = num(c._row_id[i]);
      if (rowId > (this.newestEventRow.get(id) ?? -1)) this.newestEventRow.set(id, rowId);
      if (when < cutoff) continue;
      const start = Math.floor(when / BUCKET_MS) * BUCKET_MS;
      const bucket = this.buckets.get(start) ?? { start, events: 0, toolCalls: 0, tokens: 0 };
      bucket.events += 1;
      bucket.toolCalls += c.type[i] === "TOOL" ? 1 : 0;
      bucket.tokens += num(c.input_tokens[i]) + num(c.output_tokens[i]);
      this.buckets.set(start, bucket);
      added.push({ rowId, sessionId: id, at: when, type: text(c.type[i]) ?? "", name: text(c.name[i]) ?? "", turn: text(c.event_name?.[i]) });
    }
    // In time order: a fold numbers its rows in the table's sort order, by session.
    this.events = this.events.concat(added).filter((e) => e.at >= cutoff).sort((a, b) => a.at - b.at);
    for (const start of this.buckets.keys()) if (start + BUCKET_MS <= cutoff) this.buckets.delete(start);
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
    const buckets = [...this.buckets.values()].sort((a, b) => a.start - b.start);
    this.snapshot = {
      ...this.snapshot,
      ...patch,
      rowsSeenAt: patch.rowsSeenAt ?? this.snapshot.rowsSeenAt,
      foldedThrough: this.foldedThrough,
      replayPass: this.replayPass,
      sessions,
      byId: new Map(this.sessions),
      subagents,
      newestEventRow: new Map(this.newestEventRow),
      buckets,
      events: this.events,
    };
    if (patch.status !== "error") delete this.snapshot.error;
    for (const listener of this.listeners) listener();
  }
}
