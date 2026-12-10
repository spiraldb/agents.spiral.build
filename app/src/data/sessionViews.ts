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

// ---------- Session over time ----------

/** A model request on the session's clock. */
export interface Request {
  /** When it began and returned; without a duration it is a point at its return. */
  start: number;
  end: number;
  model?: string;
  input: number;
  output: number;
  cacheRead: number;
  cacheWrite: number;
  /** What the band plots: the context sent, or in tokens mode its input and output. */
  value: number;
  /** Whether the context fell sharply from the request before, as it does when the agent compacts. */
  isCompacted: boolean;
}

/** A tool call on the session's clock, with the call before it in its own session. */
export interface LaneCall extends ToolCall {
  start: number;
  end: number;
  /** The label of the call before it in its session, which the transition into it starts from. */
  previous?: string;
  /** What it was called on: a file path, a command or a pattern, from its input. */
  argument?: string;
}

export interface SessionOverTime {
  /** `context` plots the input each request sent with its cached share; agents that report no
   * cache tokens get `tokens`, each request's input and output, since their input alone is only
   * the new part of the context. */
  mode: "context" | "tokens";
  requests: Request[];
  peak: number;
  compactions: number;
  calls: LaneCall[];
  /** The tools most called, by name, which take the chart palette; the rest are neutral. */
  colored: string[];
}

/** A fall in context larger than this share of the request before marks a compaction. */
const COMPACTION_DROP = 0.4;
/** Tools that take a palette colour; the palette has six. */
const TOOLS_COLORED = 6;

/**
 * A session's model requests and the tool calls of it and its subagents, on one clock. The
 * requests are the top-level session's: a subagent's start from a context of their own, and so do
 * a small model's side requests, so context mode follows the session's main model.
 */
export function sessionOverTime(sessions: readonly ConversationSession[]): SessionOverTime | undefined {
  const top = sessions[0];
  if (!top) return undefined;
  const withUsage = top.events.filter((e) => e.kind !== "session" && (e.inputTokens ?? 0) + (e.outputTokens ?? 0) + (e.cacheReadTokens ?? 0) + (e.cacheWriteTokens ?? 0) > 0);
  const mode = withUsage.some((e) => (e.cacheReadTokens ?? 0) + (e.cacheWriteTokens ?? 0) > 0) ? "context" : "tokens";
  const byModel = new Map<string | undefined, number>();
  for (const e of withUsage) byModel.set(e.model, (byModel.get(e.model) ?? 0) + 1);
  const main = [...byModel].sort((a, b) => b[1] - a[1])[0]?.[0];
  const requests: Request[] = [];
  for (const e of withUsage) {
    if (mode === "context" && e.model !== main) continue;
    const at = e.at ?? e.observedAt;
    const [input, output, cacheRead, cacheWrite] = [e.inputTokens ?? 0, e.outputTokens ?? 0, e.cacheReadTokens ?? 0, e.cacheWriteTokens ?? 0];
    const value = mode === "context" ? input + cacheRead + cacheWrite : input + output;
    const previous = requests[requests.length - 1]?.value;
    requests.push({ start: at - (e.durationMs ?? 0), end: at, model: e.model, input, output, cacheRead, cacheWrite, value, isCompacted: mode === "context" && previous !== undefined && value < previous * (1 - COMPACTION_DROP) });
  }

  const calls: LaneCall[] = [];
  for (const session of sessions) {
    const results = new Map(session.events.filter((e) => e.kind === "tool_result" && e.toolCallId).map((e) => [e.toolCallId!, e]));
    let previous: string | undefined;
    for (const call of toolCallsOf(session.events)) {
      const e = call.event;
      const result = e.kind === "tool_call" && e.toolCallId ? results.get(e.toolCallId) : e;
      const start = e.kind === "tool_call" ? (e.at ?? e.observedAt) : (e.at ?? e.observedAt) - (e.durationMs ?? 0);
      const end = result ? (result.at ?? result.observedAt) : start;
      calls.push({ ...call, start, end: Math.max(start, end), previous, argument: keyArgument(e.toolInput ?? result?.toolInput) ?? call.filePath });
      previous = toolLabel(call);
    }
  }
  calls.sort((a, b) => a.start - b.start);
  if (requests.length === 0 && calls.length === 0) return undefined;

  const uses = new Map<string, number>();
  for (const c of calls) uses.set(c.name, (uses.get(c.name) ?? 0) + 1);
  const colored = [...uses].sort((a, b) => b[1] - a[1] || a[0].localeCompare(b[0])).slice(0, TOOLS_COLORED).map(([name]) => name);
  return {
    mode,
    requests,
    peak: Math.max(0, ...requests.map((r) => r.value)),
    compactions: requests.filter((r) => r.isCompacted).length,
    calls,
    colored,
  };
}

/** Input keys that name what a tool works on, in the order they are preferred. */
const ARGUMENT_KEYS = ["file_path", "notebook_path", "path", "absolute_path", "command", "cmd", "pattern", "url", "query", "description", "prompt"];

/** What a tool call works on, from its JSON input: a path, a command or a pattern. */
export function keyArgument(input: string | undefined): string | undefined {
  if (!input) return undefined;
  let parsed: unknown;
  try {
    parsed = JSON.parse(input);
  } catch {
    return oneLine(input);
  }
  if (!parsed || typeof parsed !== "object") return oneLine(String(parsed));
  // Some exports wrap the input as `{"content": ...}`.
  const object = (parsed as Record<string, unknown>).content && typeof (parsed as Record<string, unknown>).content === "object" ? ((parsed as Record<string, unknown>).content as Record<string, unknown>) : (parsed as Record<string, unknown>);
  for (const key of ARGUMENT_KEYS) {
    const value = object[key];
    if (typeof value === "string" && value.trim()) return oneLine(value);
    if (Array.isArray(value) && value.length) return oneLine(value.map(String).join(" "));
  }
  return undefined;
}

function oneLine(text: string): string | undefined {
  const line = text.replace(/\s+/g, " ").trim();
  return line || undefined;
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
  /** The matrix's name for a tool label: the label itself, or "Other". */
  fold: (label: string) => string;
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
  const fold = (label: string) => (named.has(label) ? label : OTHER_TOOL);
  return { tools, counts, max: Math.max(...counts.flat()), total, finding: finding!, fold };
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
