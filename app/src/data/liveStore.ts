import {
  column as field,
  gte,
  literal,
  topK,
  type ConnectedClient,
  type Expression,
  type Project,
  type Table,
} from "@spiraldb/sdk";
import type { Table as ArrowTable } from "apache-arrow";

import { config, TABLES } from "../config.ts";
import { isBoilerplate } from "../sessionTitle.ts";
import { column, text, toBigInt, toMillis, toNumber } from "./arrow.ts";

const ROW_ID = "_row_id";
const END = (1n << 64n) - 1n;
const POLL_MS = 2_500;
const READ_LANES = 8;
export const EVENT_WINDOW_MS = 15 * 60_000;

export interface Session {
  id: string;
  /** The replay pass that produced this session, and the SWE-chat session it repeats. */
  replayPass: number;
  sourceSessionId?: string;
  traceId?: string;
  parentId?: string;
  harness?: string;
  model?: string;
  repo?: string;
  aiTitle?: string;
  firstPrompt?: string;
  firstSeen: number;
  lastSeen: number;
  events: number;
  toolCalls: number;
  llmTurns: number;
  userPrompts: number;
  tokensIn: number;
  tokensOut: number;
  cacheRead: number;
}

export interface MinuteStats {
  minute: number;
  events: number;
  toolCalls: number;
  tokens: number;
}

export interface LiveEvent {
  rowId: bigint;
  sessionId: string;
  at: number;
  type: string;
  name: string;
}

export interface ReplayPosition {
  batch: number;
  ingestedAt: number;
  pass: number;
  /** Original time of the newest source row the replay has read. */
  sourceTime: number;
  sessionsPerMinute: number;
  realtimeMs: number;
}

export interface LiveSnapshot {
  status: "connecting" | "waiting" | "live" | "error";
  error?: string;
  commitId?: string;
  /** Wall time this page last read new rows, after its first read. */
  rowsSeenAt?: number;
  /** The newest event time in the folded session rollups: how far the tables reach. */
  foldedThrough?: number;
  sessions: Session[];
  byId: ReadonlyMap<string, Session>;
  /** The newest `observations_live` row ID this page has read for each session. */
  newestEventRow: ReadonlyMap<string, bigint>;
  minutes: MinuteStats[];
  events: LiveEvent[];
  replay?: ReplayPosition;
}

export const EMPTY: LiveSnapshot = {
  status: "connecting",
  sessions: [],
  byId: new Map(),
  newestEventRow: new Map(),
  minutes: [],
  events: [],
};

/**
 * Follows the live tables: polls the branch head and, whenever a fold has appended to a table,
 * reads only the rows appended since the last read (by row ID) into session aggregates, minute
 * series and a rolling event window.
 *
 * Each fold gives the rows it appends row IDs above every row already in the table, so reading
 * from the last row ID seen never misses a row. Within a fold, rows are numbered in the table's
 * sort order, not in the order they were ingested, and each table folds on its own schedule.
 */
export class LiveStore {
  private readonly project: Project;
  private snapshot = EMPTY;
  private readonly listeners = new Set<() => void>();
  private readonly sessions = new Map<string, Session>();
  private readonly minutes = new Map<number, MinuteStats>();
  private readonly newestEventRow = new Map<string, bigint>();
  private events: LiveEvent[] = [];
  private nextActivityRow = 0n;
  private nextEventRow = 0n;
  private nextProgressRow = 0n;
  /** The version of each live table this page last read. */
  private readonly versions = new Map<string, string>();
  private replay: ReplayPosition | undefined;
  private foldedThrough: number | undefined;
  private commitId: string | undefined;
  private timer: ReturnType<typeof setTimeout> | undefined;
  private stopped = false;

  constructor(client: ConnectedClient) {
    this.project = client.project(config.projectId);
  }

  getSnapshot = (): LiveSnapshot => this.snapshot;

  subscribe = (listener: () => void): (() => void) => {
    this.listeners.add(listener);
    return () => this.listeners.delete(listener);
  };

  start(): void {
    this.stopped = false;
    void this.tick();
  }

  stop(): void {
    this.stopped = true;
    clearTimeout(this.timer);
  }

  private async tick(): Promise<void> {
    try {
      await this.poll();
    } catch (error) {
      this.publish({ status: "error", error: error instanceof Error ? error.message : String(error) });
    }
    if (!this.stopped) this.timer = setTimeout(() => void this.tick(), POLL_MS);
  }

