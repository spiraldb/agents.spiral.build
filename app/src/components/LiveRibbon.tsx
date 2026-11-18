import { memo, useEffect, useId, useLayoutEffect, useMemo, useRef, useState, type RefObject } from "react";
import { useNavigate } from "react-router-dom";

import type { LiveEvent, Session } from "../data/liveStore.ts";
import { harnessKey } from "../format.ts";
import { sessionTitle } from "../sessionTitle.ts";
import { useWidth } from "./useWidth.ts";

const WINDOW_MS = 10 * 60_000;
const MAX_LANES = 14;
const LANE = 30;
const AXIS = 24;
const SWATCH = 8;
/** The tool-call count is right-aligned this far left of the plot. */
const COUNT_GAP = 20;
const COUNT_WIDTH = 28;
/** The least space between axis labels. */
const MIN_LABEL_GAP = 64;

/** A session's events in the ribbon's reach, in time order. */
type Group = { events: LiveEvent[]; lastAt: number };
type Lane = { session: Session; group: Group };

/** The label column narrows on a phone so the plot keeps most of the width. */
function labelColumn(width: number): { isWide: boolean; width: number; chars: number } {
  return width < 600 ? { isWide: false, width: 176, chars: 13 } : { isWide: true, width: 248, chars: 25 };
}

/**
 * Each lane is a session active in the last ten minutes; events drift left as time passes.
 *
 * Ticks are placed once, against a fixed origin, and re-rendered only when a fold brings rows; the
 * clock moves them by translating each lane's tick group, every frame (useDrift). The ribbon holds
 * thousands of ticks, and placing them all again each second stalls the page.
 */
export function LiveRibbon({ events, byId, now }: { events: LiveEvent[]; byId: ReadonlyMap<string, Session>; now: number }) {
  const navigate = useNavigate();
  const box = useRef<HTMLDivElement>(null);
  const svg = useRef<SVGSVGElement>(null);
  const width = useWidth(box);
  const uid = useId().replace(/[^\w-]/g, "");
  const [origin] = useState(() => Date.now());
  const from = now - WINDOW_MS;
  const minute = Math.floor(now / 60_000);

  // Once a fold, or once a minute to drop events the window has left, not once a second.
  const groups = useMemo(() => {
    const cutoff = (minute - 11) * 60_000;
    const result = new Map<string, Group>();
    for (const e of events) {
      if (e.at < cutoff) continue;
      const group = result.get(e.sessionId);
      if (group) {
        group.events.push(e);
        group.lastAt = Math.max(group.lastAt, e.at);
      } else result.set(e.sessionId, { events: [e], lastAt: e.at });
    }
    return result;
  }, [events, minute]);

  const lanes = useMemo(() => {
    const result: Lane[] = [];
    for (const [id, group] of groups) {
      const session = byId.get(id);
      if (session && group.lastAt >= from) result.push({ session, group });
    }
    // Most recent activity first, so the busiest edge of the stream stays on top.
    return result.sort((a, b) => b.group.lastAt - a.group.lastAt);
  }, [groups, byId, from]);

  const shown = lanes.slice(0, MAX_LANES);
  // Lanes keep one DOM order and take their rows by transform: a fold that reorders them then
  // glides them, where moving their nodes would jump them and restart every tick's fade-in.
  const rows = new Map(shown.map((lane, row) => [lane.session.id, row]));
  const placed = [...shown].sort((a, b) => (a.session.id < b.session.id ? -1 : 1));
  const label = labelColumn(width);
  const plot = Math.max(0, width - label.width - 16);
  const pxPerMs = plot / WINDOW_MS;
  const height = AXIS + Math.max(1, shown.length) * LANE + 6;
  const everyMinutes = [1, 2, 5].find((m) => (plot * m) / 10 >= MIN_LABEL_GAP) ?? 10;
  const ticks = Array.from({ length: 10 / everyMinutes + 1 }, (_, i) => i * everyMinutes);
  useDrift(svg, { origin, pxPerMs, left: label.width, now });

  return (
    <div className="at-ribbon" ref={box}>
      {width > 0 && (
        <svg ref={svg} width={width} height={height} role="img" aria-label={`${lanes.length} sessions active in the last ten minutes`}>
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
          {ticks.map((i) => {
            const gx = label.width + (i / 10) * plot;
            return (
              <g key={i}>
                <line className="at-ribbon-grid" x1={gx} x2={gx} y1={AXIS - 4} y2={height} />
                <text className="at-ribbon-axis" x={gx} y={14} textAnchor={i === 10 ? "end" : i === 0 ? "start" : "middle"}>
                  {i === 10 ? "now" : `${10 - i} min`}
                </text>
              </g>
            );
          })}
          {placed.map(({ session, group }) => (
            <g
              key={session.id}
              className={`at-ribbon-lane at-harness-${harnessKey(session.harness)}`}
              style={{ transform: `translateY(${AXIS + (rows.get(session.id) ?? 0) * LANE}px)` }}
              onClick={() => navigate(`/sessions/${encodeURIComponent(session.id)}`)}
            >
              <rect className="at-ribbon-hit" x={0} y={0} width={width} height={LANE} />
              <line className="at-ribbon-baseline" x1={label.width} x2={label.width + plot} y1={LANE / 2} y2={LANE / 2} />
              <rect className="at-ribbon-swatch" x={16} y={LANE / 2 - SWATCH / 2} width={SWATCH} height={SWATCH} rx={2} />
              <text className="at-ribbon-label" x={16 + SWATCH + 8} y={LANE / 2 + 4} clipPath={`url(#${uid}-labels)`}>
                {truncate(sessionTitle(session), label.chars)}
              </text>
              <text className="at-ribbon-count" x={label.width - COUNT_GAP} y={LANE / 2 + 4} textAnchor="end">
                {toolCalls(group.events, from)}
              </text>
              <g clipPath={`url(#${uid}-plot)`}>
                <LaneTicks events={group.events} origin={origin} pxPerMs={pxPerMs} />
              </g>
            </g>
          ))}
          <line className="at-ribbon-now" x1={label.width + plot} x2={label.width + plot} y1={AXIS - 4} y2={height} />
        </svg>
      )}
      {lanes.length === 0 && <p className="at-ribbon-note">No session has reported an event in the last ten minutes.</p>}
      {lanes.length > MAX_LANES && <p className="at-ribbon-note">{lanes.length - MAX_LANES} more sessions reported events in the last ten minutes</p>}
    </div>
  );
}

