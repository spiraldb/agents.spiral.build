import { Icon } from "@spiraldb/appkit";
import { Button, NativeSelect, Status } from "@spiraldb/react/controls";

import { clock } from "../format.ts";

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
    <>
      {!following && (
        <p className="at-time-paused" role="status">
          Paused at <time>{clock(pausedAt)}</time>
        </p>
      )}
      <Button
        size="sm"
        aria-pressed={following}
        title={following ? "Pause at this moment" : "Follow live again"}
        onClick={following ? onPause : onResume}
      >
        {following ? <Status tone="live">Live</Status> : <><Icon name="play" size={14} />Live</>}
        {following && <Icon name="pause" size={14} />}
      </Button>
      <RangeSelect range={range} onRange={onRange} />
    </>
  );
}

/** A choice of time range, by its key. */
export function RangeSelect({ range, onRange }: { range: TimeRange; onRange: (range: TimeRange) => void }) {
  return (
    <NativeSelect aria-label="Time range" className="at-select" value={range.key} onChange={(e) => onRange(rangeByKey(e.target.value))}>
      {RANGES.map((r) => (
        <option key={r.key} value={r.key}>{r.label}</option>
      ))}
    </NativeSelect>
  );
}
