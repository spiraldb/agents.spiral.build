/** Where the playhead starts behind the clock, before it has seen a fold land. */
const INITIAL_LAG_MS = 75_000;
/** At the first read the playhead starts at least this far before the newest folded row, so it has
    rows to play until the next fold lands. */
const FIRST_BUFFER_MS = 60_000;
/** Kept between the playhead and the newest folded row, so a slightly late fold does not stall it. */
const MARGIN_MS = 5_000;
const MIN_LAG_MS = 15_000;
/** A gap longer than this is a pause in the replay, not the fold cadence; it teaches nothing. */
const MAX_LAG_MS = 3 * 60_000;
/** A read that starts longer than this after the previous one ended means the page was not
    watching, so a fold's lateness is unknown. */
const WATCHING_MS = 5_000;
/** Speeds at which the playhead drifts back to its lag: fast when behind, slow when ahead. */
const CATCH_UP = 1.1;
const SLOW_DOWN = 0.9;
/** Behind its lag by more than this, the playhead jumps instead. */
const JUMP_AFTER_MS = 90_000;

/**
 * The time the Live page shows. A fold appends about a minute of rows at once, so showing rows as
 * they land makes the page jump once a fold. The playhead instead trails the clock by about one
 * fold interval, the lag, and moves with the clock: each fold's rows then play in at the times
 * they happened, and the next fold lands before the playhead reaches the newest row.
 *
 * It learns the lag from how late the table was just before each fold landed. It never moves
 * back and never passes the newest folded row.
 */
export class Playhead {
  private at = 0;
  /** The wall time `at` was last computed for. */
  private wall = 0;
  /** The newest event time folded into the table; 0 before the first read. */
  private available = 0;
  private lag = INITIAL_LAG_MS;
  private observedAt = 0;

  /** Records a read of the table, started at `started` and done at `wall`, that reaches `foldedThrough`. */
  observe(foldedThrough: number, started: number, wall: number): void {
    const watching = started - this.observedAt <= WATCHING_MS;
    this.observedAt = wall;
    if (foldedThrough <= this.available) return;
    if (this.available === 0) {
      this.at = Math.min(foldedThrough - FIRST_BUFFER_MS, wall - this.lag);
      this.wall = wall;
      this.lag = Math.min(MAX_LAG_MS, wall - this.at);
    } else if (watching) {
      // Just before this fold landed, the table reached this far behind the clock.
      const needed = wall - this.available + MARGIN_MS;
      if (needed <= MAX_LAG_MS) {
        this.lag = Math.max(MIN_LAG_MS, needed > this.lag ? needed : this.lag + (needed - this.lag) * 0.2);
      }
    }
    this.available = foldedThrough;
  }

  /** The time to show at wall time `wall`; the clock itself until the first read. */
  timeAt(wall: number): number {
    if (this.available === 0) return wall;
    if (wall <= this.wall) return this.at;
    const behind = wall - this.at - this.lag;
    const rate = behind > 1_000 ? CATCH_UP : behind < -1_000 ? SLOW_DOWN : 1;
    const next = behind > JUMP_AFTER_MS ? wall - this.lag : this.at + (wall - this.wall) * rate;
    this.at = Math.max(this.at, Math.min(next, this.available));
    this.wall = wall;
    return this.at;
  }

  /** How far the shown time trails the clock. */
  get trailMs(): number {
    return this.available === 0 ? 0 : this.wall - this.at;
  }
}
