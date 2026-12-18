import { Icon, Page } from "@spiraldb/appkit";
import { BucketView, plotColumn, type BucketSeries, type NumberUnit } from "@spiraldb/react/charts";
import { Button, Callout, Card, EmptyState, IconButton, NativeSelect } from "@spiraldb/react/controls";
import type { ReactNode } from "react";
import { Link } from "react-router-dom";

import type { NamedSeries } from "../data/activity.ts";
import type { Loaded } from "../data/load.ts";
import { projectPath, useOpenProject, useProjects } from "../data/projects.ts";
import { PRESETS, type PresetId, type useSelection } from "../data/selection.ts";
import { agentName, personName, repoName } from "../format.ts";

type SelectionControls = ReturnType<typeof useSelection>;

/** A missing table and a table the viewer cannot read both return 404. */
export function EventsUnavailable({ title, onRetry }: { title: string; onRetry: () => void }) {
  const { current, projects } = useProjects();
  const openProject = useOpenProject();
  const demo = projects.find((p) => p.isDemo);
  return (
    <Page layout="workspace" title={title}>
      <Callout tone="info" title={current?.isDemo ? "Sample data is unavailable" : "Agents cannot read events for this Project"}>
        {!current?.isDemo && <p>The Project needs setup or you lack read access to its events table.</p>}
        <div className="at-toolbar">
          {!current?.isDemo && <Button variant="primary" asChild><Link to={projectPath("/setup")}>Set up agents</Link></Button>}
          {!current?.isDemo && demo && <Button onClick={() => openProject(demo.id, "/sessions")}>View sample data</Button>}
          <Button onClick={onRetry}>Try again</Button>
        </div>
      </Callout>
    </Page>
  );
}

/** The values a filter offers: those in the range, and the one picked even when it has none. */
function offer(values: readonly string[], picked: string | undefined): readonly string[] {
  return picked && !values.includes(picked) ? [picked, ...values] : values;
}

/**
 * The range, agent, person and repository a page reads, and a way to read it again. `agents`,
 * `people` and `repos` are the ones to offer; the one picked is always offered. A filter with
 * nothing to offer is not drawn.
 */
export function SelectionBar({ selection, agents, people = [], repos = [], children }: {
  selection: SelectionControls;
  agents: readonly string[];
  people?: readonly string[];
  repos?: readonly string[];
  children?: ReactNode;
}) {
  const offered = offer(agents, selection.agent);
  const offeredPeople = offer(people, selection.user);
  const offeredRepos = offer(repos, selection.repo);
  return (
    <div className="at-toolbar at-selection">
      <NativeSelect
        aria-label="Time range"
        className="at-select"
        value={selection.preset ?? "custom"}
        onChange={(e) => e.target.value !== "custom" && selection.setPreset(e.target.value as PresetId)}
      >
        {PRESETS.map((p) => (
          <option key={p.id} value={p.id}>{p.label}</option>
        ))}
        {selection.preset === undefined && (
          <option value="custom">{selection.recentSample ? "Latest sample" : rangeLabel(selection.range.fromMs, selection.range.toMs)}</option>
        )}
      </NativeSelect>
      {selection.recentSample && <span className="at-note">{rangeLabel(selection.range.fromMs, selection.range.toMs)}</span>}
      <NativeSelect aria-label="Agent" className="at-select" value={selection.agent ?? ""} onChange={(e) => selection.setAgent(e.target.value || undefined)}>
        <option value="">All agents</option>
        {offered.map((agent) => (
          <option key={agent} value={agent}>{agentName(agent)}</option>
        ))}
      </NativeSelect>
      {offeredPeople.length > 0 && (
        <NativeSelect aria-label="Person" className="at-select" value={selection.user ?? ""} onChange={(e) => selection.setUser(e.target.value || undefined)}>
          <option value="">Everyone</option>
          {offeredPeople.map((user) => (
            <option key={user} value={user}>{personName(user)}</option>
          ))}
        </NativeSelect>
      )}
      {offeredRepos.length > 0 && (
        <NativeSelect aria-label="Repository" className="at-select" value={selection.repo ?? ""} onChange={(e) => selection.setRepo(e.target.value || undefined)}>
          <option value="">All repositories</option>
          {offeredRepos.map((repo) => (
            <option key={repo} value={repo}>{repoName(repo)}</option>
          ))}
        </NativeSelect>
      )}
      {children}
      <IconButton size="sm" label="Read again" icon={<Icon name="refresh" size={14} />} onClick={selection.refresh} />
    </div>
  );
}

function rangeLabel(fromMs: number, toMs: number): string {
  const format = (ms: number) => new Date(ms).toLocaleString([], { month: "short", day: "numeric", hour: "2-digit", minute: "2-digit", hour12: false });
  return `${format(fromMs)} – ${format(toMs)}`;
}

