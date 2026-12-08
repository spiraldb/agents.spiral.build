import { Icon } from "@spiraldb/appkit";
import { BucketView, plotColumn, type BucketSeries, type NumberUnit } from "@spiraldb/react/charts";
import { Card, EmptyState, IconButton, NativeSelect, Spinner } from "@spiraldb/react/controls";
import type { ReactNode } from "react";

import type { NamedSeries } from "../data/activity.ts";
import type { Loaded } from "../data/load.ts";
import { PRESETS, type PresetId, type useSelection } from "../data/selection.ts";
import { agentName } from "../format.ts";

type SelectionControls = ReturnType<typeof useSelection>;

/**
 * The range and agent a page reads, and a way to read it again. `agents` are the ones to offer;
 * the one picked is always offered.
 */
export function SelectionBar({ selection, agents, children }: {
  selection: SelectionControls;
  agents: readonly string[];
  children?: ReactNode;
}) {
  const offered = selection.agent && !agents.includes(selection.agent) ? [selection.agent, ...agents] : agents;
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
        {selection.preset === undefined && <option value="custom">{rangeLabel(selection.range.fromMs, selection.range.toMs)}</option>}
      </NativeSelect>
      <NativeSelect aria-label="Agent" className="at-select" value={selection.agent ?? ""} onChange={(e) => selection.setAgent(e.target.value || undefined)}>
        <option value="">All agents</option>
        {offered.map((agent) => (
          <option key={agent} value={agent}>{agentName(agent)}</option>
        ))}
      </NativeSelect>
      {children}
      <IconButton size="sm" label="Read again" icon={<Icon name="refresh" size={14} />} onClick={selection.refresh} />
    </div>
  );
}

function rangeLabel(fromMs: number, toMs: number): string {
  const format = (ms: number) => new Date(ms).toLocaleString([], { month: "short", day: "numeric", hour: "2-digit", minute: "2-digit", hour12: false });
  return `${format(fromMs)} – ${format(toMs)}`;
}

/** How long a read took, for the reader to see what a page costs. */
export function ReadTime({ loaded }: { loaded: Loaded<unknown> }) {
  if (loaded.status !== "ready") return null;
  return <span className="at-note at-read-time">Read in {(loaded.ms / 1000).toFixed(1)} s</span>;
}

/** What a page shows while its read runs or after it failed; nothing once it is ready. */
export function LoadState({ loaded, what }: { loaded: Loaded<unknown>; what: string }) {
  if (loaded.status === "loading") {
    return (
      <p className="at-note at-loading">
        <Spinner size="sm" />
        Reading {what} from Spiral…
      </p>
    );
  }
  if (loaded.status === "error") return <p className="at-error">Cannot read {what}: {loaded.error}</p>;
  return null;
}

/** An empty range: nothing to draw, and what to try. */
export function EmptyRange({ what }: { what: string }) {
  return <EmptyState compact title={`No ${what} in this range`} description="Pick a longer range, or another agent." />;
}

/**
 * A chart of one measure per bucket: its name, the range's total beside it, and one bar or line
 * per series.
 */
export function ChartCard({ title, figure, buckets, series, stacked = false, mark = "bar", unit = "number", note }: {
  title: string;
  figure?: ReactNode;
  buckets: readonly number[];
  series: readonly NamedSeries[];
  stacked?: boolean;
  mark?: "bar" | "line";
  unit?: NumberUnit;
  note?: ReactNode;
}) {
  // The chart labels each start as UTC; local clock readings label the reader's own clock.
  const x = plotColumn(buckets.map((at) => at - new Date(at).getTimezoneOffset() * 60_000))!;
  const drawn: BucketSeries[] = series.map((s) => ({ id: s.name, name: s.name, x, value: plotColumn(s.values)!, color: s.color, unit }));
  const isEmpty = series.every((s) => s.total === 0);
  return (
    <Card className="at-chart" title={title} actions={figure !== undefined ? <span className="at-chart-figure">{figure}</span> : undefined}>
      {isEmpty ? <p className="at-chart-empty">{note ?? "None in this range."}</p> : <BucketView label={title} series={drawn} scale="time" mark={mark} stacked={stacked} legend={series.length > 1} />}
    </Card>
  );
}
