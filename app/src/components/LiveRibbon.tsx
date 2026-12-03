import { memo, useEffect, useId, useLayoutEffect, useMemo, useRef, useState, type RefObject } from "react";
import { useNavigate } from "react-router-dom";

import { countThrough, type LiveEvent, type Session } from "../data/liveStore.ts";
import { duration, harnessKey, type HarnessKey } from "../format.ts";
import { sessionTitle } from "../sessionTitle.ts";
import { useWidth } from "./useWidth.ts";
import { Fact, Facts } from "./Facts.tsx";

const MAX_LANES = 14;
const LANE = 30;
const AXIS = 24;
const SWATCH = 8;
/** The tool-call count is right-aligned this far left of the plot. */
const COUNT_GAP = 20;
const COUNT_WIDTH = 28;
/** The least space between axis labels. */
const MIN_LABEL_GAP = 64;
/** Spacings the axis labels may take; the window is a whole number of each. */
const LABEL_STEPS_MS = [60_000, 2 * 60_000, 5 * 60_000, 10 * 60_000, 15 * 60_000, 30 * 60_000];
/** How long a session may go without an event before another session takes its row. */
const QUIET_MS = 60_000;

/** A subagent's run as a bar under its parent's lane, from its first event to its last known one. */
type Band = { id: string; from: number; to: number; label: string };
/**
 * A session's events in the ribbon's reach, in time order, including rows the playhead has not
 * reached, and those of the subagents it started, which share its lane.
 */
type Group = { events: LiveEvent[]; subagents: Map<string, LiveEvent[]>; bands: Band[] };
/** A session active in the window, with its newest event the playhead has reached, its own or a subagent's. */
type Lane = { session: Session; group: Group; lastAt: number; tools: number };
/** The rows subagent bars take under a lane's baseline; more overlapping runs share them. */
const BAND_TRACKS = 2;
/** Turns the ribbon does not mark: a tool's result follows its call's tick, and progress rows
    stream a running command's output. They still keep a session's lane active. */
/** Events a lane draws no tick for: tool results, which their call already marks, and bookkeeping. */
const UNMARKED_KINDS = new Set(["tool_result", "other"]);

/**
 * The sessions in each row, top first, given the rows before and the active lanes, most recently
 * active first. A session keeps its row while it works; once it has been quiet for QUIET_MS, the
 * most recently active session not shown takes the row. Rows then hold still, and a session that
 * starts appears in the next row to free up, rather than every lane trading places whenever a
 * session reports an event.
 */
function nextRows(previous: readonly string[], lanes: readonly Lane[], now: number): string[] {
  const active = new Map(lanes.map((lane) => [lane.session.id, lane]));
  const kept = previous.map((id) => {
    const lane = active.get(id);
    return lane && now - lane.lastAt < QUIET_MS ? id : undefined;
  });
  const shown = new Set(kept);
  const waiting = lanes.filter((lane) => !shown.has(lane.session.id)).map((lane) => lane.session.id);
  const rows = kept.map((id) => id ?? waiting.shift()).filter((id) => id !== undefined);
  while (rows.length < MAX_LANES && waiting.length > 0) rows.push(waiting.shift()!);
  return rows;
}

/** The label column narrows on a phone so the plot keeps most of the width. */
function labelColumn(width: number): { isWide: boolean; width: number; chars: number } {
  return width < 600 ? { isWide: false, width: 176, chars: 13 } : { isWide: true, width: 248, chars: 25 };
}

/**
 * Each lane is a session active in the `windowMs` before `now`, the playhead; events drift left as
 * it moves. Rows a fold brought that the playhead has not reached wait right of the plot, and
 * emerge at its edge as it reaches them.
 *
 * Ticks are placed once, against a fixed origin, and re-rendered only when a fold brings rows;
 * `clock`, the playhead read each frame, moves them by translating each lane's tick group
 * (useDrift). The ribbon holds thousands of ticks, and placing them all again each second stalls
 * the page.
 */