  private async poll(): Promise<void> {
    const head = await this.project.branch("main");
    if (head.commitId === this.commitId) return;
    const [activity, observations, progress] = await Promise.all([
      this.project.table(head, [TABLES.activity]),
      this.project.table(head, [TABLES.observations]),
      this.project.table(head, [TABLES.progress]),
    ]);
    if (!activity || !observations || !progress) {
      this.commitId = head.commitId;
      this.publish({ status: "waiting" });
      return;
    }
    const firstRead = this.commitId === undefined;
    // Other tables' commits move the branch too; read only the tables a fold changed.
    const changed = (table: Table) => this.versions.get(table.identity.resourceId) !== table.identity.versionId;
    const read = async (table: Table, reader: (table: Table) => Promise<number>) => {
      if (!changed(table)) return 0;
      const rows = await reader(table);
      this.versions.set(table.identity.resourceId, table.identity.versionId);
      return rows;
    };
    let added = await read(activity, (t) => this.readActivity(t));
    // Publish as each part lands, so a first load shows sessions before the event window.
    if (firstRead) this.publish({ status: "live" });
    const [events, replay] = await Promise.all([
      read(observations, (t) => this.readEvents(t)).then((n) => {
        if (firstRead) this.publish({});
        return n;
      }),
      read(progress, (t) => this.readProgress(t)),
    ]);
    added += events + replay;
    this.commitId = head.commitId;
    this.publish({ status: "live", rowsSeenAt: !firstRead && added > 0 ? Date.now() : undefined });
  }

  /** Adds new rollup rows to their sessions; returns how many rows it read. */
  private async readActivity(table: Table): Promise<number> {
    const rows = await readFrom(table, this.nextActivityRow);
    if (!rows) return 0;
    const get = (name: string) => column(rows, name);
    const [sid, trace, parent, harness, model, repo, title, prompt, pass, source] = [
      "session_id", "trace_id", "parent_session_id", "harness", "model", "repo_id", "ai_title", "first_prompt",
      "replay_pass", "source_session_id",
    ].map(get);
    const [first, last, minute, rowId] = ["first_observed_time", "last_observed_time", "minute", ROW_ID].map(get);
    const [events, tools, turns, prompts, tin, tout, cache] = [
      "events", "tool_calls", "llm_turns", "user_prompts", "input_tokens", "output_tokens", "cache_read_tokens",
    ].map(get);

    for (let i = 0; i < rows.numRows; i++) {
      const rid = toBigInt(rowId(i));
      if (rid >= this.nextActivityRow) this.nextActivityRow = rid + 1n;
      const id = text(sid(i));
      if (!id) continue;
      const seenFirst = toMillis(first(i)) ?? 0;
      const seenLast = toMillis(last(i)) ?? seenFirst;
      let s = this.sessions.get(id);
      if (!s) {
        s = {
          id, replayPass: toNumber(pass(i)), sourceSessionId: text(source(i)),
          firstSeen: seenFirst, lastSeen: seenLast,
          events: 0, toolCalls: 0, llmTurns: 0, userPrompts: 0, tokensIn: 0, tokensOut: 0, cacheRead: 0,
        };
        this.sessions.set(id, s);
      }
      s.traceId ??= text(trace(i));
      s.parentId ??= text(parent(i));
      s.harness ??= text(harness(i));
      s.repo ??= text(repo(i));
      const p = text(prompt(i));
      // Keep the first prompt that states intent; a later one replaces harness boilerplate.
      if (p && (!s.firstPrompt || (isBoilerplate(s.firstPrompt) && !isBoilerplate(p)))) s.firstPrompt = p;
      s.model = text(model(i)) ?? s.model;
      s.aiTitle = text(title(i)) ?? s.aiTitle;
      s.firstSeen = Math.min(s.firstSeen, seenFirst);
      s.lastSeen = Math.max(s.lastSeen, seenLast);
      this.foldedThrough = Math.max(this.foldedThrough ?? seenLast, seenLast);
      const n = toNumber(events(i));
      const t = toNumber(tools(i));
      s.events += n;
      s.toolCalls += t;
      s.llmTurns += toNumber(turns(i));
      s.userPrompts += toNumber(prompts(i));
      s.tokensIn += toNumber(tin(i));
      s.tokensOut += toNumber(tout(i));
      s.cacheRead += toNumber(cache(i));

      const m = toNumber(minute(i));
      const bucket = this.minutes.get(m) ?? { minute: m, events: 0, toolCalls: 0, tokens: 0 };
      bucket.events += n;
      bucket.toolCalls += t;
      bucket.tokens += toNumber(tin(i)) + toNumber(tout(i));
      this.minutes.set(m, bucket);
    }
    return rows.numRows;
  }

