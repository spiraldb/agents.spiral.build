import { Skeleton } from "@spiraldb/react/controls";
import { useCallback, useMemo, useState, type CSSProperties } from "react";
import { useNavigate } from "react-router-dom";

import { fleetRows, timeSpent, type Fleet, type FleetRow, type Segment, type SegmentKind } from "../data/fleet.ts";
import type { Loaded } from "../data/load.ts";
import { useNow } from "../data/now.ts";
import type { TimeRange } from "../data/selection.ts";
import { agentName, ago, compact, harnessKey } from "../format.ts";
import { conversationPath, type ConversationLinkState } from "./ConversationTable.tsx";
import { LoadState, staleClass } from "./Dashboard.tsx";

const TICK_SPACE_PX = 88;
const DAY_MS = 86_400_000;
const TICK_STEPS_MS = [10, 30, 60, 300, 600, 900, 1_800, 3_600, 7_200, 10_800, 21_600, 43_200, 86_400].map((s) => s * 1_000);
/** The track's width in the drawing's own units; segments narrower than one unit draw as one. */
const TRACK_UNITS = 1_000;

/**
 * The range's most recently active sessions on one time axis ending at the range's end, each drawn
 * by what it was doing: waiting on a model, running a tool, or waiting on its developer (human wait). A row opens
 * its conversation.
 */
export function FleetTimeline({ selection, search, loaded }: {
  selection: { range: TimeRange };
  /** The list's query, which a conversation's page links back to. */
  search: string;
  /** The selection's fleet, as `useFleet` reads it. */
  loaded: Loaded<Fleet>;
}) {
  const fleet = loaded.status === "ready" ? loaded.value : undefined;
  const shown = useMemo(() => (fleet ? fleetRows(fleet) : undefined), [fleet]);
  const navigate = useNavigate();
  const now = useNow(5_000);
  const [trackWidth, setTrackWidth] = useState(0);
  const measure = useCallback((track: HTMLSpanElement | null) => {
    if (!track) return;
    const observer = new ResizeObserver(([entry]) => setTrackWidth(entry.contentRect.width));
    observer.observe(track);
    return () => observer.disconnect();
  }, []);
  if (loaded.status === "error") return <LoadState loaded={loaded} what="the fleet's activity" />;
  if (loaded.status === "loading") return <FleetSkeleton />;
  if (!fleet || !shown || shown.rows.length === 0) return null;

  const { fromMs, toMs } = selection.range;
  const width = Math.max(1, toMs - fromMs);
  const count = Math.max(1, Math.min(6, Math.floor(trackWidth / TICK_SPACE_PX)));
  const step = TICK_STEPS_MS.find((s) => width / s <= count) ?? Math.ceil(width / count / DAY_MS) * DAY_MS;
  const ticks: number[] = [];
  for (let t = Math.ceil(fromMs / step) * step; t < toMs; t += step) ticks.push(t);
  if (!ticks.length) ticks.push(fromMs);
  const at = (ms: number) => ((Math.min(Math.max(ms, fromMs), toMs) - fromMs) / width) * TRACK_UNITS;
  const spent = timeSpent(shown.rows, fromMs, toMs);
  const busy = spent.model + spent.tool + spent.waiting;
  const { drawn, notDrawn } = shown;
  const sessions = (n: number) => `${compact(n)} ${n === 1 ? "session" : "sessions"}`;
  const harnesses = [...new Set(shown.rows.map((r) => harnessKey(r.agent)))];
  const firstOf = new Map<string, number>();
  for (const r of shown.rows) firstOf.set(r.rootId, Math.min(firstOf.get(r.rootId) ?? Infinity, r.startedAt));
  const open = (row: FleetRow) => {
    const since = firstOf.get(row.rootId) ?? row.startedAt;
    const title = shown.rows.find((r) => r.rootId === row.rootId && r.isTitled)?.label;
    navigate(conversationPath({ id: row.rootId, firstSeen: since, startedAt: since }), { state: { title, back: search } satisfies ConversationLinkState });
  };

  return (
    <section className={["at-fleet", staleClass(loaded)].filter(Boolean).join(" ")} aria-label="Sessions over time">
      <header className="at-fleet-header">
        <h2 className="at-fleet-title">
          {notDrawn === 0 ? `${sessions(drawn)} active` : `The ${compact(drawn)} most recently active ${drawn === 1 ? "session" : "sessions"}`}
          {busy > 0 && `; ${Math.round((spent.waiting / busy) * 100)}% of their time was human wait`}
        </h2>
        <ul className="at-legend">
          <li><span className="at-legend-key is-model" />Model request</li>
          {harnesses.map((h) => (
            <li key={h} className={`at-harness-${h}`}><span className="at-legend-key is-tool" />{h === "other" ? "Tool" : `${agentName(h === "claude" ? "claude_code" : "codex")} tool`}</li>
          ))}
          <li><span className="at-legend-key is-failed" />Failed tool</li>
          <li><span className="at-legend-key is-waiting" />Human wait</li>
        </ul>
      </header>
      <div className="at-timeline" style={{ "--tl-step": `${(step / width) * 100}%`, "--tl-offset": `${((ticks[0] ?? fromMs) - fromMs) / width * 100}%` } as CSSProperties}>
        <div className="at-tl-axis" aria-hidden="true">
          <span className="at-tl-label" />
          <span className="at-tl-track" ref={measure}>
            {ticks.map((t) => (
              <span key={t} className="at-tl-tick" style={{ left: `${(at(t) / TRACK_UNITS) * 100}%` }}>{tickLabel(t, step)}</span>
            ))}
          </span>
          <span className="at-tl-meta" />
        </div>
        {shown.rows.map((row) => (
          <button
            key={row.sessionId}
            type="button"
            className={`at-tl-row at-fleet-row at-harness-${harnessKey(row.agent)}${row.depth > 0 ? " is-subagent" : ""}`}
            style={{ "--depth": row.depth } as CSSProperties}
            onClick={() => open(row)}
          >
            <span className="at-tl-label" title={row.label}>
              {row.depth > 0 ? <span className="at-subagent-tag">{row.label}</span> : <span className={row.isTitled ? undefined : "at-muted"}>{row.label}</span>}
            </span>
            <span className="at-tl-track">
              <svg className="at-fleet-track" viewBox={`0 0 ${TRACK_UNITS} 10`} preserveAspectRatio="none" aria-hidden="true">
                {runs(row.segments.filter((s) => s.end >= fromMs && s.start <= toMs), at).map((r, i) => (
                  <rect key={i} className={`at-fleet-${r.kind}`} x={r.x} width={r.end - r.x} {...(r.kind === "waiting" ? { y: 4, height: 2 } : { y: 1.5, height: 7 })} />
                ))}
              </svg>
            </span>
            <span className="at-tl-meta">{ago(row.lastAt, now)}</span>
          </button>
        ))}
      </div>
      {(notDrawn === undefined ? fleet.hasMore : notDrawn > 0) && (
        <p className="at-note">
          {notDrawn === undefined ? "More sessions were active in this range." : `${compact(notDrawn)} more ${notDrawn === 1 ? "session was" : "sessions were"} active in this range.`}
        </p>
      )}
      {fleet.isTruncated && <p className="at-note">The range holds more activity than one read returns; its earliest is not drawn.</p>}
    </section>
  );
}

