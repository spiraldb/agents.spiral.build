import { useId, useMemo, useRef } from "react";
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

type Lane = { session: Session; events: LiveEvent[]; tools: number };

/** The label column narrows on a phone so the plot keeps most of the width. */
function labelColumn(width: number): { isWide: boolean; width: number; chars: number } {
  return width < 600 ? { isWide: false, width: 176, chars: 13 } : { isWide: true, width: 248, chars: 25 };
}

/** Each lane is a session active in the last ten minutes; events drift left as time passes. */
export function LiveRibbon({ events, byId, now }: { events: LiveEvent[]; byId: ReadonlyMap<string, Session>; now: number }) {
  const navigate = useNavigate();
  const box = useRef<HTMLDivElement>(null);
  const width = useWidth(box);
  const clipId = `ribbon-labels-${useId().replace(/[^\w-]/g, "")}`;
  const from = now - WINDOW_MS;

  const lanes = useMemo(() => {
    const grouped = new Map<string, LiveEvent[]>();
    for (const e of events) {
      if (e.at < from) continue;
      const list = grouped.get(e.sessionId);
      if (list) list.push(e);
      else grouped.set(e.sessionId, [e]);
    }
    const result: Lane[] = [];
    for (const [id, list] of grouped) {
      const session = byId.get(id);
      if (session) result.push({ session, events: list, tools: list.filter((e) => e.type === "TOOL").length });
    }
    // Most recent activity first, so the busiest edge of the stream stays on top.
    return result.sort((a, b) => b.events[b.events.length - 1].at - a.events[a.events.length - 1].at);
  }, [events, byId, from]);

  const shown = lanes.slice(0, MAX_LANES);
  const label = labelColumn(width);
  const plot = Math.max(0, width - label.width - 16);
  const x = (at: number) => label.width + ((at - from) / WINDOW_MS) * plot;
  const height = AXIS + Math.max(1, shown.length) * LANE + 6;
  const ticks = plot < 240 ? [0, 5, 10] : Array.from({ length: 11 }, (_, i) => i);

  return (
    <div className="at-ribbon" ref={box}>
      {width > 0 && (
        <svg width={width} height={height} role="img" aria-label={`${lanes.length} sessions active in the last ten minutes`}>
          <defs>
            {/* Titles are cut by character count; the clip catches wide scripts that still reach the count. */}
            <clipPath id={clipId}>
              <rect x={0} y={0} width={label.width - COUNT_GAP - COUNT_WIDTH} height={height} />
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
          {shown.map((lane, row) => {
            const y = AXIS + row * LANE;
            const mid = y + LANE / 2;
            const kind = harnessKey(lane.session.harness);
            return (
              <g key={lane.session.id} className={`at-ribbon-lane at-harness-${kind}`} onClick={() => navigate(`/sessions/${encodeURIComponent(lane.session.id)}`)}>
                <rect className="at-ribbon-hit" x={0} y={y} width={width} height={LANE} />
                <line className="at-ribbon-baseline" x1={label.width} x2={label.width + plot} y1={mid} y2={mid} />
                <rect className="at-ribbon-swatch" x={16} y={mid - SWATCH / 2} width={SWATCH} height={SWATCH} rx={2} />
                <text className="at-ribbon-label" x={16 + SWATCH + 8} y={mid + 4} clipPath={`url(#${clipId})`}>
                  {truncate(sessionTitle(lane.session), label.chars)}
                </text>
                <text className="at-ribbon-count" x={label.width - COUNT_GAP} y={mid + 4} textAnchor="end">
                  {lane.tools}
                </text>
                {lane.events.map((e) => (
                  <Tick key={String(e.rowId)} event={e} x={x(e.at)} mid={mid} />
                ))}
              </g>
            );
          })}
          <line className="at-ribbon-now" x1={label.width + plot} x2={label.width + plot} y1={AXIS - 4} y2={height} />
        </svg>
      )}
      {lanes.length === 0 && <p className="at-ribbon-note">No session has reported an event in the last ten minutes.</p>}
      {lanes.length > MAX_LANES && <p className="at-ribbon-note">{lanes.length - MAX_LANES} more sessions reported events in the last ten minutes</p>}
    </div>
  );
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
