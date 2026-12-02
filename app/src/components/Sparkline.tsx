import { useRef } from "react";

import { useWidth } from "./useWidth.ts";

const HEIGHT = 36;

/**
 * A line over evenly spaced values, the newest last, drawn from zero so a steady rate reads as
 * steady: an ink line with a Blue dot at the newest value.
 */
export function Sparkline({ values, label }: { values: number[]; label: string }) {
  const box = useRef<HTMLDivElement>(null);
  const width = useWidth(box);
  const max = Math.max(1, ...values);
  const step = values.length > 1 ? width / (values.length - 1) : width;
  const y = (v: number) => HEIGHT - 2 - (v / max) * (HEIGHT - 4);
  const points = values.map((v, i) => `${(i * step).toFixed(1)},${y(v).toFixed(1)}`);
  const last = values[values.length - 1] ?? 0;
  return (
    <div className="at-trend" ref={box}>
      {width > 0 && (
        <svg className="at-sparkline" width={width} height={HEIGHT} role="img" aria-label={label}>
          <polyline className="line" points={points.join(" ")} />
          <circle className="now" cx={width} cy={y(last)} r={2.5} />
        </svg>
      )}
    </div>
  );
}