/**
 * A row's segments in track units, by when they start, with each run of one kind that touches or
 * overlaps drawn as one: neighbouring model requests leave no seam between them, and a segment that
 * starts inside another draws over it. A segment is at least one unit wide.
 */
function runs(segments: readonly Segment[], at: (ms: number) => number): { kind: SegmentKind; x: number; end: number }[] {
  const drawn: { kind: SegmentKind; x: number; end: number }[] = [];
  for (const s of [...segments].sort((a, b) => a.start - b.start)) {
    const x = at(s.start);
    const end = Math.max(x + 1, at(s.end));
    const last = drawn[drawn.length - 1];
    if (last?.kind === s.kind && x <= last.end) last.end = Math.max(last.end, end);
    else drawn.push({ kind: s.kind, x, end });
  }
  return drawn;
}

/** Rows the placeholder draws while the fleet is read. */
const SKELETON_ROWS = 8;

/** The timeline while it is read: its title, legend and rows as placeholders. */
function FleetSkeleton() {
  return (
    <section className="at-fleet" aria-busy="true" aria-label="Reading sessions over time">
      <header className="at-fleet-header">
        <Skeleton width="320px" />
      </header>
      <div className="at-timeline" aria-hidden="true">
        {Array.from({ length: SKELETON_ROWS }, (_, i) => (
          <div key={i} className="at-tl-row at-fleet-row">
            <span className="at-tl-label"><Skeleton width={`${55 + ((i * 23) % 40)}%`} /></span>
            <span className="at-tl-track"><Skeleton className="at-fleet-skeleton-bar" style={{ marginLeft: `${(i * 37) % 45}%`, width: `${30 + ((i * 29) % 50)}%` }} /></span>
            <span className="at-tl-meta"><Skeleton width="48px" /></span>
          </div>
        ))}
      </div>
    </section>
  );
}

/** A tick's clock reading, with the day when ticks are a day or more apart. */
function tickLabel(at: number, step: number): string {
  const date = new Date(at);
  if (step >= 86_400_000) return date.toLocaleDateString([], { weekday: "short", day: "numeric" });
  if (step >= 21_600_000 && date.getHours() === 0) return date.toLocaleDateString([], { weekday: "short", day: "numeric" });
  return date.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit", hour12: false });
}