  /**
   * Reads the events of the window that the table gained since the last read. The time filter
   * skips the files of earlier folds by their statistics, which matters on the first read.
   */
  private async readEvents(table: Table): Promise<number> {
    const cutoff = Date.now() - EVENT_WINDOW_MS;
    const recent = gte(field("observed_time"), literal({ type: "timestamp", unit: "ns", value: BigInt(cutoff) * 1_000_000n }));
    const rows = await readFrom(table, this.nextEventRow, ["session_id", "observed_time", "type", "name"], recent);
    if (!rows) return 0;
    const [sid, at, type, name, rowId] = ["session_id", "observed_time", "type", "name", ROW_ID].map((n) => column(rows, n));
    const added: LiveEvent[] = [];
    for (let i = 0; i < rows.numRows; i++) {
      const id = text(sid(i));
      const when = toMillis(at(i));
      const rid = toBigInt(rowId(i));
      if (rid >= this.nextEventRow) this.nextEventRow = rid + 1n;
      if (!id || when === undefined) continue;
      if (rid > (this.newestEventRow.get(id) ?? -1n)) this.newestEventRow.set(id, rid);
      added.push({ rowId: rid, sessionId: id, at: when, type: text(type(i)) ?? "", name: text(name(i)) ?? "" });
    }
    // In time order: a fold numbers its rows in the table's sort order, by session.
    this.events = this.events.concat(added).filter((e) => e.at >= cutoff).sort((a, b) => a.at - b.at);
    return rows.numRows;
  }

  private async readProgress(table: Table): Promise<number> {
    const columns = ["batch_seq", "ingested_at", "replay_pass", "source_time", "sessions_per_minute", "realtime_ns"];
    // The first read needs only the newest batch; later reads tail the rows after it.
    const rows =
      this.nextProgressRow === 0n
        ? await (
            await table.scan({ columns, rowIdColumn: ROW_ID, emit: topK([{ column: "batch_seq", descending: true }], 1), lanes: READ_LANES })
          ).toArrow()
        : await readFrom(table, this.nextProgressRow, columns);
    if (!rows || rows.numRows === 0) return 0;
    const [batch, ingested, pass, source, rate, realtime, rowId] = [...columns, ROW_ID].map((n) => column(rows, n));
    let last = 0;
    for (let i = 1; i < rows.numRows; i++) if (toNumber(batch(i)) > toNumber(batch(last))) last = i;
    this.replay = {
      batch: toNumber(batch(last)),
      ingestedAt: toMillis(ingested(last)) ?? 0,
      pass: toNumber(pass(last)),
      sourceTime: toMillis(source(last)) ?? 0,
      sessionsPerMinute: toNumber(rate(last)),
      realtimeMs: toNumber(realtime(last)) / 1e6,
    };
    for (let i = 0; i < rows.numRows; i++) {
      const rid = toBigInt(rowId(i));
      if (rid >= this.nextProgressRow) this.nextProgressRow = rid + 1n;
    }
    return rows.numRows;
  }

  private publish(patch: Partial<LiveSnapshot>): void {
    const sessions = [...this.sessions.values()].sort((a, b) => b.lastSeen - a.lastSeen);
    const minutes = [...this.minutes.values()].sort((a, b) => a.minute - b.minute);
    this.snapshot = {
      ...this.snapshot,
      ...patch,
      commitId: this.commitId,
      rowsSeenAt: patch.rowsSeenAt ?? this.snapshot.rowsSeenAt,
      sessions,
      byId: new Map(this.sessions),
      newestEventRow: new Map(this.newestEventRow),
      minutes,
      events: this.events,
      replay: this.replay,
      foldedThrough: this.foldedThrough,
    };
    if (patch.status !== "error") delete this.snapshot.error;
    for (const listener of this.listeners) listener();
  }
}

/** Rows of `table` from row ID `start` on, with their row IDs, or `null` when there are none. */
async function readFrom(table: Table, start: bigint, columns?: string[], filter?: Expression): Promise<ArrowTable | null> {
  // Each fold appends its own files, so read splits in parallel; consumers place rows by row ID
  // or time and do not depend on the order they arrive in.
  const scan = await table.scan({ columns, filter, rowIds: [{ start, end: END }], rowIdColumn: ROW_ID, lanes: READ_LANES });
  return scan.toArrow();
}
