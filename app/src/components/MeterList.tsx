import type { CSSProperties } from "react";

export interface Meter {
  key: string;
  label: string;
  /** The bar's length, against the list's largest value. */
  value: number;
  /** The figure printed after the bar. */
  figure: string;
  /** What hovering the row says, when the figure leaves something out. */
  detail?: string;
}

/**
 * Named rows of one measure: a name, a bar and a figure per row, bars aligned on one baseline.
 * One hue, since the rows compare magnitude; the figure carries the value, so color never has to.
 */
export function MeterList({ meters, label, max }: { meters: readonly Meter[]; label: string; max?: number }) {
  const top = max ?? Math.max(1, ...meters.map((m) => m.value));
  return (
    <ul className="at-meters" aria-label={label}>
      {meters.map((m) => (
        <li key={m.key} title={m.detail ?? `${m.label}: ${m.figure}`}>
          <span className="at-meter-label">{m.label}</span>
          <span className="at-meter-track" aria-hidden="true">
            <span className="at-meter-bar" style={{ "--share": `${Math.max(0, Math.min(1, m.value / top)) * 100}%` } as CSSProperties} />
          </span>
          <span className="at-meter-figure">{m.figure}</span>
        </li>
      ))}
    </ul>
  );
}
