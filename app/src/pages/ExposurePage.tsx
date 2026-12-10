import { Page, PagePanel } from "@spiraldb/appkit";
import { Card, DescriptionItem, DescriptionList } from "@spiraldb/react/controls";
import { Fragment, useState, type ReactNode } from "react";

import { EmptyRange, LoadState, ReadTime, SelectionBar, TruncatedNote, staleClass } from "../components/Dashboard.tsx";
import { ListSkeleton, TableSkeleton, type SkeletonColumn } from "../components/Skeletons.tsx";
import { callsUrl, loadCalls, type CallFilter } from "../data/calls.ts";
import { agentsOf, useExposure, type CommandClass, type Exposure, type FlagRow, type McpRow, type PathRow, type ProgramRow, type Reach } from "../data/exposure.ts";
import { useLoad } from "../data/load.ts";
import type { Selection } from "../data/selection.ts";
import { agentName, ago, compact, count, repoName } from "../format.ts";
import { CallRow } from "./UsagePage.tsx";

/** A row the reader opened: what it is called, its figures, and the calls behind it. */
interface Picked {
  title: string;
  reach: Reach;
  filter: CallFilter;
}

const CLASS_LABELS: Record<CommandClass, string> = { destructive: "Destructive", egress: "Network" };

/** What the agents' tools touched across the team in the range: files, shell commands and MCP
 * servers, each row opening the newest tool calls behind it. */
export function ExposurePage() {
  const { selection, loaded, exposure } = useExposure();
  const [picked, setPicked] = useState<{ key: string; row: Picked }>();
  const pickedRow = picked?.key === selection.query.toString() ? picked.row : undefined;
  const pick = (row: Picked) => setPicked({ key: selection.query.toString(), row });
  const isEmpty =
    exposure &&
    exposure.files.paths.length + exposure.commands.programs.length + exposure.mcp.tools.length === 0 &&
    !exposure.commands.unrecorded &&
    exposure.commands.isAvailable &&
    exposure.mcp.isAvailable;
  return (
    <Page
      layout="workspace"
      title="Exposure"
      description="The files, shell commands and MCP servers your agents' tools reached in the range."
      panel={
        pickedRow && (
          <PagePanel title={pickedRow.title} onClose={() => setPicked(undefined)}>
            <CallsPanel row={pickedRow} selection={selection} />
          </PagePanel>
        )
      }
    >
      <SelectionBar selection={selection} agents={agentsOf(exposure)}>
        <ReadTime loaded={loaded} />
      </SelectionBar>
      <LoadState loaded={loaded} what="what the agents touched" />
      {loaded.status === "loading" && (
        <div className="at-exposure">
          {SKELETONS.map(({ title, columns }) => (
            <Card key={title} title={title} aria-busy="true">
              <TableSkeleton columns={columns} rows={6} />
            </Card>
          ))}
        </div>
      )}
      {exposure &&
        (isEmpty ? (
          <EmptyRange what="tool calls that name a file, command or MCP server" />
        ) : (
          <div className={["at-exposure", staleClass(loaded)].filter(Boolean).join(" ")}>
            <FilesCard files={exposure.files} patterns={exposure.patterns.paths} onPick={pick} />
            <CommandsCard commands={exposure.commands} patterns={exposure.patterns.commands} onPick={pick} />
            <McpCard mcp={exposure.mcp} onPick={pick} />
          </div>
        ))}
    </Page>
  );
}

const REACH_COLUMNS: readonly SkeletonColumn[] = [
  { label: "Calls", isNum: true },
  { label: "Sessions", isNum: true },
  { label: "People", isNum: true },
];

const SKELETONS: readonly { title: string; columns: readonly SkeletonColumn[] }[] = [
  { title: "Files", columns: [{ label: "Path", width: "80%" }, { label: "Reads", isNum: true }, { label: "Searches", isNum: true }, { label: "Edits", isNum: true }, ...REACH_COLUMNS.slice(1)] },
  { title: "Commands", columns: [{ label: "Program", width: "40%" }, ...REACH_COLUMNS, { label: "Agents", width: "60%" }] },
  { title: "MCP servers", columns: [{ label: "Tool", width: "50%" }, ...REACH_COLUMNS, { label: "Agents", width: "60%" }] },
];

const plural = (n: number, one: string, many = `${one}s`) => `${compact(n)} ${n === 1 ? one : many}`;

const when = (at: number) =>
  new Date(at).toLocaleString([], { month: "short", day: "numeric", hour: "2-digit", minute: "2-digit", hour12: false });

/** Why a section reads nothing yet: the Project's table has not gained its columns. */
function NotRecorded({ what }: { what: string }) {
  return (
    <p className="at-note">
      This Project's events table records {what} from its next write on. Tool calls stored before then are not counted here.
    </p>
  );
}

/** A row's sessions and people, in the table's trailing columns. */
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

