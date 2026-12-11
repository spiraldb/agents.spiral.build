import { useLayoutEffect, useMemo, useRef, useState, type PointerEvent, type RefObject } from "react";

import type { LaneCall, Request, SessionOverTime as Series } from "../data/sessionViews.ts";
import { toolLabel } from "../data/sessionViews.ts";
import { compact, duration, modelName, took } from "../format.ts";
import { offset } from "./Transcript.tsx";
import { middleTruncate } from "./transcriptParts.tsx";

/** A transition between two tools, as the matrix names them. */
export interface TransitionRef {
  from: string;
  to: string;
}

/** Where the plot sits in the drawing, in pixels. */
const LEFT = 52;
const RIGHT = 12;
const TOP = 10;
const BAND = 150;
const GAP = 14;
/** The tool lane: rows of calls `BAR` tall, `ROW_GAP` apart, inside `LANE_PAD`. */
const LANE_PAD = 4;
const BAR = 12;
const ROW_GAP = 3;
/** Calls that ran at once take rows of their own, up to this many. */
const MAX_ROWS = 6;
const AXIS = 22;
const TICKS = 7;
const TICK_STEPS_MS = [1, 5, 10, 30, 60, 120, 300, 600, 900, 1_800, 3_600, 7_200, 21_600].map((s) => s * 1_000);
/** How far from a tool call, in pixels, the pointer still picks it. */
const PICK_PX = 4;

/**
 * A session over time: the context its model requests sent (or their tokens, when the agent
 * reports no cache) above a lane of its tool calls, on the clock the Timeline tab uses. A
 * crosshair follows the pointer across both, with the nearest request and the call under it.
 * `highlight` dims every call but those a transition leads to; `onCall` reports the transition
 * into the call under the pointer.
 */