/** How long the reads that draw a page took, for the reader to see what a page costs: shown once
 * every one has its current answer, as the longest, since a new range starts them together. */
export function ReadTime({ reads }: { reads: (Loaded<unknown> | undefined)[] }) {
  let ms = 0;
  for (const read of reads) {
    if (!read) continue;
    if (read.status !== "ready" || read.isStale) return null;
    ms = Math.max(ms, read.ms);
  }
  return <span className="at-note at-read-time">Read in {(ms / 1000).toFixed(1)} s</span>;
}

/** A failed read, where its content would be. A read under way shows its skeleton instead
 * (`Skeletons.tsx`), and a ready one its content. */
export function LoadState({ loaded, what }: { loaded: Loaded<unknown>; what: string }) {
  if (loaded.status !== "error") return null;
  return <p className="at-error">Cannot read {what}: {loaded.error}</p>;
}

/** Whether a page shows the previous read's content while the next one runs, dimmed. */
export const staleClass = (loaded: Loaded<unknown>) => (loaded.status === "ready" && loaded.isStale ? "at-stale" : undefined);

/** An empty range: nothing to draw, and what to try. */
export function EmptyRange({ what }: { what: string }) {
  return <EmptyState compact title={`No ${what} in this range`} description="Pick a longer range, or another agent, person or repository." />;
}

/** A chart's key: each series by its name, color and total, and opens it when it can be opened. */
export interface ChartLegend {
  /** The series' name as the reader sees it. */
  label: (name: string) => string;
  /** How a series' total reads. */
  format: (value: number) => string;
  /** Opens a series; undefined for a series that names no one thing, such as Other. */
  onPick: (name: string) => (() => void) | undefined;
  /** The series open now. */
  picked?: string;
}

/**
 * A chart of one measure per bucket: its name, the range's total beside it, and one bar or line
 * per series. With a `legend`, the chart draws its key below the plot, and each entry and each
 * of the series' marks opens it.
 */
export function ChartCard({ title, figure, actions, buckets, series, stacked = false, mark = "bar", unit = "number", note, legend, className }: {
  title: string;
  figure?: ReactNode;
  /** Controls in the card's header, after the figure. */
  actions?: ReactNode;
  buckets: readonly number[];
  series: readonly NamedSeries[];
  stacked?: boolean;
  mark?: "bar" | "line";
  unit?: NumberUnit;
  note?: ReactNode;
  legend?: ChartLegend;
  className?: string;
}) {
  // The chart labels each start as UTC; local clock readings label the reader's own clock.
  const x = plotColumn(buckets.map((at) => at - new Date(at).getTimezoneOffset() * 60_000))!;
  const drawn: BucketSeries[] = series.map((s) => ({ id: s.name, name: legend?.label(s.name) ?? s.name, x, value: plotColumn(s.values)!, color: s.color, unit }));
  const isEmpty = series.every((s) => s.total === 0);
  const header = (figure !== undefined || actions) && (
    <>
      {figure !== undefined && <span className="at-chart-figure">{figure}</span>}
      {actions}
    </>
  );
  return (
    <Card className={["at-chart", className].filter(Boolean).join(" ")} title={title} actions={header || undefined}>
      {isEmpty ? (
        <p className="at-chart-empty">{note ?? "None in this range."}</p>
      ) : (
        <>
          <div className="at-chart-plot">
            <BucketView
              label={title}
              series={drawn}
              scale="time"
              mark={mark}
              stacked={stacked}
              legend={!legend && series.length > 1}
              onSelectBucket={legend && ((name) => legend.onPick(name)?.())}
            />
          </div>
          {legend && <Legend series={series} legend={legend} />}
        </>
      )}
    </Card>
  );
}

function Legend({ series, legend }: { series: readonly NamedSeries[]; legend: ChartLegend }) {
  return (
    <ul className="at-legend" aria-label="Series">
      {series.map((s) => {
        const open = legend.onPick(s.name);
        const body = (
          <>
            <span className="at-swatch" style={{ background: s.color }} aria-hidden="true" />
            <span className="at-legend-name">{legend.label(s.name)}</span>
            <span className="at-legend-total">{legend.format(s.total)}</span>
          </>
        );
        return (
          <li key={s.name}>
            {open ? (
              <button type="button" aria-pressed={legend.picked === s.name} onClick={open}>{body}</button>
            ) : (
              <span>{body}</span>
            )}
          </li>
        );
      })}
    </ul>
  );
}

/** Shown when the range had more groups than one read keeps apart. */
export function TruncatedNote() {
  return <p className="at-note">This range holds more groups than one read keeps apart, so the smallest are left out. Pick a shorter range for exact figures.</p>;
}
