import { Page, PagePanel } from "@spiraldb/appkit";
import { Card, DescriptionItem, DescriptionList, Metric, SearchField } from "@spiraldb/react/controls";
import { useEffect, useRef, useState, type ReactNode } from "react";
import { useSearchParams } from "react-router-dom";

import { EventsUnavailable, LoadState, ReadTime, SelectionBar, TruncatedNote, staleClass } from "../components/Dashboard.tsx";
import { ListSkeleton, TableSkeleton, TilesSkeleton, type SkeletonColumn } from "../components/Skeletons.tsx";
import { callsUrl, loadCalls, type CallFilter } from "../data/calls.ts";
import {
  VIEWS,
  useExposureTotals,
  useExposureView,
  type CommandClass,
  type ExposureTotals,
  type McpRow,
  type PathRow,
  type ProgramRow,
  type Reach,
  type RiskyRow,
  type ViewId,
  type ViewRows,
} from "../data/exposure.ts";
import { useLoad, type Loaded } from "../data/load.ts";
import { useSelection, type Selection } from "../data/selection.ts";
import { agentName, ago, compact, count, repoName } from "../format.ts";
import { CallRow } from "./UsagePage.tsx";

/** A row the reader opened: what it is called, its figures, and the calls behind it. */
interface Picked {
  title: string;
  reach: Reach;
  filter: CallFilter;
}

/** What each view is called, what its rows are, and what its total counts. */
const VIEW_SPECS: Record<ViewId, { label: string; rows: [string, string]; what: string }> = {
  sensitive: { label: "Sensitive files", rows: ["sensitive path", "sensitive paths"], what: "tool calls that named a sensitive path" },
  files: { label: "Files", rows: ["path", "paths"], what: "tool calls that named a path" },
  risky: { label: "Risky commands", rows: ["pattern", "patterns"], what: "shell commands that matched a destructive or network pattern" },
  commands: { label: "Commands", rows: ["program", "programs"], what: "shell commands" },
  mcp: { label: "MCP servers", rows: ["MCP tool", "MCP tools"], what: "MCP calls" },
};

const CLASS_LABELS: Record<CommandClass, string> = { destructive: "Destructive", egress: "Network" };

/** How long the search box waits for typing to stop before it reads. */
const SEARCH_AFTER_MS = 300;

const plural = (n: number, [one, many]: [string, string]) => `${compact(n)} ${n === 1 ? one : many}`;

const when = (at: number) =>
  new Date(at).toLocaleString([], { month: "short", day: "numeric", hour: "2-digit", minute: "2-digit", hour12: false });

/** What the agents' tools touched across the team in the range: a total per view, each the
 * selector of one table of its most used rows, each row opening the newest tool calls behind it. */
export function ExposurePage() {
  const selection = useSelection();
  const [params, setParams] = useSearchParams();
  const view: ViewId = VIEWS.find((v) => v === params.get("view")) ?? VIEWS[0];
  const q = params.get("q") ?? "";
  const totals = useExposureTotals(selection);
  const loaded = useExposureView(selection, view, q);
  const [picked, setPicked] = useState<{ key: string; row: Picked }>();
  const pickKey = `${view}/${q}/${selection.query}`;
  const pickedRow = picked?.key === pickKey ? picked.row : undefined;
  const set = (name: "view" | "q", value: string | undefined) =>
    setParams(
      (prev) => {
        const next = new URLSearchParams(prev);
        if (value) next.set(name, value);
        else next.delete(name);
        if (name === "view") next.delete("q");
        return next;
      },
      { replace: true },
    );
  if (totals.status === "error" && totals.httpStatus === 404 && loaded.status === "error" && loaded.httpStatus === 404) {
    return <EventsUnavailable title="Exposure" onRetry={selection.refresh} />;
  }
  const page = loaded.status === "ready" ? loaded.value : undefined;
  const agents = [...new Set((page?.rows ?? []).flatMap((r) => r.agents))].sort();
  return (
    <Page
      layout="workspace"
      title="Exposure"
      description="The files, shell commands and MCP servers your agents' tools reached in the range. Each total counts tool calls; each table shows the most used rows, by sessions then calls."
      panel={
        pickedRow && (
          <PagePanel title={pickedRow.title} onClose={() => setPicked(undefined)}>
            <CallsPanel row={pickedRow} selection={selection} />
          </PagePanel>
        )
      }
    >
      <SelectionBar selection={selection} agents={agents}>
        <ReadTime reads={[totals, loaded]} />
      </SelectionBar>
      <LoadState loaded={totals} what="the totals" />
      {totals.status === "loading" ? (
        <TilesSkeleton count={VIEWS.length} />
      ) : (
        totals.status === "ready" && <Tiles totals={totals.value} view={view} onSelect={(v) => set("view", v === VIEWS[0] ? undefined : v)} />
      )}
      <ViewCard
        key={view}
        view={view}
        q={q}
        onSearch={(value) => set("q", value || undefined)}
        loaded={loaded}
        totals={totals.status === "ready" ? totals.value : undefined}
        onPick={(row) => setPicked({ key: pickKey, row })}
      />
    </Page>
  );
}

