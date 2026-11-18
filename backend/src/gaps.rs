//! A session's time with its pauses capped.
//!
//! SWE-chat sessions alternate bursts of agent work, where events come a second or so apart, with
//! pauses where the user was away: half the gaps between a session's events are under a second,
//! but the few over a minute hold about 92% of the time sessions last. The replay plays every gap
//! as it was up to `MAX_GAP_NS`, and every longer one as `MAX_GAP_NS`, so a session keeps its
//! rhythm from start to end while an overnight pause takes a minute. A replayed session then
//! lasts 27.5 minutes on average, which turns a number of sessions replaying at once into a rate
//! of starting them.

use std::collections::HashMap;

use anyhow::Result;
use arrow_array::Array;
use spiral::{ScanOptions, Table};

use crate::arrow_util::{column, i64_values, read_all, row_ids, strings};

/// The longest pause between two events of a replayed session.
pub const MAX_GAP_NS: i64 = 60_000_000_000;

/// Each source session's event times, with the capped time since the session's first event.
#[derive(Debug, Default)]
pub struct GapClock {
    sessions: HashMap<String, Vec<(i64, i64)>>,
    mean_session_ns: i64,
}

impl GapClock {
    /// Reads the event times of the source's first `rows` rows, its timed ones.
    pub async fn read(source: &Table, rows: u64) -> Result<Self> {
        let scan = source
            .scan(ScanOptions {
                columns: Some(vec!["session_id".to_owned(), "observed_time".to_owned()]),
                row_ids: row_ids(0..rows),
                ..ScanOptions::default()
            })
            .await?;
        let batch = read_all(scan).await?;
        let sessions = strings(column(&batch, "session_id")?.as_ref())?;
        let times = i64_values(column(&batch, "observed_time")?.as_ref())?;
        Ok(Self::new(
            (0..batch.num_rows())
                .filter(|i| sessions.is_valid(*i))
                .filter_map(|i| Some((sessions.value(i), times[i]?))),
        ))
    }

    /// The clock of `events`, each a session and the original time of one of its events.
    pub fn new<'a>(events: impl IntoIterator<Item = (&'a str, i64)>) -> Self {
        let mut sessions: HashMap<String, Vec<(i64, i64)>> = HashMap::new();
        for (session, time) in events {
            sessions
                .entry(session.to_owned())
                .or_default()
                .push((time, 0));
        }
        let mut total = 0i64;
        for times in sessions.values_mut() {
            times.sort_unstable();
            let mut capped = 0;
            for i in 1..times.len() {
                capped += (times[i].0 - times[i - 1].0).min(MAX_GAP_NS);
                times[i].1 = capped;
            }
            total += capped;
        }
        let mean_session_ns = total / (sessions.len() as i64).max(1);
        Self {
            sessions,
            mean_session_ns,
        }
    }

    /// The time from `session`'s first event to `original` with every pause capped, or None for a
    /// session the source does not have. A time before the first event keeps its distance.
    pub fn since_start(&self, session: &str, original: i64) -> Option<i64> {
        let times = self.sessions.get(session)?;
        let reached = times.partition_point(|(time, _)| *time <= original);
        Some(match reached {
            0 => original - times[0].0,
            _ => {
                let (time, capped) = times[reached - 1];
                capped + (original - time).min(MAX_GAP_NS)
            }
        })
    }

    /// How long a replayed session lasts on average.
    pub fn mean_session_ns(&self) -> i64 {
        self.mean_session_ns
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: i64 = 1_000_000_000;

    #[test]
    fn pauses_longer_than_the_cap_take_the_cap() {
        let clock = GapClock::new([
            ("a", 100 * S),
            ("a", 103 * S),
            ("a", 3_703 * S),
            ("a", 3_705 * S),
            ("b", 0),
        ]);
        assert_eq!(clock.since_start("a", 100 * S), Some(0));
        assert_eq!(clock.since_start("a", 103 * S), Some(3 * S));
        // An hour away plays as a minute; the time inside the pause runs up to the cap.
        assert_eq!(clock.since_start("a", 110 * S), Some(10 * S));
        assert_eq!(clock.since_start("a", 1_000 * S), Some(63 * S));
        assert_eq!(clock.since_start("a", 3_703 * S), Some(63 * S));
        assert_eq!(clock.since_start("a", 3_705 * S), Some(65 * S));
        assert_eq!(clock.since_start("a", 99 * S), Some(-S));
        assert_eq!(clock.since_start("c", 0), None);
        assert_eq!(clock.mean_session_ns(), 65 * S / 2);
    }
}