export function LiveRibbon({ events, byId, now, clock, windowMs, span, nowLabel, onOpen }: {
  events: LiveEvent[];
  byId: ReadonlyMap<string, Session>;
  now: number;
  clock: () => number;
  windowMs: number;
  /** The window in words, after "the past": "15 minutes", "hour". */
  span: string;
  /** The axis label at the playhead. */
  nowLabel: string;
  /** Opens a session beside the ribbon; without it, a click goes to the session's page. */
  onOpen?: (sessionId: string) => void;
}) {
  const navigate = useNavigate();
  const box = useRef<HTMLDivElement>(null);
  const svg = useRef<SVGSVGElement>(null);
  const width = useWidth(box);
  const uid = useId().replace(/[^\w-]/g, "");
  const [origin] = useState(() => Date.now());
  const from = now - windowMs;
  const minute = Math.floor(now / 60_000);

  // Once a fold, or once a minute to drop events the window has left, not once a second.
  const groups = useMemo(() => {
    const cutoff = (minute - 1) * 60_000 - windowMs;
    const result = new Map<string, Group>();
    for (const e of events) {
      if (e.at < cutoff) continue;
      const parentId = byId.get(e.sessionId)?.parentId;
      const id = parentId ?? e.sessionId;
      let group = result.get(id);
      if (!group) result.set(id, (group = { events: [], subagents: new Map(), bands: [] }));
      if (!parentId) group.events.push(e);
      else if (group.subagents.has(e.sessionId)) group.subagents.get(e.sessionId)!.push(e);
      else group.subagents.set(e.sessionId, [e]);
    }
    for (const group of result.values()) {
      for (const [id, run] of group.subagents) {
        const subagent = byId.get(id);
        const label = subagent ? `${subagent.agentType ?? "Subagent"}: ${sessionTitle(subagent)}` : "Subagent";
        group.bands.push({ id, from: run[0].at, to: run[run.length - 1].at, label });
      }
    }
    return result;
  }, [events, minute, windowMs, byId]);

  const lanes = useMemo(() => {
    const result: Lane[] = [];
    for (const [id, group] of groups) {
      const session = byId.get(id);
      if (!session) continue;
      let lastAt = Number.NEGATIVE_INFINITY;
      let tools = 0;
      for (const run of [group.events, ...group.subagents.values()]) {
        const shown = countThrough(run, now);
        if (shown > 0) lastAt = Math.max(lastAt, run[shown - 1].at);
        tools += toolCalls(run, from, shown);
      }
      if (lastAt < from) continue;
      result.push({ session, group, lastAt, tools });
    }
    return result.sort((a, b) => b.lastAt - a.lastAt);
  }, [groups, byId, from, now]);

  const rowsBefore = useRef<string[]>([]);
  const rowIds = useMemo(() => nextRows(rowsBefore.current, lanes, now), [lanes, now]);
  useEffect(() => {
    rowsBefore.current = rowIds;
  }, [rowIds]);

  const rows = new Map(rowIds.map((id, row) => [id, row]));
  const shown = lanes.filter((lane) => rows.has(lane.session.id));
  // Lanes keep one DOM order and take their rows by transform: moving their nodes would restart
  // their fade-in and skip the glide.
  const placed = shown.sort((a, b) => (a.session.id < b.session.id ? -1 : 1));
  const label = labelColumn(width);
  const plot = Math.max(0, width - label.width - 16);
  const pxPerMs = plot / windowMs;
  const height = AXIS + Math.max(1, shown.length) * LANE + 6;
  const fits = (step: number) => windowMs % step === 0 && step * pxPerMs >= MIN_LABEL_GAP;
  const step = LABEL_STEPS_MS.find(fits) ?? windowMs;
  // Time before the playhead at each label, left to right.
  const ticks = Array.from({ length: windowMs / step + 1 }, (_, i) => windowMs - i * step);
  useDrift(svg, { origin, pxPerMs, left: label.width, now, clock, windowMs });

  return (
    <div className="at-ribbon" ref={box}>
      {width > 0 && (
        <svg ref={svg} width={width} height={height} role="img" aria-label={`${lanes.length} sessions active in the past ${span}`}>
          <defs>
            {/* Titles are cut by character count; the clip catches wide scripts that still reach the count. */}
            <clipPath id={`${uid}-labels`}>
              <rect x={0} y={0} width={label.width - COUNT_GAP - COUNT_WIDTH} height={LANE} />
            </clipPath>
            <clipPath id={`${uid}-plot`}>
              <rect x={label.width - 4} y={0} width={plot + 8} height={LANE} />
            </clipPath>
          </defs>
          {label.isWide && <text className="at-ribbon-axis at-ribbon-head" x={16} y={14}>Session</text>}
          <text className="at-ribbon-axis at-ribbon-head" x={label.width - COUNT_GAP} y={14} textAnchor="end">Tool calls</text>
          {ticks.map((before) => {
            const gx = label.width + plot - before * pxPerMs;
            return (
              <g key={before}>
                <line className="at-ribbon-grid" x1={gx} x2={gx} y1={AXIS - 4} y2={height} />
                <text className="at-ribbon-axis" x={gx} y={14} textAnchor={before === 0 ? "end" : before === windowMs ? "start" : "middle"}>
                  {before === 0 ? nowLabel : duration(before)}
                </text>
              </g>
            );
          })}
          {placed.map(({ session, group, tools }) => (
            <g
              key={session.id}
              className={`at-ribbon-lane at-harness-${harnessKey(session.harness)}`}
              style={{ transform: `translateY(${AXIS + (rows.get(session.id) ?? 0) * LANE}px)` }}
              onClick={() => (onOpen ? onOpen(session.id) : navigate(`/sessions/${encodeURIComponent(session.id)}`))}
            >
              <rect className="at-ribbon-hit" x={0} y={0} width={width} height={LANE} />
              <line className="at-ribbon-baseline" x1={label.width} x2={label.width + plot} y1={LANE / 2} y2={LANE / 2} />
              <rect className="at-ribbon-swatch" x={16} y={LANE / 2 - SWATCH / 2} width={SWATCH} height={SWATCH} rx={2} />
              <text className="at-ribbon-label" x={16 + SWATCH + 8} y={LANE / 2 + 4} clipPath={`url(#${uid}-labels)`}>
                {truncate(sessionTitle(session), label.chars)}
              </text>
              <text className="at-ribbon-count" x={label.width - COUNT_GAP} y={LANE / 2 + 4} textAnchor="end">
                {tools}
              </text>
              <g clipPath={`url(#${uid}-plot)`}>
                <LaneTicks events={group.events} bands={group.bands} origin={origin} pxPerMs={pxPerMs} />
              </g>
            </g>
          ))}
          <line className="at-ribbon-now" x1={label.width + plot} x2={label.width + plot} y1={AXIS - 4} y2={height} />
        </svg>
      )}
      {lanes.length === 0 && <p className="at-ribbon-note">No session reported an event in the range.</p>}
      {lanes.length > MAX_LANES && (
        <Facts className="at-ribbon-note">
          <Fact label="Sessions not shown">{lanes.length - MAX_LANES}</Fact>
        </Facts>
      )}
    </div>
  );
}

