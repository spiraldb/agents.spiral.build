//! When the replay emits each source row.
//!
//! Sessions start one after another in their original order, and each pass starts them all again
//! after the one before. A position counts the sessions started since the first pass began. The
//! reader reaches a row's original time at the position interpolated between the session starts
//! around it, so quiet and busy stretches of the source both start sessions at the same rate.
//!
//! A session that starts in a segment with a gap cap plays at its original pace except that every
//! pause between its events lasts at most the cap (see `gaps`). One that starts in an older
//! segment without one plays at its original pace for its first `realtime_ns`, and its later rows
//! follow the reader, as far behind it as that window left them, but at most `CATCH_UP_SPEED`
//! times their original pace. Each placement depends only on the row, its pass, the segments and
//! the source, so a restart recomputes exactly which rows it already emitted.
//!
//! The arithmetic follows NumPy's exactly (`np.interp`, `np.searchsorted`, float64 division and
//! int64 truncation), so a replay resumes from a state that the Python replayer stored: positions,
//! walls and placements match NumPy bit for bit.

use std::sync::Arc;

use serde::{Deserialize, Serialize};

/// How much faster than originally a session runs after its realtime window, at most; the reader
/// can be far faster where the source is quiet. Restarts assume the same value.
pub const CATCH_UP_SPEED: f64 = 120.0;

/// From `position` on, sessions start `ns_per_session` apart; the replay reaches `position` at
/// wall time `wall`. Each session plays with its pauses capped at `max_gap_ns`, or, in segments
/// written before the cap, at its original pace for its first `realtime_ns`.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Segment {
    pub position: f64,
    pub wall: i64,
    pub ns_per_session: f64,
    pub realtime_ns: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_gap_ns: Option<i64>,
}

/// The source's session starts as interpolation knots, shared by every schedule of one replay.
#[derive(Debug)]
struct Knots {
    base: i64,
    times: Vec<f64>,
    positions: Vec<f64>,
    sessions: i64,
}

#[derive(Clone, Debug)]
pub struct Schedule {
    knots: Arc<Knots>,
    segments: Vec<Segment>,
}

impl Schedule {
    /// The schedule of sessions that start at `session_starts` (in any order, repeats counted),
    /// in a source whose last timed row is at `last_ns`.
    pub fn new(session_starts: &[i64], last_ns: i64, segments: Vec<Segment>) -> Self {
        assert!(
            !session_starts.is_empty(),
            "the source has no timed sessions"
        );
        assert!(!segments.is_empty(), "a schedule has at least one segment");
        let mut sorted = session_starts.to_vec();
        sorted.sort_unstable();
        let mut starts: Vec<i64> = Vec::new();
        let mut counts: Vec<i64> = Vec::new();
        for start in sorted {
            if starts.last() == Some(&start) {
                *counts.last_mut().expect("a count per start") += 1;
            } else {
                starts.push(start);
                counts.push(1);
            }
        }
        let base = starts[0];
        let mut times: Vec<f64> = starts.iter().map(|s| s.wrapping_sub(base) as f64).collect();
        times.push(last_ns.wrapping_add(1).wrapping_sub(base) as f64);
        let mut positions = Vec::with_capacity(times.len());
        let mut before = 0i64;
        for count in &counts {
            positions.push(before as f64);
            before += count;
        }
        positions.push(before as f64);
        Self {
            knots: Arc::new(Knots {
                base,
                times,
                positions,
                sessions: before,
            }),
            segments,
        }
    }

    pub fn segments(&self) -> &[Segment] {
        &self.segments
    }

    fn with_segments(&self, segments: Vec<Segment>) -> Self {
        Self {
            knots: Arc::clone(&self.knots),
            segments,
        }
    }

    /// This schedule `delta_ns` later, as after a stop of that long.
    pub fn shifted(&self, delta_ns: i64) -> Self {
        self.with_segments(
            self.segments
                .iter()
                .map(|s| Segment {
                    wall: s.wall.wrapping_add(delta_ns),
                    ..*s
                })
                .collect(),
        )
    }

