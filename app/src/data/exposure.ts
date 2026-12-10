import { api } from "../spiral/session.ts";
import { useLoad } from "./load.ts";
import { projectApi } from "./projects.ts";
import { useSelection } from "./selection.ts";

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
  /** The sensitive-path pattern it matches, by name. */
  sensitive: string | null;
  reads: number;
  searches: number;
  edits: number;
}

/** The program shell commands started. */
export interface ProgramRow extends Reach {
  program: string;
}

/** A pattern commands matched, with a few of them. */
export interface FlagRow extends Reach {
  flag: string;
  examples: string[];
}

export interface McpRow extends Reach {
  /** Null when the agent keeps the server back. */
  server: string | null;
  /** Null when the agent keeps the tool back. */
  tool: string | null;
}

export type CommandClass = "destructive" | "egress";

/** What `/exposure` answers. */
export interface Exposure {
  patterns: {
    paths: { name: string; pattern: string }[];
    commands: { name: string; class: CommandClass; pattern: string }[];
  };
  files: { isTruncated: boolean; pathCount: number; paths: PathRow[] };
  commands: Recorded & {
    /** The range's shell calls that carry no command, when there are any. */
    unrecorded: { calls: number; lastSeen: number } | null;
    programCount: number;
    programs: ProgramRow[];
    flagged: FlagRow[];
  };
  mcp: Recorded & { tools: McpRow[] };
}

/** A section read from columns that ingest fills from a tool call, which rows stored before them
 * lack. */
export interface Recorded {
  /** False when the Project's table has not gained the section's columns yet. */
  isAvailable: boolean;
  isTruncated: boolean;
  /** The earliest call in the range whose columns are filled, in ms. */
  recordedFrom: number | null;
}

export function exposureUrl(query: URLSearchParams): string {
  return projectApi(`/exposure?${query}`);
}

/** The range's files, commands and MCP tools, as the page's selection picks them. */
export function useExposure() {
  const selection = useSelection();
  const url = exposureUrl(selection.query);
  // Another range re-reads the same rows: keep the last ones on screen until it arrives.
  const loaded = useLoad(url, () => api<Exposure>(url), { keepPrevious: true });
  return { selection, loaded, exposure: loaded.status === "ready" ? loaded.value : undefined };
}

/** The agents behind any row, for the agent picker. */
export function agentsOf(exposure: Exposure | undefined): string[] {
  if (!exposure) return [];
  const rows: Reach[] = [...exposure.files.paths, ...exposure.commands.programs, ...exposure.mcp.tools];
  return [...new Set(rows.flatMap((r) => r.agents))].sort();
}