function FilesCard({ files, patterns, onPick }: {
  files: Exposure["files"];
  patterns: Exposure["patterns"]["paths"];
  onPick: (row: Picked) => void;
}) {
  const sensitive = files.paths.filter((p) => p.sensitive);
  const others = files.paths.filter((p) => !p.sensitive);
  const byRepo = new Map<string | null, PathRow[]>();
  for (const p of others) byRepo.set(p.repo, [...(byRepo.get(p.repo) ?? []), p]);
  const title =
    files.pathCount === 0
      ? "No tool named a file in this range"
      : sensitive.length
        ? `Agents opened ${plural(sensitive.length, "sensitive path")} among the ${plural(files.pathCount, "path")} their tools named`
        : `Agents' tools named ${plural(files.pathCount, "path")}, none of them sensitive`;
  const open = (p: PathRow) => () => onPick({ title: p.path, reach: p, filter: { file: p.path } });
  const row = (p: PathRow, isNested: boolean) => (
    <tr key={`${p.repo}\u0000${p.path}`}>
      <td className={`at-mono at-exposure-path${isNested ? " is-nested" : ""}`}>
        <Opens onOpen={open(p)}>{p.path}</Opens>
        {p.sensitive && <span className="at-exposure-flag is-destructive">{p.sensitive}</span>}
      </td>
      <td className="is-num"><Count n={p.reads} /></td>
      <td className="is-num"><Count n={p.searches} /></td>
      <td className="is-num"><Count n={p.edits} /></td>
      <ReachCells reach={p} withCalls={false} />
    </tr>
  );
  return (
    <Card className="at-exposure-card" title={title}>
      {files.isTruncated && <TruncatedNote />}
      {files.pathCount > 0 && (
        <div className="at-exposure-scroll">
          <table className="at-table">
            <thead>
              <tr>
                <th>Path</th>
                <th className="is-num">Reads</th>
                <th className="is-num">Searches</th>
                <th className="is-num">Edits</th>
                <th className="is-num">Sessions</th>
                <th className="is-num">People</th>
              </tr>
            </thead>
            <tbody>
              {sensitive.length > 0 && (
                <>
                  <tr className="at-files-dir"><td colSpan={6}>Sensitive</td></tr>
                  {sensitive.map((p) => row(p, true))}
                </>
              )}
              {[...byRepo].map(([repo, paths]) => (
                <Fragment key={repo ?? ""}>
                  <tr className="at-files-dir"><td colSpan={6}>{repo ? (repoName(repo) ?? repo) : "Repository not reported"}</td></tr>
                  {paths.map((p) => row(p, true))}
                </Fragment>
              ))}
            </tbody>
          </table>
        </div>
      )}
      <p className="at-note">
        {files.paths.length < files.pathCount && `The ${compact(files.paths.length)} most used of ${compact(files.pathCount)} paths. `}
        Claude Code reports the paths its file tools read, search and edit when tool details are on (<code>OTEL_LOG_TOOL_DETAILS=1</code>), and Gemini CLI always does. Codex reads and edits through shell commands and patches, so its files show only under Commands. Agents report the repository only when configured to.
      </p>
      <details className="at-exposure-patterns">
        <summary className="at-note">What counts as sensitive</summary>
        <ul>
          {patterns.map((p) => (
            <li key={p.name}>
              {p.name} <code className="at-muted">{p.pattern}</code>
            </li>
          ))}
        </ul>
      </details>
    </Card>
  );
}