    /// This schedule with a new rate, pace or gap cap for sessions that start after `at_ns`.
    pub fn changed(
        &self,
        at_ns: i64,
        ns_per_session: f64,
        realtime_ns: i64,
        max_gap_ns: Option<i64>,
    ) -> Self {
        let last = self.segments.last().expect("a schedule has segments");
        if last.ns_per_session == ns_per_session
            && last.realtime_ns == realtime_ns
            && last.max_gap_ns == max_gap_ns
        {
            return self.clone();
        }
        let at_ns = at_ns.max(last.wall);
        let mut segments = self.segments.clone();
        segments.push(Segment {
            position: self.position_at(at_ns),
            wall: at_ns,
            ns_per_session,
            realtime_ns,
            max_gap_ns,
        });
        self.with_segments(segments)
    }

    /// Where the reader reaches `original` in pass `replay_pass`.
    pub fn position(&self, original: i64, replay_pass: i64) -> f64 {
        let knots = &self.knots;
        let offset = original.wrapping_sub(knots.base) as f64;
        ((replay_pass - 1).wrapping_mul(knots.sessions)) as f64
            + interp(offset, &knots.times, &knots.positions)
    }

    fn segment_at(&self, position: f64) -> &Segment {
        let found = search_right(self.segments.len(), |i| self.segments[i].position, position);
        &self.segments[found.saturating_sub(1)]
    }

    /// The position the replay reaches at `wall_ns`.
    pub fn position_at(&self, wall_ns: i64) -> f64 {
        let found = search_right(self.segments.len(), |i| self.segments[i].wall, wall_ns);
        let segment = &self.segments[found.saturating_sub(1)];
        segment.position + wall_ns.wrapping_sub(segment.wall) as f64 / segment.ns_per_session
    }

    /// The wall time the replay reaches `position` at.
    pub fn wall_of(&self, position: f64) -> i64 {
        let segment = self.segment_at(position);
        segment
            .wall
            .wrapping_add(((position - segment.position) * segment.ns_per_session) as i64)
    }

    /// The wall time of `original` in a session that started at `session_start`. `capped_since`
    /// is the time from the session's start to `original` with its pauses capped, which places
    /// the row when the session started in a segment with a gap cap.
    pub fn place(
        &self,
        original: i64,
        session_start: i64,
        replay_pass: i64,
        capped_since: Option<i64>,
    ) -> i64 {
        let start_position = self.position(session_start, replay_pass);
        let segment = self.segment_at(start_position);
        let realtime = segment.realtime_ns;
        let since = original.wrapping_sub(session_start);
        let started = self.wall_of(start_position);
        let reached = self.wall_of(self.position(original, replay_pass));
        if let (Some(_), Some(capped)) = (segment.max_gap_ns, capped_since) {
            // Never before the reader reaches the row, so every row due by a time has been read
            // by then; a pause of days in the source can outlast the reader's lead.
            return started.wrapping_add(capped).max(reached);
        }
        let window_end =
            self.wall_of(self.position(session_start.wrapping_add(realtime), replay_pass));
        let behind = started
            .wrapping_add(realtime)
            .wrapping_sub(window_end)
            .max(0);
        let catching_up = started
            .wrapping_add(realtime)
            .wrapping_add((since.wrapping_sub(realtime) as f64 / CATCH_UP_SPEED) as i64);
        let placed = if since <= realtime {
            started.wrapping_add(since)
        } else {
            reached.wrapping_add(behind).max(catching_up)
        };
        // Never before the reader reaches the row, so every row due by a time has been read by then.
        placed.max(reached)
    }
}

/// `np.searchsorted(values, key, side="right")` over `len` sorted values: how many are at most
/// `key`, found by NumPy's binary search.
pub fn search_right<T: PartialOrd>(len: usize, value: impl Fn(usize) -> T, key: T) -> usize {
    let (mut low, mut high) = (0, len);
    while low < high {
        let mid = low + ((high - low) >> 1);
        if value(mid) <= key {
            low = mid + 1;
        } else {
            high = mid;
        }
    }
    low
}