/**
 * A lane's ticks, and bars for its subagents' runs, at their distance from `origin`; useDrift
 * moves the group to the window. A bar reaches the run's last known event: the plot's clip hides
 * what the playhead has not reached, so it grows as the ticks emerge.
 */
const LaneTicks = memo(function LaneTicks({ events, bands, origin, pxPerMs }: {
  events: LiveEvent[];
  bands: Band[];
  origin: number;
  pxPerMs: number;
}) {
  const tracks = trackBands(bands);
  return (
    <g className="at-ribbon-drift">
      {bands.map((band, i) => (
        <rect
          key={band.id}
          className="at-subagent-band"
          x={(band.from - origin) * pxPerMs}
          y={LANE / 2 + 10 + tracks[i] * 3}
          width={Math.max(2, (band.to - band.from) * pxPerMs)}
          height={2}
          rx={1}
        >
          <title>{band.label}</title>
        </rect>
      ))}
      {events.map((e) =>
        UNMARKED_KINDS.has(e.kind) ? null : (
          <Tick key={String(e.rowId)} event={e} x={(e.at - origin) * pxPerMs} mid={LANE / 2} />
        ),
      )}
    </g>
  );
});

/** The track each band takes: the first whose last band has ended, else they take turns. */
function trackBands(bands: readonly Band[]): number[] {
  const ends: number[] = [];
  return bands.map((band, i) => {
    const free = ends.findIndex((end) => end < band.from);
    const track = free >= 0 ? free : ends.length < BAND_TRACKS ? ends.length : i % BAND_TRACKS;
    ends[track] = Math.max(ends[track] ?? Number.NEGATIVE_INFINITY, band.to);
    return track;
  });
}

/**
 * Translates every lane's tick group so the window's left edge, `windowMs` before the playhead,
 * sits at `left`. Each frame it reads `clock`; when the reader prefers less motion it uses `now`,
 * so the ticks step once a second.
 */
