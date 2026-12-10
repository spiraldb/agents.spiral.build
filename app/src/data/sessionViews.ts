import type { ConversationEvent, ConversationSession } from "./conversations.ts";

/** A tool call, once: from its call row with the result's failure, or a result without a call. */
export interface ToolCall {
  name: string;
  isFailed: boolean;
  filePath?: string;
  event: ConversationEvent;
}

/**
 * A session's tool calls in order. Some agents report a call and its result as two rows, others
 * only the result; each call counts once either way.
 */
export function toolCallsOf(events: readonly ConversationEvent[]): ToolCall[] {
  const called = new Set(events.filter((e) => e.kind === "tool_call" && e.toolCallId).map((e) => e.toolCallId));
  const results = new Map(events.filter((e) => e.kind === "tool_result" && e.toolCallId).map((e) => [e.toolCallId!, e]));
  const calls: ToolCall[] = [];
  for (const e of events) {
    if (e.kind === "tool_call") {
      const result = e.toolCallId ? results.get(e.toolCallId) : undefined;
      calls.push({ name: e.toolName ?? result?.toolName ?? "Tool", isFailed: result?.toolFailed === true, filePath: e.filePath ?? result?.filePath, event: e });
    } else if (e.kind === "tool_result" && !(e.toolCallId && called.has(e.toolCallId))) {
      calls.push({ name: e.toolName ?? "Tool", isFailed: e.toolFailed === true, filePath: e.filePath, event: e });
    }
  }
  return calls;
}

// ---------- Context curve ----------

/** A model request's context: the input it sent, and how much of that was read from the cache. */
export interface ContextPoint {
  /** The input it sent: new input and the input read from or written to the cache. */
  tokens: number;
  cacheRead: number;
  /** Whether the context fell sharply from the request before, as it does when the agent compacts. */
  isCompacted: boolean;
}

export interface ContextCurve {
  /** The model the curve follows, when the agent names one. */
  model?: string;
  points: ContextPoint[];
  peak: number;
  compactions: number;
  hasCache: boolean;
}

/** A fall in context larger than this share of the request before marks a compaction. */
const COMPACTION_DROP = 0.4;
/** Fewer model requests with usage than this draw no curve. */
const MIN_REQUESTS = 3;

/**
 * The context each model request of one session sent to its main model, in order. Only one
 * session's requests form a curve: a subagent's start from a context of their own. Requests to
 * another model, such as a small model's side requests, carry a context of their own too.
 */
export function contextCurve(events: readonly ConversationEvent[]): ContextCurve | undefined {
  const sent = (e: ConversationEvent) => (e.inputTokens ?? 0) + (e.cacheReadTokens ?? 0) + (e.cacheWriteTokens ?? 0);
  const requests = events.filter((e) => e.kind !== "session" && sent(e) > 0);
  const byModel = new Map<string | undefined, number>();
  for (const e of requests) byModel.set(e.model, (byModel.get(e.model) ?? 0) + 1);
  const model = [...byModel].sort((a, b) => b[1] - a[1])[0]?.[0];
  const points: ContextPoint[] = [];
  for (const e of requests) {
    if (e.model !== model) continue;
    const tokens = sent(e);
    const previous = points[points.length - 1]?.tokens;
    points.push({ tokens, cacheRead: e.cacheReadTokens ?? 0, isCompacted: previous !== undefined && tokens < previous * (1 - COMPACTION_DROP) });
  }
  if (points.length < MIN_REQUESTS) return undefined;
  return {
    model,
    points,
    peak: Math.max(...points.map((p) => p.tokens)),
    compactions: points.filter((p) => p.isCompacted).length,
    hasCache: points.some((p) => p.cacheRead > 0),
  };
}

// ---------- Tool transitions ----------

/** Tools the matrix names; the rest fold into "Other". */
const TOOLS_NAMED = 8;
export const OTHER_TOOL = "Other";

/** A tool as the matrix names it: a failed call apart from a call that returned. */
export function toolLabel(call: Pick<ToolCall, "name" | "isFailed">): string {
  return call.isFailed ? `${call.name} ✗` : call.name;
}

export interface Transitions {
  /** The matrix's tools, most called first, "Other" last when it holds any. */
  tools: string[];
  /** How often the tool of each row was followed by the tool of each column. */
  counts: number[][];
  max: number;
  total: number;
  /** The most common transition after a failed call, else the most common of all. */
  finding: { from: string; to: string; count: number; isAfterFailure: boolean };
}

/**
 * How often each tool call was followed by each other, within each session: a subagent's calls
 * follow one another, not the calls around the `Task` call that started it.
 */