function Tiles({ totals, view, onSelect }: { totals: ExposureTotals; view: ViewId; onSelect: (view: ViewId) => void }) {
  return (
    <div className="at-metrics" role="group" aria-label="Views">
      {VIEWS.map((v) => {
        const calls = totals.calls[v];
        return (
          <Metric
            key={v}
            className="at-tile"
            label={VIEW_SPECS[v].label}
            value={calls === null ? "—" : compact(calls)}
            unit={calls === null ? undefined : calls === 1 ? "call" : "calls"}
            title={calls === null ? "Not recorded for this Project yet" : `${count(calls)} ${VIEW_SPECS[v].what}`}
            role="button"
            tabIndex={0}
            aria-pressed={v === view}
            onClick={() => onSelect(v)}
            onKeyDown={(e) => {
              if (e.key !== "Enter" && e.key !== " ") return;
              e.preventDefault();
              onSelect(v);
            }}
          />
        );
      })}
    </div>
  );
}

/** A search box that reads once typing stops. */
function Search({ q, label, onSearch }: { q: string; label: string; onSearch: (value: string) => void }) {
  const [value, setValue] = useState(q);
  const search = useRef(onSearch);
  search.current = onSearch;
  useEffect(() => setValue(q), [q]);
  useEffect(() => {
    if (value.trim() === q) return;
    const timer = setTimeout(() => search.current(value.trim()), SEARCH_AFTER_MS);
    return () => clearTimeout(timer);
  }, [value, q]);
  return <SearchField label={label} value={value} onValueChange={setValue} />;
}

const SEARCH_LABELS: Record<ViewId, string> = {
  sensitive: "Search paths",
  files: "Search paths",
  risky: "Search commands",
  commands: "Search programs",
  mcp: "Search servers and tools",
};

/** The selected view's table: its most used rows, how many there are, and why it may hold fewer. */
function ViewCard<V extends ViewId>({ view, q, onSearch, loaded, totals, onPick }: {
  view: V;
  q: string;
  onSearch: (value: string) => void;
  loaded: Loaded<{ isAvailable: boolean; isTruncated: boolean; total: number; rows: ViewRows[V][] }>;
  totals: ExposureTotals | undefined;
  onPick: (row: Picked) => void;
}) {
  const spec = VIEW_SPECS[view];
  const page = loaded.status === "ready" ? loaded.value : undefined;
  const title = !page
    ? spec.label
    : page.total === 0
      ? q
        ? `No ${spec.rows[1]} contain “${q}”`
        : `No ${spec.rows[1]} in this range`
      : page.rows.length < page.total
        ? `${compact(page.rows.length)} of ${plural(page.total, spec.rows)}, by sessions`
        : `${plural(page.total, spec.rows)}, by sessions`;
  return (
    <Card className="at-exposure-card" title={title} actions={<Search q={q} label={SEARCH_LABELS[view]} onSearch={onSearch} />}>
      <LoadState loaded={loaded} what={spec.label.toLowerCase()} />
      {loaded.status === "loading" && <TableSkeleton columns={SKELETONS[view]} rows={10} />}
      {page && (
        <div className={staleClass(loaded)}>
          {page.isTruncated && <TruncatedNote />}
          {!page.isAvailable && (
            <p className="at-note">This Project's events table records {spec.label.toLowerCase()} from its next write on. Tool calls stored before then are not counted here.</p>
          )}
          {page.rows.length > 0 && <Rows view={view} rows={page.rows} onPick={onPick} />}
          <Notes view={view} totals={totals} rows={page.rows} />
        </div>
      )}
    </Card>
  );
}