function CommandsCard({ commands, patterns, onPick }: {
  commands: Exposure["commands"];
  patterns: Exposure["patterns"]["commands"];
  onPick: (row: Picked) => void;
}) {
  const classOf = new Map(patterns.map((p) => [p.name, p.class]));
  const flaggedCalls = commands.flagged.reduce((sum, f) => sum + f.calls, 0);
  const { unrecorded, recordedFrom } = commands;
  const title = !commands.isAvailable
    ? "Shell commands are not recorded yet"
    : commands.programCount === 0
      ? unrecorded
        ? "No shell command was recorded in this range"
        : "No agent ran a shell command in this range"
      : flaggedCalls
        ? `${plural(flaggedCalls, "command")} matched a destructive or network pattern, across ${plural(commands.programCount, "program")}`
        : `No command matched a destructive or network pattern, across ${plural(commands.programCount, "program")}`;
  const examples = (row: { examples: string[] }) => (
    <td className="at-mono at-exposure-examples">
      {row.examples.map((e) => (
        <div key={e}>{e}</div>
      ))}
    </td>
  );
  return (
    <Card className="at-exposure-card" title={title}>
      {commands.isTruncated && <TruncatedNote />}
      {!commands.isAvailable && <NotRecorded what="shell commands" />}
      {unrecorded && (
        <p className="at-note">
          {plural(unrecorded.calls, "shell call")} in this range carry no command
          {recordedFrom === null
            ? ": they were stored before commands were recorded, or the agent kept its tool input back."
            : unrecorded.lastSeen < recordedFrom
              ? `, all from before commands were first recorded here, at ${when(recordedFrom)}.`
              : `: the agent kept its tool input back, or they were stored before commands were first recorded here, at ${when(recordedFrom)}.`}
        </p>
      )}
      {commands.flagged.length > 0 && (
        <div className="at-table-scroll">
          <table className="at-table">
            <thead>
              <tr>
                <th>Flagged</th>
                <th className="is-num">Calls</th>
                <th className="is-num">Sessions</th>
                <th className="is-num">People</th>
                <th>Examples</th>
              </tr>
            </thead>
            <tbody>
              {commands.flagged.map((f: FlagRow) => {
                const kind = classOf.get(f.flag);
                return (
                  <tr key={f.flag}>
                    <td>
                      <Opens className="at-mono" onOpen={() => onPick({ title: f.flag, reach: f, filter: { flag: f.flag } })}>{f.flag}</Opens>
                      {kind && <span className={`at-exposure-flag is-${kind}`}>{CLASS_LABELS[kind]}</span>}
                    </td>
                    <ReachCells reach={f} />
                    {examples(f)}
                  </tr>
                );
              })}
            </tbody>
          </table>
        </div>
      )}
      {commands.programs.length > 0 && (
        <div className="at-exposure-scroll">
          <table className="at-table">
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
              {commands.programs.map((p: ProgramRow) => (
                <tr key={p.program}>
                  <td className="at-mono">
                    <Opens onOpen={() => onPick({ title: p.program, reach: p, filter: { program: p.program } })}>{p.program}</Opens>
                  </td>
                  <ReachCells reach={p} />
                  <td>{p.agents.map(agentName).join(", ")}</td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}
      <p className="at-note">
        {commands.programs.length < commands.programCount && `The ${compact(commands.programs.length)} most used of ${compact(commands.programCount)} programs. `}
        Claude Code reports its Bash commands when tool details are on; Codex and Gemini CLI always report theirs. A command is flagged by the first pattern it matches anywhere in it, destructive patterns first.
      </p>
      <details className="at-exposure-patterns">
        <summary className="at-note">What is flagged</summary>
        <ul>
          {patterns.map((p) => (
            <li key={p.name}>
              <span className={`at-exposure-flag is-${p.class}`}>{CLASS_LABELS[p.class]}</span> {p.name}
            </li>
          ))}
        </ul>
      </details>
    </Card>
  );
}

function McpCard({ mcp, onPick }: { mcp: Exposure["mcp"]; onPick: (row: Picked) => void }) {
  const byServer = new Map<string | null, McpRow[]>();
  for (const t of mcp.tools) byServer.set(t.server, [...(byServer.get(t.server) ?? []), t]);
  const named = [...byServer.keys()].filter((s) => s !== null).length;
  const title = !mcp.isAvailable
    ? "MCP calls are not recorded yet"
    : mcp.tools.length === 0
      ? "No agent called an MCP server in this range"
      : named
        ? `Agents called ${plural(mcp.tools.length, "tool")} on ${plural(named, "MCP server")}`
        : `Agents called MCP tools, but reported no server`;
  const filterOf = (t: McpRow): CallFilter | undefined => {
    if (t.server) return t.tool ? { mcp_server: t.server, mcp_tool: t.tool } : { mcp_server: t.server };
    // Claude Code's calls whose server it keeps back.
    return t.tool ? undefined : { tool: "mcp_tool" };
  };
  return (
    <Card className="at-exposure-card" title={title}>
      {mcp.isTruncated && <TruncatedNote />}
      {!mcp.isAvailable && <NotRecorded what="MCP servers and tools" />}
      {mcp.tools.length > 0 && (
        <div className="at-exposure-scroll">
          <table className="at-table">
            <thead>
              <tr>
                <th>Tool</th>
                <th className="is-num">Calls</th>
                <th className="is-num">Sessions</th>
                <th className="is-num">People</th>
                <th>Agents</th>
                <th className="is-num">Last called</th>
              </tr>
            </thead>
            <tbody>
              {[...byServer].map(([server, tools]) => (
                <Fragment key={server ?? ""}>
                  <tr className="at-files-dir"><td colSpan={6}>{server ?? "Server not reported"}</td></tr>
                  {tools.map((t) => {
                    const filter = filterOf(t);
                    const name = t.tool ?? "Tool not reported";
                    return (
                      <tr key={`${server}\u0000${t.tool}`}>
                        <td className="at-mono is-nested">
                          <Opens onOpen={filter && (() => onPick({ title: server ? `${server} · ${name}` : name, reach: t, filter }))}>{name}</Opens>
                        </td>
                        <ReachCells reach={t} />
                        <td>{t.agents.map(agentName).join(", ")}</td>
                        <td className="is-num">{ago(t.lastSeen, Date.now())}</td>
                      </tr>
                    );
                  })}
                </Fragment>
              ))}
            </tbody>
          </table>
        </div>
      )}
      <p className="at-note">
        Claude Code names an MCP call's server and tool only when tool details are on; without them its calls show under Server not reported. Codex and Gemini CLI always name the server.
        {byServer.has(null) &&
          (mcp.recordedFrom === null
            ? " Calls stored before servers were recorded also show under Server not reported."
            : ` Calls stored before servers were first recorded here, at ${when(mcp.recordedFrom)}, also show under Server not reported.`)}
      </p>
    </Card>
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