export function toolTransitions(sessions: readonly ConversationSession[]): Transitions | undefined {
  const pairs = new Map<string, Map<string, number>>();
  const calls = new Map<string, number>();
  for (const session of sessions) {
    const labels = toolCallsOf(session.events).map(toolLabel);
    labels.forEach((label, i) => {
      calls.set(label, (calls.get(label) ?? 0) + 1);
      if (i === 0) return;
      const from = labels[i - 1];
      let row = pairs.get(from);
      if (!row) pairs.set(from, (row = new Map()));
      row.set(label, (row.get(label) ?? 0) + 1);
    });
  }
  if (pairs.size === 0) return undefined;

  let finding: Transitions["finding"] | undefined;
  for (const [from, row] of pairs) {
    for (const [to, count] of row) {
      const isAfterFailure = from.endsWith(" ✗");
      const better = !finding || (isAfterFailure && !finding.isAfterFailure) || (isAfterFailure === finding.isAfterFailure && count > finding.count);
      if (better) finding = { from, to, count, isAfterFailure };
    }
  }

  const ranked = [...calls].sort((a, b) => b[1] - a[1] || a[0].localeCompare(b[0])).map(([label]) => label);
  const named = new Set(ranked.length > TOOLS_NAMED + 1 ? ranked.slice(0, TOOLS_NAMED) : ranked);
  const tools = ranked.filter((t) => named.has(t));
  if (named.size < ranked.length) tools.push(OTHER_TOOL);
  const index = new Map(tools.map((t, i) => [t, i]));
  const at = (label: string) => index.get(named.has(label) ? label : OTHER_TOOL)!;
  const counts = tools.map(() => tools.map(() => 0));
  let total = 0;
  for (const [from, row] of pairs) {
    for (const [to, count] of row) {
      counts[at(from)][at(to)] += count;
      total += count;
    }
  }
  return { tools, counts, max: Math.max(...counts.flat()), total, finding: finding! };
}

// ---------- Files touched ----------

/** Tools whose path is a file they read. */
const READS = new Set(["Read", "NotebookRead", "read_file", "read_many_files", "view"]);
/** Tools whose path is where they searched: a file or a directory. */
const SEARCHES = new Set(["Grep", "Glob", "LS", "grep", "glob", "list_directory", "search_file_content"]);
/** Tools whose path is a file they changed. */
const EDITS = new Set(["Edit", "MultiEdit", "Write", "NotebookEdit", "write_file", "replace", "edit_file", "create_file"]);

export interface FileTouches {
  /** The file's name within its directory. */
  name: string;
  path: string;
  reads: number;
  searches: number;
  edits: number;
}

export interface DirectoryTouches {
  /** The directory, from the deepest directory every touched path shares. */
  directory: string;
  edits: number;
  files: FileTouches[];
}

export interface FilesTouched {
  /** The directory every path shares, left out of the directories' names. */
  root: string;
  directories: DirectoryTouches[];
  /** Files read or edited; a search's path may be a directory. */
  opened: number;
  edited: number;
  hasSearches: boolean;
}

/**
 * The files the session's tool calls named, by directory: how often each was read, searched and
 * edited, the most edited first.
 */
export function filesTouched(sessions: readonly ConversationSession[]): FilesTouched | undefined {
  const byPath = new Map<string, FileTouches>();
  for (const session of sessions) {
    for (const call of toolCallsOf(session.events)) {
      const kind = READS.has(call.name) ? "reads" : SEARCHES.has(call.name) ? "searches" : EDITS.has(call.name) ? "edits" : undefined;
      if (!kind || !call.filePath) continue;
      const path = call.filePath.replace(/\/+$/, "");
      let file = byPath.get(path);
      if (!file) byPath.set(path, (file = { name: "", path, reads: 0, searches: 0, edits: 0 }));
      file[kind] += 1;
    }
  }
  if (byPath.size === 0) return undefined;

  // A search's path is often the repository itself, which would leave every path whole.
  const opened = [...byPath.values()].filter((f) => f.reads + f.edits > 0);
  const root = sharedDirectory((opened.length ? opened : [...byPath.values()]).map((f) => f.path));
  const startsUnder = (path: string) => path === root || path.startsWith(`${root}/`);
  const byDirectory = new Map<string, DirectoryTouches>();
  for (const file of byPath.values()) {
    const relative = root && startsUnder(file.path) ? file.path.slice(root.length).replace(/^\//, "") : file.path;
    const cut = relative.lastIndexOf("/");
    const directory = cut < 0 ? "" : relative.slice(0, cut);
    file.name = cut < 0 ? relative || file.path : relative.slice(cut + 1);
    let group = byDirectory.get(directory);
    if (!group) byDirectory.set(directory, (group = { directory, edits: 0, files: [] }));
    group.files.push(file);
    group.edits += file.edits;
  }
  const byUse = (a: FileTouches, b: FileTouches) => b.edits - a.edits || b.reads - a.reads || b.searches - a.searches || a.name.localeCompare(b.name);
  const directories = [...byDirectory.values()];
  for (const group of directories) group.files.sort(byUse);
  directories.sort((a, b) => b.edits - a.edits || byUse(a.files[0], b.files[0]) || a.directory.localeCompare(b.directory));
  const files = [...byPath.values()];
  return {
    root,
    directories,
    opened: opened.length,
    edited: files.filter((f) => f.edits > 0).length,
    hasSearches: files.some((f) => f.searches > 0),
  };
}

/** The deepest directory that holds every path, with no trailing slash; empty when none does. */
function sharedDirectory(paths: readonly string[]): string {
  const parts = paths.map((p) => p.split("/").slice(0, -1));
  const shared: string[] = [];
  for (let i = 0; parts.every((p) => i < p.length && p[i] === parts[0][i]); i++) shared.push(parts[0][i]);
  return shared.join("/");
}
