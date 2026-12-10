import { api } from "../spiral/session.ts";
import { useLoad, type Loaded } from "./load.ts";
import { projectApi } from "./projects.ts";
import type { Selection } from "./selection.ts";

/** The Exposure page's tables, in the order its tiles show them. */
export const VIEWS = ["sensitive", "files", "risky", "commands", "mcp"] as const;
export type ViewId = (typeof VIEWS)[number];

export type CommandClass = "destructive" | "egress";

/** Who stands behind a row of the Exposure page: its tool calls, and the sessions, people and
 * agents that made them in the range. */
export interface Reach {
  calls: number;
  sessions: number;
  people: number;
  agents: string[];
  lastSeen: number;
}

/** A path tools named, with how often they read, searched and edited it. */
export interface PathRow extends Reach {
  repo: string | null;
  path: string;
  /** The sensitive-path pattern it matches, by name, in the sensitive view. */
  matched: string | null;
  reads: number;
  searches: number;
  edits: number;
}

/** A risky-command pattern commands matched, with a few of them. */
export interface RiskyRow extends Reach {
  flag: string;
  class: CommandClass | null;
  examples: string[];
}

/** The program shell commands started. */
export interface ProgramRow extends Reach {
  program: string;
}

export interface McpRow extends Reach {
  /** Null when the agent keeps the server back. */
  server: string | null;
  /** Null when the agent keeps the tool back. */
  tool: string | null;
}

export interface ViewRows {
  sensitive: PathRow;
  files: PathRow;
  risky: RiskyRow;
  commands: ProgramRow;
  mcp: McpRow;
}

/** What `/exposure` answers: the patterns, the range's tool calls behind each view (null when the
 * Project's table cannot tell yet), and from when the command and MCP columns were found. */
export interface ExposureTotals {
  patterns: {
    paths: { name: string; pattern: string }[];
    template: string;
    commands: { name: string; class: CommandClass; pattern: string }[];
  };
  calls: Record<ViewId, number | null>;
  commands: Recorded & {
    /** The range's shell calls that carry no command, when there are any. */
    unrecorded: { calls: number; lastSeen: number | null } | null;
  };
  mcp: Recorded;
}

/** Columns that ingest fills from a tool call, which rows stored before them lack. */
export interface Recorded {
  /** False when the Project's table has not gained the columns yet. */
  isAvailable: boolean;
  /** The earliest call in the range whose columns are filled, in ms. */
  recordedFrom: number | null;
}

/** What `/exposure/{view}` answers: the view's most used rows, and how many there are. */
export interface ExposureView<V extends ViewId> {
  isAvailable: boolean;
  isTruncated: boolean;
  total: number;
  rows: ViewRows[V][];
}

/** The range's tool calls behind each view. */
export function useExposureTotals(selection: Selection) {
  const url = projectApi(`/exposure?${selection.query}`);
  return useLoad(url, () => api<ExposureTotals>(url), { keepPrevious: true });
}

/** One view's most used rows among those that contain `q`. Another range or search keeps the
 * view's last rows on screen until it arrives; another view waits for its own. */
export function useExposureView<V extends ViewId>(selection: Selection, view: V, q: string): Loaded<ExposureView<V>> {
  const query = new URLSearchParams(selection.query);
  if (q) query.set("q", q);
  const url = projectApi(`/exposure/${view}?${query}`);
  const loaded = useLoad(url, () => api<ExposureView<V>>(url).then((got) => ({ ...got, view })), { keepPrevious: true });
  return loaded.status === "ready" && loaded.value.view !== view ? { status: "loading" } : loaded;
}