export function SessionOverTime({ series, origin, end, highlight, onCall, fold }: {
  series: Series;
  origin: number;
  end: number;
  highlight?: TransitionRef;
  onCall: (transition: TransitionRef | undefined) => void;
  /** The matrix's name for a tool label, so a call matches the matrix's cells. */
  fold: (label: string) => string;
}) {
  const box = useRef<HTMLDivElement>(null);
  const width = useWidth(box);
  const [pointer, setPointer] = useState<number>();
  const [pointerRow, setPointerRow] = useState<number>();
  const { requests, calls, peak, mode } = series;
  const lane = useMemo(() => laneRows(calls), [calls]);
  const hasBand = requests.length > 0;
  const bandTop = TOP;
  const laneTop = hasBand ? TOP + BAND + GAP : TOP;
  const laneHeight = 2 * LANE_PAD + lane.rows * BAR + (lane.rows - 1) * ROW_GAP;
  const laneBottom = laneTop + laneHeight;
  const rowTop = (row: number) => laneTop + LANE_PAD + row * (BAR + ROW_GAP);
  const height = laneBottom + AXIS;
  const plot = Math.max(1, width - LEFT - RIGHT);
  const span = Math.max(1, end - origin);
  const x = (t: number) => LEFT + ((t - origin) / span) * plot;
  const y = (v: number) => bandTop + BAND - (peak ? (v / peak) * BAND * 0.92 : 0);
  const step = TICK_STEPS_MS.find((s) => span / s <= TICKS) ?? TICK_STEPS_MS[TICK_STEPS_MS.length - 1];
  const ticks = Array.from({ length: Math.floor(span / step) + 1 }, (_, i) => origin + i * step);

  const at = pointer === undefined ? undefined : origin + ((pointer - LEFT) / plot) * span;
  const request = at === undefined ? undefined : nearest(requests, at);
  const call = pointer === undefined ? undefined : callAt(calls, lane.row, pointerRow, pointer, x);
  const isLit = (c: LaneCall) => !highlight || (c.previous !== undefined && fold(c.previous) === highlight.from && fold(toolLabel(c)) === highlight.to);

  const move = (e: PointerEvent<SVGSVGElement>) => {
    const rect = e.currentTarget.getBoundingClientRect();
    const px = e.clientX - rect.left;
    if (px < LEFT || px > LEFT + plot) return leave();
    const py = e.clientY - rect.top;
    // Over the lane the pointer picks from the row under it; over the band, from every row.
    const row = py >= laneTop && py <= laneBottom ? Math.min(lane.rows - 1, Math.max(0, Math.floor((py - laneTop - LANE_PAD + ROW_GAP / 2) / (BAR + ROW_GAP)))) : undefined;
    setPointer(px);
    setPointerRow(row);
    const picked = callAt(calls, lane.row, row, px, x);
    onCall(picked?.previous !== undefined ? { from: fold(picked.previous), to: fold(toolLabel(picked)) } : undefined);
  };
  const leave = () => {
    setPointer(undefined);
    setPointerRow(undefined);
    onCall(undefined);
  };

  const color = (c: LaneCall) => {
    if (c.isFailed) return "var(--sp-error-ink)";
    const i = series.colored.indexOf(c.name);
    return i < 0 ? "var(--sp-chart-muted)" : `var(--sp-chart-${i + 1})`;
  };
  const lit = requests.length > 1 ? steps(requests, x, y, LEFT + plot) : undefined;

  return (
    <div className="at-over-time" ref={box}>
      {width > 0 && (
        <svg width={width} height={height} role="img" aria-label={hasBand ? `${mode === "context" ? "Context" : "Tokens"} per model request and tool calls over time` : "Tool calls over time"} onPointerMove={move} onPointerLeave={leave}>
          {hasBand && (
            <g>
              {[0, 0.5, 1].map((share) => (
                <g key={share}>
                  <line className="at-ot-grid" x1={LEFT} x2={LEFT + plot} y1={y(peak * share)} y2={y(peak * share)} />
                  <text className="at-ot-label" x={LEFT - 8} y={y(peak * share)} textAnchor="end" dominantBaseline="middle">{compact(peak * share)}</text>
                </g>
              ))}
              {mode === "context" && lit ? (
                <>
                  <path className="at-ot-cached" d={lit.cached} />
                  <path className="at-ot-line" d={lit.line} />
                </>
              ) : (
                requests.map((r, i) => <rect key={i} className="at-ot-bar" x={x(r.end) - 1} y={y(r.value)} width={2} height={Math.max(1, y(0) - y(r.value))} />)
              )}
              {mode === "context" && requests.length === 1 && <circle className="at-ot-dot" cx={x(requests[0].end)} cy={y(requests[0].value)} r={3} />}
              {requests.map((r, i) =>
                r.isCompacted ? (
                  <g key={`c${i}`} className="at-ot-compaction">
                    <line x1={x(r.end)} x2={x(r.end)} y1={bandTop} y2={bandTop + BAND} />
                    <path d={`M${x(r.end) - 4},${bandTop - 6} h8 l-4,6 z`} />
                  </g>
                ) : null,
              )}
            </g>
          )}
          <text className="at-ot-label" x={LEFT - 8} y={rowTop(0) + BAR / 2} textAnchor="end" dominantBaseline="middle">Tools</text>
          <rect className="at-ot-lane" x={LEFT} y={laneTop} width={plot} height={laneHeight} />
          {calls.map((c, i) => (
            <rect key={i} className={`at-ot-call${isLit(c) ? "" : " is-dim"}${c === call ? " is-picked" : ""}`} x={x(c.start)} y={rowTop(lane.row[i])} width={Math.max(2, x(c.end) - x(c.start))} height={BAR} fill={color(c)} />
          ))}
          {ticks.map((t) => (
            <g key={t}>
              <line className="at-ot-tick" x1={x(t)} x2={x(t)} y1={laneBottom} y2={laneBottom + 4} />
              <text className="at-ot-label" x={x(t)} y={laneBottom + 15} textAnchor={t === origin ? "start" : "middle"}>{offset(t - origin)}</text>
            </g>
          ))}
          {pointer !== undefined && <line className="at-ot-crosshair" x1={pointer} x2={pointer} y1={TOP} y2={laneBottom} />}
          {request && hasBand && <circle className="at-ot-dot" cx={x(request.end)} cy={y(request.value)} r={3.5} />}
        </svg>
      )}
      {pointer !== undefined && (request || call) && (
        <div className={`at-ot-tip${pointer > width - 280 ? " is-left" : ""}`} style={{ left: pointer }}>
          {request && <RequestTip request={request} origin={origin} mode={mode} />}
          {call && <CallTip call={call} origin={origin} />}
        </div>
      )}
      <ul className="at-legend at-ot-legend">
        {series.colored.map((name, i) => (
          <li key={name}><span className="at-legend-key" style={{ background: `var(--sp-chart-${i + 1})` }} />{name}</li>
        ))}
        {calls.some((c) => !c.isFailed && !series.colored.includes(c.name)) && <li><span className="at-legend-key" style={{ background: "var(--sp-chart-muted)" }} />Other tools</li>}
        {calls.some((c) => c.isFailed) && <li><span className="at-legend-key" style={{ background: "var(--sp-error-ink)" }} />Failed</li>}
      </ul>
    </div>
  );
}

function RequestTip({ request: r, origin, mode }: { request: Request; origin: number; mode: Series["mode"] }) {
  const tokens: [string, number][] = [["Input", r.input], ["Cache read", r.cacheRead], ["Cache write", r.cacheWrite], ["Output", r.output]];
  return (
    <div className="at-ot-tip-part">
      <p className="at-ot-tip-head">
        <span>{modelName(r.model) ?? "Model request"}</span>
        <span className="at-muted">{offset(r.end - origin)}{r.end > r.start ? ` · ${took(r.end - r.start)}` : ""}</span>
      </p>
      <dl>
        <div><dt>{mode === "context" ? "Context" : "Tokens"}</dt><dd>{compact(r.value)}</dd></div>
        {tokens.filter(([, n]) => n > 0).map(([label, n]) => <div key={label}><dt>{label}</dt><dd>{compact(n)}</dd></div>)}
      </dl>
      {r.isCompacted && <p className="at-muted">Context fell sharply here: the agent compacted it.</p>}
    </div>
  );
}