function Rows<V extends ViewId>({ view, rows, onPick }: { view: V; rows: ViewRows[V][]; onPick: (row: Picked) => void }) {
  switch (view) {
    case "sensitive":
    case "files":
      return <PathTable rows={rows as PathRow[]} isSensitive={view === "sensitive"} onPick={onPick} />;
    case "risky":
      return <RiskyTable rows={rows as RiskyRow[]} onPick={onPick} />;
    case "commands":
      return <ProgramTable rows={rows as ProgramRow[]} onPick={onPick} />;
    default:
      return <McpTable rows={rows as McpRow[]} onPick={onPick} />;
  }
}

const REACH: readonly SkeletonColumn[] = [
  { label: "Calls", isNum: true },
  { label: "Sessions", isNum: true },
  { label: "People", isNum: true },
];

const SKELETONS: Record<ViewId, readonly SkeletonColumn[]> = {
  sensitive: [{ label: "Path", width: "80%" }, { label: "Matched", width: "60%" }, ...REACH],
  files: [{ label: "Path", width: "80%" }, { label: "Reads", isNum: true }, { label: "Searches", isNum: true }, { label: "Edits", isNum: true }, ...REACH.slice(1)],
  risky: [{ label: "Pattern", width: "40%" }, { label: "Matched", width: "40%" }, ...REACH, { label: "Examples", width: "80%" }],
  commands: [{ label: "Program", width: "40%" }, ...REACH, { label: "Agents", width: "60%" }],
  mcp: [{ label: "Server", width: "40%" }, { label: "Tool", width: "50%" }, ...REACH, { label: "Agents", width: "60%" }],
};

/** A row's calls, sessions and people. */
function ReachCells({ reach, withCalls = true }: { reach: Reach; withCalls?: boolean }) {
  return (
    <>
      {withCalls && <td className="is-num">{compact(reach.calls)}</td>}
      <td className="is-num">{compact(reach.sessions)}</td>
      <td className="is-num">{reach.people ? compact(reach.people) : <span className="at-empty">—</span>}</td>
    </>
  );
}

/** A row's name, which opens the calls behind it. */
function Opens({ children, onOpen, className }: { children: ReactNode; onOpen: (() => void) | undefined; className?: string }) {
  if (!onOpen) return <span className={className}>{children}</span>;
  return (
    <button type="button" className={["at-exposure-open", className].filter(Boolean).join(" ")} onClick={onOpen}>
      {children}
    </button>
  );
}

const Count = ({ n }: { n: number }) => (n ? <>{compact(n)}</> : <span className="at-empty">—</span>);

/** `path` from its repository's root when the path names the repository's directory, else whole. */
function shownPath(repo: string | null, path: string): string {
  const name = repo?.replace(/\/+$/, "").replace(/\.git$/, "").split("/").pop();
  if (!name) return path;
  const at = path.indexOf(`/${name}/`);
  return at < 0 ? path : path.slice(at + name.length + 2);
}

function PathTable({ rows, isSensitive, onPick }: { rows: PathRow[]; isSensitive: boolean; onPick: (row: Picked) => void }) {
  const hasRepo = rows.some((r) => r.repo);
  return (
    <table className="at-table at-exposure-table">
      <thead>
        <tr>
          <th>Path</th>
          {hasRepo && <th>Repository</th>}
          {isSensitive && <th>Matched</th>}
          <th className="is-num">Reads</th>
          <th className="is-num">Searches</th>
          <th className="is-num">Edits</th>
          <th className="is-num">Sessions</th>
          <th className="is-num">People</th>
        </tr>
      </thead>
      <tbody>
        {rows.map((p) => (
          <tr key={`${p.repo}\u0000${p.path}`}>
            <td className="at-mono at-exposure-name" title={p.path}>
              <Opens onOpen={() => onPick({ title: p.path, reach: p, filter: { file: p.path } })}>{shownPath(p.repo, p.path)}</Opens>
            </td>
            {hasRepo && <td className="at-muted at-exposure-name">{p.repo ? (repoName(p.repo) ?? p.repo) : ""}</td>}
            {isSensitive && <td className="at-muted">{p.matched}</td>}
            <td className="is-num"><Count n={p.reads} /></td>
            <td className="is-num"><Count n={p.searches} /></td>
            <td className="is-num"><Count n={p.edits} /></td>
            <ReachCells reach={p} withCalls={false} />
          </tr>
        ))}
      </tbody>
    </table>
  );
}

