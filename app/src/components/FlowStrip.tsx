import { useAppearance } from "@spiraldb/react";
import { useEffect, useMemo, useRef, useState } from "react";

import { KIND_LABELS, KINDS, kindColor, resolvedKindColors, type Kind } from "../data/kinds.ts";
import type { Second } from "../data/liveStore.ts";
import { clock, compact } from "../format.ts";
import { useWidth } from "./useWidth.ts";

const HEIGHT = 140;
/** Room above the tallest column, so it never touches the top edge. */
const HEADROOM = 1.1;

type Column = { from: number; counts: Record<Kind, number>; total: number };

/**
 * Every event of the window, by second and kind: one stacked column per pixel, each holding the
 * seconds that fall in it. The counts come from the rollups, so the strip shows all of them
 * whatever the load, and its data grows with the window, not with the events.
 */
export function FlowStrip({ seconds, from, to, label }: { seconds: readonly Second[]; from: number; to: number; label: string }) {
  const box = useRef<HTMLDivElement>(null);
  const canvas = useRef<HTMLCanvasElement>(null);
  const width = useWidth(box);
  const [hover, setHover] = useState<{ x: number; column: Column } | undefined>();
  // The canvas takes its colors from the theme when it draws, so a theme change redraws it.
  const appearance = useAppearance();

  const columns = useMemo(() => {
    const count = Math.max(1, width);
    const span = (to - from) / count;
    const result: Column[] = Array.from({ length: count }, (_, i) => ({
      from: from + i * span,
      counts: Object.fromEntries(KINDS.map((k) => [k, 0])) as Record<Kind, number>,
      total: 0,
    }));
    for (const { at, counts } of seconds) {
      if (at < from || at >= to) continue;
      const column = result[Math.min(count - 1, Math.floor((at - from) / span))];
      for (const kind of KINDS) {
        const n = counts[kind] ?? 0;
        column.counts[kind] += n;
        column.total += n;
      }
    }
    return result;
  }, [seconds, from, to, width]);

  useEffect(() => {
    const element = canvas.current;
    if (!element || width === 0) return;
    const scale = window.devicePixelRatio || 1;
    element.width = width * scale;
    element.height = HEIGHT * scale;
    const context = element.getContext("2d");
    if (!context) return;
    context.scale(scale, scale);
    context.clearRect(0, 0, width, HEIGHT);
    const colors = resolvedKindColors(element);
    const peak = Math.max(1, ...columns.map((c) => c.total)) * HEADROOM;
    columns.forEach((column, x) => {
      let y = HEIGHT;
      for (const kind of KINDS) {
        const h = (column.counts[kind] / peak) * HEIGHT;
        if (h <= 0) continue;
        context.fillStyle = colors[kind];
        context.fillRect(x, y - h, 1, h);
        y -= h;
      }
    });
  }, [columns, width, appearance]);

  const peakPerSecond = useMemo(() => {
    const span = (to - from) / Math.max(1, width) / 1000;
    return Math.max(0, ...columns.map((c) => c.total)) / Math.max(1, span);
  }, [columns, from, to, width]);

  return (
    <figure className="at-flow" aria-label={label}>
      <div
        ref={box}
        className="at-flow-plot"
        onPointerMove={(e) => {
          // The canvas sits inside the plot's padding: positions count from its own edge.
          const x = Math.floor(e.clientX - (canvas.current?.getBoundingClientRect().left ?? 0));
          const column = columns[x];
          setHover(column ? { x, column } : undefined);
        }}
        onPointerLeave={() => setHover(undefined)}
      >
        <canvas ref={canvas} style={{ width: "100%", height: HEIGHT }} role="img" aria-label={`${label}; busiest at ${compact(peakPerSecond)} events a second`} />
        {hover && hover.column.total > 0 && (
          <div className="at-flow-tip" style={{ left: Math.min(hover.x + 12, Math.max(0, width - 200)) }} role="status">
            <strong>{clock(hover.column.from)}</strong>
            {KINDS.filter((k) => hover.column.counts[k] > 0).map((k) => (
              <span key={k}>
                <i style={{ background: kindColor(k) }} aria-hidden="true" />
                {KIND_LABELS[k].event} <b>{compact(hover.column.counts[k])}</b>
              </span>
            ))}
          </div>
        )}
      </div>
      <figcaption className="at-flow-legend">
        {KINDS.map((k) => (
          <span key={k}>
            <i style={{ background: kindColor(k) }} aria-hidden="true" />
            {KIND_LABELS[k].event}
          </span>
        ))}
      </figcaption>
    </figure>
  );
}
