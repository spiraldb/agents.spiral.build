import { Card } from "@spiraldb/react/controls";

import type { ContextCurve as Curve } from "../data/sessionViews.ts";
import { compact, modelName } from "../format.ts";

/** The drawing's own units; the plot stretches them to its box. */
const W = 1_000;
const H = 100;
/** Room above the peak, as a share of the height. */
const HEADROOM = 0.9;

/**
 * The context each model request sent, in order: its whole input, the share read from the cache
 * shaded beneath it, and the requests after a sharp fall marked as compactions.
 */
export function ContextCurve({ curve }: { curve: Curve }) {
  const { points, peak } = curve;
  const x = (i: number) => (points.length === 1 ? 0 : (i / (points.length - 1)) * W);
  const y = (tokens: number) => H - (tokens / peak) * H * HEADROOM;
  const line = points.map((p, i) => `${x(i).toFixed(1)},${y(p.tokens).toFixed(2)}`).join(" ");
  const cached = `0,${H} ${points.map((p, i) => `${x(i).toFixed(1)},${y(p.cacheRead).toFixed(2)}`).join(" ")} ${W},${H}`;
  const last = points[points.length - 1];
  const percent = (value: number, of: number) => `${(value / of) * 100}%`;
  return (
    <Card
      className="at-view at-context"
      title={`Context peaked at ${compact(peak)} tokens`}
      description={`${compact(points.length)} requests${curve.model && modelName(curve.model) ? ` to ${modelName(curve.model)}` : ""} in the top-level session${curve.compactions ? `, ${curve.compactions === 1 ? "one compaction" : `${curve.compactions} compactions`}` : ""}`}
    >
      <div className="at-context-chart">
        <span className="at-context-axis">{compact(peak)}</span>
        <div className="at-context-plot">
          <svg viewBox={`0 0 ${W} ${H}`} preserveAspectRatio="none" role="img" aria-label={`Context per model request, peaking at ${compact(peak)} tokens`}>
            {curve.hasCache && <polygon className="at-context-cached" points={cached} />}
            <polyline className="at-context-line" points={line} vectorEffect="non-scaling-stroke" />
            {points.map((p, i) => (p.isCompacted ? <line key={i} className="at-context-compaction" x1={x(i)} x2={x(i)} y1={0} y2={H} vectorEffect="non-scaling-stroke" /> : null))}
          </svg>
          {points.map((p, i) => (p.isCompacted ? <span key={i} className="at-context-mark" style={{ left: percent(x(i), W) }}>compacted</span> : null))}
          <span className="at-context-end" style={{ top: percent(y(last.tokens), H) }}>{compact(last.tokens)}</span>
          {curve.hasCache && last.cacheRead > 0 && <span className="at-context-end is-cached" style={{ top: percent((y(last.cacheRead) + H) / 2, H) }}>cache read</span>}
        </div>
        <span className="at-context-axis is-zero">0</span>
        <span className="at-context-x">Request 1</span>
        <span className="at-context-x is-end">Request {compact(points.length)}</span>
      </div>
    </Card>
  );
}