function RiskyTable({ rows, onPick }: { rows: RiskyRow[]; onPick: (row: Picked) => void }) {
  return (
    <table className="at-table at-exposure-table">
      <thead>
        <tr>
          <th>Pattern</th>
          <th>Matched</th>
          <th className="is-num">Calls</th>
          <th className="is-num">Sessions</th>
          <th className="is-num">People</th>
          <th>Examples</th>
        </tr>
      </thead>
      <tbody>
        {rows.map((f) => (
          <tr key={f.flag}>
            <td className="at-mono">
              <Opens onOpen={() => onPick({ title: f.flag, reach: f, filter: { flag: f.flag } })}>{f.flag}</Opens>
            </td>
            <td className="at-muted">
              {f.class === "destructive" && <span className="at-exposure-dot" aria-hidden="true" />}
              {f.class && CLASS_LABELS[f.class]}
            </td>
            <ReachCells reach={f} />
            <td className="at-mono at-exposure-examples">
              {f.examples.map((e) => (
                <div key={e}>{e}</div>
              ))}
            </td>
          </tr>
        ))}
      </tbody>
    </table>
  );
}

function ProgramTable({ rows, onPick }: { rows: ProgramRow[]; onPick: (row: Picked) => void }) {
  return (
    <table className="at-table at-exposure-table">
      <thead>
        <tr>
          <th>Program</th>
          <th className="is-num">Calls</th>
          <th className="is-num">Sessions</th>
          <th className="is-num">People</th>
          <th>Agents</th>
        </tr>
      </thead>
      <tbody>
        {rows.map((p) => (
          <tr key={p.program}>
            <td className="at-mono at-exposure-name">
              <Opens onOpen={() => onPick({ title: p.program, reach: p, filter: { program: p.program } })}>{p.program}</Opens>
            </td>
            <ReachCells reach={p} />
            <td>{p.agents.map(agentName).join(", ")}</td>
          </tr>
        ))}
      </tbody>
    </table>
  );
}

function McpTable({ rows, onPick }: { rows: McpRow[]; onPick: (row: Picked) => void }) {
  const filterOf = (t: McpRow): CallFilter | undefined => {
    if (t.server) return t.tool ? { mcp_server: t.server, mcp_tool: t.tool } : { mcp_server: t.server };
    // Claude Code's calls whose server it keeps back.
    return t.tool ? undefined : { tool: "mcp_tool" };
  };
  return (
    <table className="at-table at-exposure-table">
      <thead>
        <tr>
          <th>Server</th>
          <th>Tool</th>
          <th className="is-num">Calls</th>
          <th className="is-num">Sessions</th>
          <th className="is-num">People</th>
          <th>Agents</th>
          <th className="is-num">Last called</th>
        </tr>
      </thead>
      <tbody>
        {rows.map((t) => {
          const filter = filterOf(t);
          const name = t.tool ?? "Not reported";
          return (
            <tr key={`${t.server}\u0000${t.tool}`}>
              <td className={t.server ? "at-mono at-exposure-name" : "at-muted"}>{t.server ?? "Not reported"}</td>
              <td className={t.tool ? "at-mono at-exposure-name" : "at-muted"}>
                <Opens onOpen={filter && (() => onPick({ title: t.server ? `${t.server} · ${name}` : name, reach: t, filter }))}>{name}</Opens>
              </td>
              <ReachCells reach={t} />
              <td>{t.agents.map(agentName).join(", ")}</td>
              <td className="is-num">{ago(t.lastSeen, Date.now())}</td>
            </tr>
          );
        })}
      </tbody>
    </table>
  );
}