/** A lane's ticks at their distance from `origin`; useDrift moves the group to the window. */
const LaneTicks = memo(function LaneTicks({ events, origin, pxPerMs }: { events: LiveEvent[]; origin: number; pxPerMs: number }) {
  return (
    <g className="at-ribbon-drift">
      {events.map((e) => (
        <Tick key={String(e.rowId)} event={e} x={(e.at - origin) * pxPerMs} mid={LANE / 2} />
      ))}
    </g>
  );
});

/**
 * Translates every lane's tick group so the window's left edge, `WINDOW_MS` before the clock, sits
 * at `left`. Each frame it reads the clock; when the reader prefers less motion it uses `now`,
 * so the ticks step once a second.
 */
function useDrift(svg: RefObject<SVGSVGElement | null>, place: { origin: number; pxPerMs: number; left: number; now: number }) {
  const placed = useRef(place);
  const reduced = useRef(false);
  const apply = () => {
    const { origin, pxPerMs, left, now } = placed.current;
    const windowStart = (reduced.current ? now : Date.now()) - WINDOW_MS;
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

function toolCalls(events: LiveEvent[], from: number): number {
  let count = 0;
  for (const e of events) if (e.type === "TOOL" && e.at >= from) count++;
  return count;
}

/** What the ribbon's colors and marks stand for, drawn with the same classes as the ribbon. */
export function RibbonLegend() {
  const harnesses = [
    ["claude", "Claude Code"],
    ["codex", "Codex"],
    ["other", "Other agents"],
  ] as const;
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
    </ul>
  );
}

function Tick({ event, x, mid }: { event: LiveEvent; x: number; mid: number }) {
  if (event.type === "TOOL") return <rect className="at-tick-tool" x={x - 1} y={mid - 8} width={2} height={16} />;
  if (event.name === "user_prompt") return <circle className="at-tick-prompt" cx={x} cy={mid} r={3.5} />;
  if (event.name === "assistant_response") return <rect className="at-tick-turn" x={x - 1} y={mid - 4} width={2} height={8} />;
  return <rect className="at-tick-other" x={x - 0.5} y={mid - 1.5} width={1} height={3} />;
}

function truncate(s: string, n: number): string {
  const line = s.replace(/\s+/g, " ").trim();
  return line.length > n ? `${line.slice(0, n - 1)}…` : line;
}