function CallTip({ call: c, origin }: { call: LaneCall; origin: number }) {
  return (
    <div className="at-ot-tip-part">
      <p className="at-ot-tip-head">
        <span className="at-mono">{c.name}</span>
        <span className="at-muted">{offset(c.start - origin)} · {c.end > c.start ? took(c.end - c.start) : "no duration"}</span>
      </p>
      {c.argument && <p className="at-mono at-ot-arg">{middleTruncate(c.argument, 64)}</p>}
      {c.isFailed && <p className="at-failed">Failed</p>}
    </div>
  );
}

/** The request whose return is nearest `at`. */
function nearest(requests: readonly Request[], at: number): Request | undefined {
  let best: Request | undefined;
  for (const r of requests) if (!best || Math.abs(r.end - at) < Math.abs(best.end - at)) best = r;
  return best;
}

/** The call under `px` in lane row `row`, or in any row when it is undefined; the latest begun
 * when calls overlap. `rows[i]` is call `i`'s row. */
function callAt(calls: readonly LaneCall[], rows: readonly number[], row: number | undefined, px: number, x: (t: number) => number): LaneCall | undefined {
  let best: LaneCall | undefined;
  calls.forEach((c, i) => {
    if (row !== undefined && rows[i] !== row) return;
    const left = x(c.start) - PICK_PX;
    const right = Math.max(x(c.end), x(c.start) + 2) + PICK_PX;
    if (px >= left && px <= right) best = c;
  });
  return best;
}

/**
 * The lane row of each call, which are in order of start, and how many rows there are. A call
 * takes the first row free when it starts, so calls that ran at once, such as a subagent's under
 * the `Agent` call that started it, sit apart. Past `MAX_ROWS` a call shares the row that frees
 * up first.
 */
function laneRows(calls: readonly LaneCall[]): { row: number[]; rows: number } {
  const ends: number[] = [];
  const row = calls.map((c) => {
    let r = ends.findIndex((end) => end <= c.start);
    if (r < 0) r = ends.length < MAX_ROWS ? ends.length : ends.indexOf(Math.min(...ends));
    ends[r] = Math.max(ends[r] ?? c.end, c.end);
    return r;
  });
  return { row, rows: Math.max(1, ends.length) };
}

/** The context as a stepped line, each request's value held until the next, and the cached share
 * beneath it. */
function steps(requests: readonly Request[], x: (t: number) => number, y: (v: number) => number, right: number) {
  let line = "";
  let cached = "";
  requests.forEach((r, i) => {
    const next = i + 1 < requests.length ? x(requests[i + 1].end) : right;
    line += `${i === 0 ? "M" : "V"}${i === 0 ? `${x(r.end)},` : ""}${y(r.value)}H${next}`;
    cached += `${i === 0 ? `M${x(r.end)},${y(0)}V` : "V"}${y(r.cacheRead)}H${next}`;
  });
  cached += `V${y(0)}Z`;
  return { line, cached };
}

/** The element's width, kept current as it resizes. */
function useWidth(ref: RefObject<HTMLElement | null>): number {
  const [width, setWidth] = useState(0);
  useLayoutEffect(() => {
    const element = ref.current;
    if (!element) return;
    const observer = new ResizeObserver(([entry]) => setWidth(Math.floor(entry.contentRect.width)));
    observer.observe(element);
    setWidth(Math.floor(element.getBoundingClientRect().width));
    return () => observer.disconnect();
  }, [ref]);
  return width;
}

/** The card's title and subtitle, which state what the chart shows. */
export function overTimeTitle(series: Series, origin: number, end: number): { title: string; description: string } {
  const calls = `${compact(series.calls.length)} tool ${series.calls.length === 1 ? "call" : "calls"} over ${duration(end - origin)}`;
  const n = series.requests.length;
  if (n === 0) return { title: calls.replace(/^./, (c) => c.toUpperCase()), description: "No model request reported its usage" };
  const model = modelName(series.requests.find((r) => r.model)?.model);
  const requests = `${compact(n)} model ${n === 1 ? "request" : "requests"}${model && series.mode === "context" ? ` to ${model}` : ""}`;
  if (series.mode === "context") {
    const compactions = series.compactions ? ` · ${series.compactions === 1 ? "one compaction" : `${series.compactions} compactions`}` : "";
    return { title: `Context peaked at ${compact(series.peak)} tokens`, description: `${requests}${compactions} · ${calls}` };
  }
  return { title: `Tokens per request, at most ${compact(series.peak)}`, description: `${requests}; the agent reports no cache tokens, so the context's size is unknown · ${calls}` };
}