function useDrift(
  svg: RefObject<SVGSVGElement | null>,
  place: { origin: number; pxPerMs: number; left: number; now: number; clock: () => number; windowMs: number },
) {
  const placed = useRef(place);
  const reduced = useRef(false);
  const apply = () => {
    const { origin, pxPerMs, left, now, clock, windowMs } = placed.current;
    const windowStart = (reduced.current ? now : clock()) - windowMs;
    const shift = `translateX(${(left + (origin - windowStart) * pxPerMs).toFixed(2)}px)`;
    for (const group of svg.current?.querySelectorAll<SVGGElement>(".at-ribbon-drift") ?? []) group.style.transform = shift;
  };
  // Before paint, so lanes a render adds never show untranslated.
  useLayoutEffect(() => {
    placed.current = place;
    apply();
  });
  useEffect(() => {
    reduced.current = window.matchMedia("(prefers-reduced-motion: reduce)").matches;
    if (reduced.current) return;
    let frame = requestAnimationFrame(function step() {
      apply();
      frame = requestAnimationFrame(step);
    });
    return () => cancelAnimationFrame(frame);
    // `apply` reads the latest placement from the ref.
  }, []);
}

/** Tool calls among the first `shown` of `events` at or after `from`. */
function toolCalls(events: LiveEvent[], from: number, shown: number): number {
  let count = 0;
  for (let i = 0; i < shown; i++) if (events[i].kind === "tool_call" && events[i].at >= from) count++;
  return count;
}

/** What the ribbon's colors and marks stand for, drawn with the same classes as the ribbon. */
export function RibbonLegend({ kinds }: { kinds: ReadonlySet<HarnessKey> }) {
  const harnesses = (
    [
      ["claude", "Claude Code"],
      ["codex", "Codex"],
      ["other", "Other agents"],
    ] as const
  ).filter(([kind]) => kinds.has(kind));
  return (
    <ul className="at-legend" aria-label="Legend">
      {harnesses.map(([kind, name]) => (
        <li key={kind} className={`at-harness-${kind}`}>
          <svg width={SWATCH} height={SWATCH} aria-hidden="true">
            <rect className="at-ribbon-swatch" width={SWATCH} height={SWATCH} rx={2} />
          </svg>
          {name}
        </li>
      ))}
      <li className="at-harness-other">
        <svg width={4} height={16} aria-hidden="true"><rect className="at-tick-tool" x={1} y={0} width={2} height={16} /></svg>
        Tool call
      </li>
      <li className="at-harness-other">
        <svg width={4} height={16} aria-hidden="true"><rect className="at-tick-turn" x={1} y={4} width={2} height={8} /></svg>
        Model turn
      </li>
      <li>
        <svg width={8} height={16} aria-hidden="true"><circle className="at-tick-prompt" cx={4} cy={8} r={3.5} /></svg>
        Prompt
      </li>
      <li>
        <svg width={2} height={16} aria-hidden="true"><rect className="at-tick-other" x={0.5} y={6.5} width={1} height={3} /></svg>
        Harness event
      </li>
      <li className="at-harness-other">
        <svg width={14} height={16} aria-hidden="true"><rect className="at-subagent-band" x={0} y={7} width={14} height={2} rx={1} /></svg>
        Subagent run
      </li>
      <li>
        <svg width={4} height={16} aria-hidden="true"><rect className="at-tick-end" x={0.5} y={0} width={3} height={16} rx={1} /></svg>
        Session end
      </li>
    </ul>
  );
}

function Tick({ event, x, mid }: { event: LiveEvent; x: number; mid: number }) {
  if (event.kind === "session") return <rect className="at-tick-end" x={x - 1.5} y={mid - 10} width={3} height={20} rx={1} />;
  if (event.kind === "tool_call") return <rect className="at-tick-tool" x={x - 1} y={mid - 8} width={2} height={16} />;
  if (event.kind === "prompt") return <circle className="at-tick-prompt" cx={x} cy={mid} r={3.5} />;
  if (event.kind === "response") return <rect className="at-tick-turn" x={x - 1} y={mid - 4} width={2} height={8} />;
  return <rect className="at-tick-other" x={x - 0.5} y={mid - 1.5} width={1} height={3} />;
}

function truncate(s: string, n: number): string {
  const line = s.replace(/\s+/g, " ").trim();
  return line.length > n ? `${line.slice(0, n - 1)}…` : line;
}
