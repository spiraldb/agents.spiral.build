import { clock } from "../format.ts";
import { Icon } from "./Icon.tsx";

export interface TimeRange {
  /** The range in the page's URL. */
  key: string;
  label: string;
  /** The range in words, after "the past". */
  span: string;
  ms: number;
}

export const RANGES: readonly TimeRange[] = [
  { key: "5m", label: "Past 5 minutes", span: "5 minutes", ms: 5 * 60_000 },
  { key: "15m", label: "Past 15 minutes", span: "15 minutes", ms: 15 * 60_000 },
  { key: "30m", label: "Past 30 minutes", span: "30 minutes", ms: 30 * 60_000 },
  { key: "1h", label: "Past hour", span: "hour", ms: 60 * 60_000 },
];
export const DEFAULT_RANGE = RANGES[1];

export function rangeByKey(key: string | null): TimeRange {
  return RANGES.find((r) => r.key === key) ?? DEFAULT_RANGE;
}

/**
 * The Live page's time controls: whether it follows the playhead or holds the moment it was
 * paused, and how far back its charts reach.
 */
export function TimeControls({ range, onRange, pausedAt, onPause, onResume }: {
  range: TimeRange;
  onRange: (range: TimeRange) => void;
  pausedAt: number | undefined;
  onPause: () => void;
  onResume: () => void;
}) {
  const following = pausedAt === undefined;
  return (
    <div className="at-time">
      {!following && (
        <p className="at-time-paused" role="status">
          Paused at <time>{clock(pausedAt)}</time>
        </p>
      )}
      <div className="at-time-group" role="group" aria-label="Time">
        <button
          type="button"
          className="at-time-live"
          aria-pressed={following}
          title={following ? "Pause at this moment" : "Follow live again"}
          onClick={following ? onPause : onResume}
        >
          {following ? <span className="sp-live" aria-hidden="true" /> : <Icon name="play_arrow" className="app-icon-sm" />}
          <span>Live</span>
          {following && <Icon name="pause" className="app-icon-sm at-time-pause" />}
        </button>
        <label className="app-select at-time-range">
          <span className="sr-only">Time range</span>
          <select className="app-input" value={range.key} onChange={(e) => onRange(rangeByKey(e.target.value))}>
            {RANGES.map((r) => (
              <option key={r.key} value={r.key}>{r.label}</option>
            ))}
          </select>
          <Icon name="expand_more" className="app-icon-sm" />
        </label>
      </div>
    </div>
  );
}