/** What a view counts, what agents report, and from when the newer columns were found. */
function Notes({ view, totals, rows }: { view: ViewId; totals: ExposureTotals | undefined; rows: ViewRows[ViewId][] }) {
  const notes: ReactNode[] = [];
  if (view === "sensitive" || view === "files") {
    notes.push(
      "Claude Code reports the paths its file tools read, search and edit when tool details are on (OTEL_LOG_TOOL_DETAILS=1), and Gemini CLI always does. Codex reads and edits through shell commands and patches, so its files show only under Commands.",
    );
  }
  if (view === "sensitive" && totals) {
    notes.push(`A path is sensitive when it matches one of: ${totals.patterns.paths.map((p) => p.name).join(", ")}. Templates such as .env.example or secrets.sample.yaml are not.`);
  }
  if ((view === "risky" || view === "commands") && totals) {
    const { unrecorded, recordedFrom } = totals.commands;
    notes.push("Claude Code reports its Bash commands when tool details are on; Codex and Gemini CLI always report theirs.");
    if (view === "risky") {
      notes.push(`A command matches the first pattern it contains anywhere, destructive patterns first: ${totals.patterns.commands.map((p) => p.name).join(", ")}.`);
    }
    if (unrecorded) {
      const calls = plural(unrecorded.calls, ["shell call", "shell calls"]);
      notes.push(
        recordedFrom === null
          ? `${calls} in this range carry no command: they were stored before commands were recorded, or the agent kept its tool input back.`
          : unrecorded.lastSeen !== null && unrecorded.lastSeen < recordedFrom
            ? `${calls} in this range carry no command, all from before commands were first recorded here, at ${when(recordedFrom)}.`
            : `${calls} in this range carry no command: the agent kept its tool input back, or they were stored before commands were first recorded here, at ${when(recordedFrom)}.`,
      );
    }
  }
  if (view === "mcp") {
    notes.push("Claude Code names an MCP call's server and tool only when tool details are on; Codex and Gemini CLI always name the server.");
    if (totals && rows.some((r) => (r as McpRow).server === null)) {
      const from = totals.mcp.recordedFrom;
      notes.push(
        from === null
          ? "Calls stored before servers were recorded also show without a server."
          : `Calls stored before servers were first recorded here, at ${when(from)}, also show without a server.`,
      );
    }
  }
  return (
    <>
      {notes.map((note, i) => (
        <p key={i} className="at-note">
          {note}
        </p>
      ))}
    </>
  );
}

/** The side panel of a row: its figures, and the newest tool calls behind it, each linked to its
 * session. */
function CallsPanel({ row, selection }: { row: Picked; selection: Selection }) {
  const url = callsUrl(selection.query, "tool", row.filter);
  const loaded = useLoad(url, () => loadCalls(url));
  const { reach } = row;
  return (
    <div className="at-rows-panel">
      <DescriptionList>
        <DescriptionItem term="Calls">{count(reach.calls)}</DescriptionItem>
        <DescriptionItem term="Sessions">{count(reach.sessions)}</DescriptionItem>
        <DescriptionItem term="People">{reach.people ? count(reach.people) : "Not reported"}</DescriptionItem>
        <DescriptionItem term="Agents">{reach.agents.map(agentName).join(", ")}</DescriptionItem>
        <DescriptionItem term="Last called">{ago(reach.lastSeen, Date.now())}</DescriptionItem>
      </DescriptionList>
      <h3 className="at-panel-heading">Newest tool calls</h3>
      <LoadState loaded={loaded} what="tool calls" />
      {loaded.status === "loading" && <ListSkeleton rows={8} />}
      {loaded.status === "ready" &&
        (loaded.value.length === 0 ? (
          <p className="at-note">None in this range.</p>
        ) : (
          <>
            <ul className="at-list at-calls">
              {loaded.value.map((call, i) => (
                <li key={`${call.sessionId}-${call.observedAt}-${i}`}>
                  <CallRow call={call} />
                </li>
              ))}
            </ul>
            <p className="at-note">The {compact(loaded.value.length)} newest in the range.</p>
          </>
        ))}
    </div>
  );
}