/// `np.interp(x, xp, fp)` for one value, with NumPy's edge handling and arithmetic.
fn interp(x: f64, xp: &[f64], fp: &[f64]) -> f64 {
    let n = xp.len();
    if x.is_nan() {
        return x;
    }
    if n == 1 {
        return fp[0];
    }
    if x < xp[0] {
        return fp[0];
    }
    if x > xp[n - 1] {
        return fp[n - 1];
    }
    let j = search_right(n, |i| xp[i], x) - 1;
    if j == n - 1 || xp[j] == x {
        return fp[j];
    }
    let slope = (fp[j + 1] - fp[j]) / (xp[j + 1] - xp[j]);
    // NumPy's C loop computes `slope * (x - xp[j]) + fp[j]`, which its arm64 builds contract to a
    // fused multiply-add; states the Python replayer stored were computed that way.
    let result = slope.mul_add(x - xp[j], fp[j]);
    if result.is_nan() {
        let other = slope.mul_add(x - xp[j + 1], fp[j + 1]);
        if other.is_nan() && fp[j] == fp[j + 1] {
            return fp[j];
        }
        return other;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schedule() -> Schedule {
        let starts = [100, 100, 250, 400, 1_000];
        let segment = Segment {
            position: 0.0,
            wall: 1_000_000,
            ns_per_session: 50.0,
            realtime_ns: 300,
            max_gap_ns: None,
        };
        Schedule::new(&starts, 2_000, vec![segment])
    }

    #[test]
    fn interpolates_between_session_starts() {
        let schedule = schedule();
        assert_eq!(schedule.position(100, 1), 0.0);
        assert_eq!(schedule.position(250, 1), 2.0);
        assert_eq!(schedule.position(175, 1), 1.0);
        assert_eq!(schedule.position(50, 1), 0.0);
        assert_eq!(schedule.position(5_000, 1), 5.0);
        assert_eq!(schedule.position(100, 3), 10.0);
    }

    #[test]
    fn a_change_appends_a_segment_at_the_reached_position() {
        let schedule = schedule().changed(1_000_500, 25.0, 300, None);
        assert_eq!(schedule.segments().len(), 2);
        assert_eq!(schedule.segments()[1].position, 10.0);
        assert_eq!(schedule.wall_of(12.0), 1_000_550);
        assert_eq!(schedule.position_at(1_000_250), 5.0);
        let unchanged = schedule.changed(2_000_000, 25.0, 300, None);
        assert_eq!(unchanged.segments().len(), 2);
        let capped = unchanged.changed(2_000_000, 25.0, 300, Some(60));
        assert_eq!(capped.segments().len(), 3);
    }

    #[test]
    fn rows_play_at_their_pace_then_catch_up() {
        let schedule = schedule();
        let started = schedule.wall_of(schedule.position(100, 1));
        assert_eq!(schedule.place(100, 100, 1, Some(0)), started);
        assert_eq!(schedule.place(200, 100, 1, Some(40)), started + 100);
        // Past the realtime window the row moves at most 120 times faster, never before the reader.
        let late = schedule.place(1_900, 100, 1, None);
        assert!(late >= schedule.wall_of(schedule.position(1_900, 1)));
    }

    #[test]
    fn sessions_in_a_capped_segment_play_their_capped_time() {
        let schedule = schedule().changed(1_000_000, 50.0, 300, Some(60));
        let started = schedule.wall_of(schedule.position(250, 1));
        assert_eq!(schedule.place(250, 250, 1, Some(0)), started);
        // A row the reader has already passed takes its capped time from the session's start.
        let reached = schedule.wall_of(schedule.position(260, 1));
        assert_eq!(
            schedule.place(260, 250, 1, Some(10)),
            (started + 10).max(reached)
        );
        // A row the reader reaches after its capped time waits for the reader.
        let far = schedule.wall_of(schedule.position(1_900, 1));
        assert_eq!(schedule.place(1_900, 250, 1, Some(70)), far);
    }

    #[test]
    fn search_right_counts_values_at_most_the_key() {
        let values = [1.0, 2.0, 2.0, 3.0];
        assert_eq!(search_right(4, |i| values[i], 2.0), 3);
        assert_eq!(search_right(4, |i| values[i], 0.5), 0);
        assert_eq!(search_right(4, |i| values[i], 9.0), 4);
    }
}
