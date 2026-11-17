import {
  aggregate,
  call,
  column as field,
  eq,
  gte,
  literal,
  or,
  topK,
  type ConnectedClient,
  type Expression,
  type Project,
  type ScanOptions,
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
export const SERIES_MINUTES = 30;
// The most sessions one aggregate keeps exactly; the rows of further sessions fold into one row
// that this page drops.
const MAX_SESSIONS = 100_000;

export interface Session {
  id: string;
  /** The replay pass that produced this session, and the SWE-chat session it repeats. */
  replayPass: number;
  sourceSessionId?: string;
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
  tokensIn: number;
  tokensOut: number;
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

export interface LiveSnapshot {
  status: "connecting" | "waiting" | "live" | "error";
  error?: string;
  commitId?: string;
  /** Wall time this page last read new rows, after its first read. */
  rowsSeenAt?: number;
  /** The newest event time in the table: how far the folds reach. */
  foldedThrough?: number;
  /** The newest replay pass in the table. */
  replayPass?: number;
  sessions: Session[];
  byId: ReadonlyMap<string, Session>;
  /** The newest `observations_live` row ID this page has read for each recently active session. */
  newestEventRow: ReadonlyMap<string, bigint>;
  minutes: MinuteStats[];
  events: LiveEvent[];
}

export const EMPTY: LiveSnapshot = {
  status: "connecting",
  sessions: [],
  byId: new Map(),
  newestEventRow: new Map(),
  minutes: [],
  events: [],
};

const utf8 = (value: string) => literal({ type: "utf8", value });
/** One member of the JSON text in `input`, or null when it is missing or not JSON. */
const jsonMember = (input: Expression, key: string) => call("spql.json.get", input, utf8(key), utf8("coerce"));

/**
 * Follows `observations_live`: polls the branch head and, whenever a fold has appended to the
 * table, reads only the rows appended since the last read (by row ID). Sessions come from an
 * aggregate of those rows per session, their titles and first prompts from those rows' prompts,
 * and the minute series and event window from those rows of the last half hour.
 *
 * Each fold gives the rows it appends row IDs above every row already in the table, so reading
 * from the last row ID seen never misses a row. Within a fold, rows are numbered in the table's
 * sort order, by session, not in the order they were ingested.
 */
export class LiveStore {
  private readonly project: Project;
  private snapshot = EMPTY;
  private readonly listeners = new Set<() => void>();
  private readonly sessions = new Map<string, Session>();
  private readonly minutes = new Map<number, MinuteStats>();
  private readonly newestEventRow = new Map<string, bigint>();
  private events: LiveEvent[] = [];
  private nextRow = 0n;
  private versionId: string | undefined;
  private foldedThrough: number | undefined;
  private replayPass: number | undefined;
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
    const table = await this.project.table(head, [TABLES.observations]);
    if (!table) {
      this.commitId = head.commitId;
      this.publish({ status: "waiting" });
      return;
    }
    const firstRead = this.commitId === undefined;
    // Other tables' commits move the branch too; read only when a fold changed this one.
    let added = 0;
    if (table.identity.versionId !== this.versionId) {
      added = await this.readNewRows(table, firstRead);
      this.versionId = table.identity.versionId;
    }
    this.commitId = head.commitId;
    this.publish({ status: "live", rowsSeenAt: !firstRead && added > 0 ? Date.now() : undefined });
  }

  /** Reads the rows appended since the last read; returns how many there were. */
  private async readNewRows(table: Table, firstRead: boolean): Promise<number> {
    // Every read below covers the same rows of this one version.
    const newest = await newestRowId(table, this.nextRow);
    if (newest === undefined) return 0;
    const rowIds = [{ start: this.nextRow, end: newest + 1n }];
    const [sessions, texts] = await Promise.all([readSessions(table, rowIds), readTexts(table, rowIds)]);
    const added = this.addSessions(sessions);
    this.addTexts(texts);
    // Publish as each part lands, so a first load shows sessions before the event window.
    if (firstRead) this.publish({ status: "live" });
    this.addEvents(await readRecent(table, rowIds));
    this.nextRow = newest + 1n;
    return added;
  }

  /** Adds per-session aggregates of new rows to their sessions; returns the rows they cover. */
  private addSessions(rows: ArrowTable | null): number {
    if (!rows) return 0;
    const get = (name: string) => column(rows, name);
    const [sid, other, count, pass, source, parent, harness, model, repo] = [
      "session_id", "scandal.other", "scandal.rows", "replay_pass", "source_session_id", "parent_session_id", "harness",
      "model", "repo_id",
    ].map(get);
    const [first, last, tools, turns, tin, tout] = [
      "first_observed_time", "last_observed_time", "tool_calls", "llm_turns", "input_tokens", "output_tokens",
    ].map(get);
    let added = 0;
    for (let i = 0; i < rows.numRows; i++) {
      added += toNumber(count(i));
      const id = text(sid(i));
      if (!id || other(i) === true) continue;
      const seenFirst = toMillis(first(i)) ?? 0;
      const seenLast = toMillis(last(i)) ?? seenFirst;
      let s = this.sessions.get(id);
      if (!s) {
        s = {
          id, replayPass: toNumber(pass(i)), sourceSessionId: text(source(i)),
          firstSeen: seenFirst, lastSeen: seenLast,
          events: 0, toolCalls: 0, llmTurns: 0, tokensIn: 0, tokensOut: 0,
        };
        this.sessions.set(id, s);
      }
      s.parentId ??= text(parent(i));
      // SWE-chat names the harness "unknown" on some rows of sessions whose other rows name it.
      const named = text(harness(i));
      if (named !== "unknown") s.harness ??= named;
      s.repo ??= text(repo(i));
      s.model = text(model(i)) ?? s.model;
      s.firstSeen = Math.min(s.firstSeen, seenFirst);
      s.lastSeen = Math.max(s.lastSeen, seenLast);
      s.events += toNumber(count(i));
      s.toolCalls += toNumber(tools(i));
      s.llmTurns += toNumber(turns(i));
      s.tokensIn += toNumber(tin(i));
      s.tokensOut += toNumber(tout(i));
      this.foldedThrough = Math.max(this.foldedThrough ?? seenLast, seenLast);
      this.replayPass = Math.max(this.replayPass ?? s.replayPass, s.replayPass);
    }
    return added;
  }

  /** Gives sessions the newest AI title and the first prompt that states intent. */
  private addTexts(rows: ArrowTable | null): void {
    if (!rows) return;
    const [sid, seq, name, prompt, title] = ["session_id", "session_seq", "name", "prompt", "title"].map((n) => column(rows, n));
    const order = Array.from({ length: rows.numRows }, (_, i) => i).sort((a, b) => toNumber(seq(a)) - toNumber(seq(b)));
    for (const i of order) {
      const s = this.sessions.get(text(sid(i)) ?? "");
      if (!s) continue;
      if (name(i) === "ai_title") {
        s.aiTitle = text(title(i)) ?? s.aiTitle;
        continue;
      }
      const p = text(prompt(i));
      // A later prompt replaces harness boilerplate.
      if (p && (!s.firstPrompt || (isBoilerplate(s.firstPrompt) && !isBoilerplate(p)))) s.firstPrompt = p;
    }
  }

  /** Adds new rows of the last half hour to the minute series and the event window. */
  private addEvents(rows: ArrowTable | null): void {
    const cutoff = Date.now() - EVENT_WINDOW_MS;
    const added: LiveEvent[] = [];
    if (rows) {
      const [sid, at, type, name, tin, tout, rowId] = ["session_id", "observed_time", "type", "name", "input_tokens", "output_tokens", ROW_ID].map(
        (n) => column(rows, n),
      );
      for (let i = 0; i < rows.numRows; i++) {
        const id = text(sid(i));
        const when = toMillis(at(i));
        if (!id || when === undefined) continue;
        const rid = toBigInt(rowId(i));
        if (rid > (this.newestEventRow.get(id) ?? -1n)) this.newestEventRow.set(id, rid);
        const minute = Math.floor(when / 60_000);
        const bucket = this.minutes.get(minute) ?? { minute, events: 0, toolCalls: 0, tokens: 0 };
        bucket.events += 1;
        bucket.toolCalls += type(i) === "TOOL" ? 1 : 0;
        bucket.tokens += toNumber(tin(i)) + toNumber(tout(i));
        this.minutes.set(minute, bucket);
        if (when >= cutoff) added.push({ rowId: rid, sessionId: id, at: when, type: text(type(i)) ?? "", name: text(name(i)) ?? "" });
      }
    }
    // In time order: a fold numbers its rows in the table's sort order, by session.
    this.events = this.events.concat(added).filter((e) => e.at >= cutoff).sort((a, b) => a.at - b.at);
    const oldest = Math.floor(Date.now() / 60_000) - SERIES_MINUTES;
    for (const minute of this.minutes.keys()) if (minute < oldest) this.minutes.delete(minute);
  }

  private publish(patch: Partial<LiveSnapshot>): void {
    const sessions = [...this.sessions.values()].sort((a, b) => b.lastSeen - a.lastSeen);
    const minutes = [...this.minutes.values()].sort((a, b) => a.minute - b.minute);
    this.snapshot = {
      ...this.snapshot,
      ...patch,
      commitId: this.commitId,
      rowsSeenAt: patch.rowsSeenAt ?? this.snapshot.rowsSeenAt,
      foldedThrough: this.foldedThrough,
      replayPass: this.replayPass,
      sessions,
      byId: new Map(this.sessions),
      newestEventRow: new Map(this.newestEventRow),
      minutes,
      events: this.events,
    };
    if (patch.status !== "error") delete this.snapshot.error;
    for (const listener of this.listeners) listener();
  }
}

type RowIds = NonNullable<ScanOptions["rowIds"]>;
type NamedAggregate = Parameters<typeof aggregate>[1][number];

async function read(table: Table, options: ScanOptions): Promise<ArrowTable | null> {
  return (await table.scan({ lanes: READ_LANES, ...options })).toArrow();
}

/** The newest row ID from `start` on, or undefined when there is none. */
async function newestRowId(table: Table, start: bigint): Promise<bigint | undefined> {
  const rows = await read(table, {
    columns: ["batch_seq"],
    rowIdColumn: ROW_ID,
    rowIds: [{ start, end: END }],
    emit: topK([{ column: ROW_ID, descending: true }], 1),
  });
  return rows && rows.numRows > 0 ? toBigInt(column(rows, ROW_ID)(0)) : undefined;
}

function columnAggregate(type: "min" | "max" | "sum", name: string, input: string): NamedAggregate {
  const of = { column: input };
  const fn = type === "min" ? { type, min: of } : type === "max" ? { type, max: of } : { type, sum: of };
  return { name, function: fn };
}

/** One row per session in `rowIds`: its counts, tokens, times and descriptive values. */
function readSessions(table: Table, rowIds: RowIds): Promise<ArrowTable | null> {
  const projected: Array<[string, Expression]> = [
    ["session_id", field("session_id")],
    ["replay_pass", field("replay_pass")],
    ["source_session_id", field("source_session_id")],
    ["parent_session_id", field("parent_session_id")],
    ["service_name", field("service_name")],
    ["provided_model_name", field("provided_model_name")],
    ["repo", jsonMember(field("attributes"), "repo_id")],
    ["observed_time", field("observed_time")],
    ["is_tool", eq(field("type"), utf8("TOOL"))],
    ["is_turn", eq(field("name"), utf8("assistant_response"))],
    ["input_tokens", field("input_tokens")],
    ["output_tokens", field("output_tokens")],
  ];
  return read(table, {
    projection: projected.map(([name, expression]) => ({ name, expression })),
    rowIds,
    emit: aggregate(
      ["session_id"],
      [
        columnAggregate("max", "replay_pass", "replay_pass"),
        columnAggregate("max", "source_session_id", "source_session_id"),
        columnAggregate("max", "parent_session_id", "parent_session_id"),
        // A session's rows name one harness, or "unknown", which sorts after every name.
        columnAggregate("min", "harness", "service_name"),
        columnAggregate("max", "model", "provided_model_name"),
        columnAggregate("max", "repo_id", "repo"),
        columnAggregate("min", "first_observed_time", "observed_time"),
        columnAggregate("max", "last_observed_time", "observed_time"),
        columnAggregate("sum", "tool_calls", "is_tool"),
        columnAggregate("sum", "llm_turns", "is_turn"),
        columnAggregate("sum", "input_tokens", "input_tokens"),
        columnAggregate("sum", "output_tokens", "output_tokens"),
      ],
      MAX_SESSIONS,
    ),
  });
}

/** The prompts and AI titles in `rowIds`, as text. */
function readTexts(table: Table, rowIds: RowIds): Promise<ArrowTable | null> {
  return read(table, {
    filter: or(eq(field("name"), utf8("user_prompt")), eq(field("name"), utf8("ai_title"))),
    projection: [
      { name: "session_id", expression: field("session_id") },
      { name: "session_seq", expression: field("session_seq") },
      { name: "name", expression: field("name") },
      { name: "prompt", expression: jsonMember(field("input"), "content") },
      { name: "title", expression: jsonMember(jsonMember(field("output"), "content"), "aiTitle") },
    ],
    rowIds,
  });
}

/**
 * The rows in `rowIds` of the last half hour, with their row IDs. The time filter skips older
 * folds' files by their statistics, which matters on the first read.
 */
function readRecent(table: Table, rowIds: RowIds): Promise<ArrowTable | null> {
  const since = BigInt(Date.now() - SERIES_MINUTES * 60_000) * 1_000_000n;
  return read(table, {
    columns: ["session_id", "observed_time", "type", "name", "input_tokens", "output_tokens"],
    filter: gte(field("observed_time"), literal({ type: "timestamp", unit: "ns", value: since })),
    rowIds,
    rowIdColumn: ROW_ID,
  });
}
