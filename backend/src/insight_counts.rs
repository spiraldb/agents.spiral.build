//! The Insights page's counts, held in memory per minute of `events` for the last hour.
//!
//! The page counts tool calls, failures, Bash commands, prompts and files over a window of the
//! live table's rows; reading those counts for a viewer took 17 s for five minutes and over a
//! minute for half an hour. The backend instead counts each batch once, as the installation:
//! the last hour in the first reads, then each batch the replayer adds. It adds each batch to the
//! minute its newest row was observed in, so what it holds grows with the hour, not with how
//! often batches come. A page's window adds up the minutes it reaches into, so the minute
//! straddling its start counts whole. Once a minute is over, each of its counts keeps only its
//! `MINUTE_KEYS` largest keys: the page shows the files touched most, and a minute of a large
//! replay touches tens of thousands.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use futures::future::try_join_all;
use parking_lot::{Mutex, RwLock};
use spiral::emit::{Aggregate, AggregateFunction, ColumnAggregate, Emit, NamedAggregate};
use spiral::expr::{self, Expr};
use spiral::{Client, ScanOptions, Table};

use crate::arrow_util::{column, i64_values, read_all};
use crate::config::Config;
use crate::insights::{Counted, all, count_by, counted, counts, since};
use crate::live::after_batch;
use crate::log;
use crate::platform::{LIVE, installation_client, main_head};
use crate::reads::expression;
use crate::snapshot::{CURRENT_FOR, FOLLOW_EVERY, KEEP_MS, MAX_FAILURES};

/// Batches the first reads count at once, about five minutes of them: a batch touches up to about
/// a thousand files, so a read's groups stay well within MAX_BATCH_GROUPS.
const LOAD_BATCHES: usize = 30;
/// Groups a per-batch count keeps: the most a ScanDAL aggregate allows.
const MAX_BATCH_GROUPS: u32 = 100_000;
const NS_PER_MS: i64 = 1_000_000;
const MINUTE_MS: i64 = 60_000;
/// The keys each count of a finished minute keeps, its largest.
const MINUTE_KEYS: usize = 2_000;
/// How long after a minute ends batches observed in it may still arrive, before it is trimmed.
const SETTLE_MS: i64 = 60_000;

/// What the batches observed in one minute add to each of the page's counts.
#[derive(Default)]
struct Minute {
    counts: [HashMap<Vec<Option<String>>, i64>; 5],
    /// Whether each count was cut to its `MINUTE_KEYS` largest keys once the minute was over.
    trimmed: bool,
}

impl Minute {
    fn trim(&mut self) {
        for counts in &mut self.counts {
            if counts.len() > MINUTE_KEYS {
                let mut kept: Vec<_> = counts.drain().collect();
                kept.select_nth_unstable_by_key(MINUTE_KEYS, |(_, rows)| std::cmp::Reverse(*rows));
                kept.truncate(MINUTE_KEYS);
                counts.extend(kept);
            }
        }
        self.trimmed = true;
    }
}

/// The minutes, by their start in ms, of the batches observed from `from` (ms) on, through batch
/// `batch`.
struct Held {
    minutes: BTreeMap<i64, Minute>,
    from: i64,
    batch: i64,
}

fn minute_of(ms: i64) -> i64 {
    ms.div_euclid(MINUTE_MS) * MINUTE_MS
}

/// Each of the page's counts of the rows a read kept, per batch: `(batch, values, rows)`.
type ByBatch = [Vec<(i64, Vec<Option<String>>, i64)>; 5];

/// The Insights page's counts of the last hour, by batch.
#[derive(Default)]
pub struct InsightCounts {
    held: RwLock<Option<Held>>,
    /// When the counts last took the batches the replayer added; unset while the first reads run.
    followed_at: Mutex<Option<Instant>>,
}

impl InsightCounts {
    /// The page's counts of the batches observed from `since_ms` on, unless the counts are behind
    /// or do not reach that far back.
    pub fn counted(&self, since_ms: i64) -> Option<[Counted; 5]> {
        let current = self
            .followed_at
            .lock()
            .is_some_and(|at| at.elapsed() < CURRENT_FOR);
        if !current {
            return None;
        }
        let held = self.held.read();
        let held = held.as_ref().filter(|held| since_ms >= held.from)?;
        let mut sums: [HashMap<&Vec<Option<String>>, i64>; 5] = Default::default();
        for minute in held.minutes.range(minute_of(since_ms)..).map(|(_, m)| m) {
            for (sum, counts) in sums.iter_mut().zip(&minute.counts) {
                for (values, rows) in counts {
                    *sum.entry(values).or_default() += rows;
                }
            }
        }
        Some(sums.map(|sum| {
            sum.into_iter()
                .map(|(values, rows)| (values.clone(), rows))
                .collect()
        }))
    }

    /// Starts over with no batches, holding the rows observed from `from` on once loaded.
    fn start(&self, from: i64) {
        *self.followed_at.lock() = None;
        *self.held.write() = Some(Held {
            minutes: BTreeMap::new(),
            from,
            batch: -1,
        });
    }

    /// Adds what `counted` read of the batches `times` dates, in ms, to their minutes.
    fn add(&self, times: &HashMap<i64, i64>, counted: ByBatch) {
        let mut held = self.held.write();
        let Some(held) = held.as_mut() else {
            return;
        };
        if let Some(&newest) = times.keys().max() {
            held.batch = held.batch.max(newest);
        }
        for (i, rows) in counted.into_iter().enumerate() {
            for (batch, values, count) in rows {
                if let Some(&at_ms) = times.get(&batch) {
                    let minute = held.minutes.entry(minute_of(at_ms)).or_default();
                    *minute.counts[i].entry(values).or_default() += count;
                }
            }
        }
    }

    /// Marks the counts current, forgetting minutes older than the hour and trimming those over.
    fn followed(&self, now_ms: i64) {
        if let Some(held) = self.held.write().as_mut() {
            held.from = held.from.max(now_ms - KEEP_MS);
            let first = minute_of(held.from);
            held.minutes.retain(|&minute, _| minute >= first);
            let settled = now_ms - SETTLE_MS - MINUTE_MS;
            for minute in held.minutes.range_mut(..=settled).map(|(_, m)| m) {
                if !minute.trimmed {
                    minute.trim();
                }
            }
        }
        *self.followed_at.lock() = Some(Instant::now());
    }

    fn cursor(&self) -> Option<i64> {
        self.held.read().as_ref().map(|held| held.batch)
    }
}

/// Keeps `counts` as the installation, reading the last hour again after errors.
pub async fn keep(counts: Arc<InsightCounts>, config: Arc<Config>) {
    loop {
        if let Err(error) = keep_once(&counts, &config).await {
            let message: String = format!("{error:#}").chars().take(300).collect();
            log!("insight counts: {message}");
        }
        tokio::time::sleep(Duration::from_secs(10)).await;
    }
}

async fn keep_once(counts: &InsightCounts, config: &Config) -> Result<()> {
    let client = installation_client(&config.platform).await?;
    let project = config.platform.project.as_str();
    let started = Instant::now();
    let from = now_ms() - KEEP_MS;
    counts.start(from);
    let table = live_table(&client, project).await?;
    let times = batch_times(&table, since(from)?).await?;
    let mut batches: Vec<i64> = times.keys().copied().collect();
    batches.sort_unstable();
    // Newest first, so a reader of the most recent window waits least.
    for chunk in batches.rchunks(LOAD_BATCHES) {
        let (first, last) = (chunk[0], chunk[chunk.len() - 1]);
        let window = all([
            since(from)?,
            after_batch(first - 1),
            expr::lt_eq(expr::col("batch_seq"), expr::lit(last)),
        ]);
        counts.add(&times, count_batches(&table, &window).await?);
    }
    counts.followed(now_ms());
    log!(
        "insight counts: hold {} batches after {:.1} s",
        batches.len(),
        started.elapsed().as_secs_f64()
    );
    let mut failures = 0;
    loop {
        tokio::time::sleep(FOLLOW_EVERY).await;
        match follow_once(counts, &client, project).await {
            Ok(()) => failures = 0,
            Err(error) if failures + 1 < MAX_FAILURES => {
                failures += 1;
                let message: String = format!("{error:#}").chars().take(300).collect();
                log!("insight counts: a read failed ({failures}/{MAX_FAILURES}): {message}");
            }
            Err(error) => return Err(error),
        }
    }
}

/// Counts the batches the replayer added after the newest one counted.
async fn follow_once(counts: &InsightCounts, client: &Client, project: &str) -> Result<()> {
    let cursor = counts
        .cursor()
        .ok_or_else(|| anyhow!("the counts hold nothing to follow"))?;
    let from = now_ms() - KEEP_MS;
    let table = live_table(client, project).await?;
    let window = expr::and(since(from)?, after_batch(cursor));
    let times = batch_times(&table, window.clone()).await?;
    // A batch folded after the times were read waits for the next read.
    if let Some(&newest) = times.keys().max() {
        let window = expr::and(
            window,
            expr::lt_eq(expr::col("batch_seq"), expr::lit(newest)),
        );
        counts.add(&times, count_batches(&table, &window).await?);
    }
    counts.followed(now_ms());
    Ok(())
}

async fn live_table(client: &Client, project: &str) -> Result<Table> {
    Ok(main_head(client, project).await?.table(LIVE).await?)
}

/// When the newest row of each batch `filter` keeps was observed, in ms, by batch.
async fn batch_times(table: &Table, filter: Expr) -> Result<HashMap<i64, i64>> {
    let scan = table
        .scan(ScanOptions {
            filter: Some(expression(filter)?),
            emit: Some(Emit::Aggregate(Aggregate {
                aggregates: vec![NamedAggregate {
                    name: "observed_time".to_owned(),
                    function: AggregateFunction::Max(ColumnAggregate {
                        column: "observed_time".to_owned(),
                    }),
                }],
                groups: vec!["batch_seq".to_owned()],
                max_groups: Some(MAX_BATCH_GROUPS),
            })),
            ..ScanOptions::default()
        })
        .await?;
    let rows = read_all(scan).await?;
    let batches = i64_values(column(&rows, "batch_seq")?.as_ref())?;
    let times = i64_values(column(&rows, "observed_time")?.as_ref())?;
    Ok(batches
        .into_iter()
        .zip(times)
        .filter_map(|(batch, at)| Some((batch?, at? / NS_PER_MS)))
        .collect())
}

/// Each of the page's counts of the rows `window` keeps, per batch.
async fn count_batches(table: &Table, window: &Expr) -> Result<ByBatch> {
    let reads = counts().map(|count| async move {
        let names: Vec<&str> = count.groups.iter().map(|(name, _)| *name).collect();
        let mut groups = count.groups;
        groups.push(("batch_seq", expr::col("batch_seq")));
        let filter = all([window.clone(), count.filter]);
        let rows = count_by(table, filter, groups, MAX_BATCH_GROUPS).await?;
        let batches = i64_values(column(&rows, "batch_seq")?.as_ref())?;
        Ok::<_, anyhow::Error>(
            batches
                .into_iter()
                .zip(counted(&rows, &names)?)
                .filter_map(|(batch, (values, rows))| Some((batch?, values, rows)))
                .collect::<Vec<_>>(),
        )
    });
    try_join_all(reads)
        .await?
        .try_into()
        .map_err(|_| anyhow!("five counts were read"))
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tools(batch: i64, name: &str, calls: i64) -> ByBatch {
        let mut counted: ByBatch = Default::default();
        counted[0].push((batch, vec![Some(name.to_owned())], calls));
        counted
    }

    #[test]
    fn a_window_adds_up_the_minutes_it_reaches_into() {
        let counts = InsightCounts::default();
        counts.start(0);
        counts.add(
            &HashMap::from([(1, 1_000), (2, 61_000)]),
            tools(1, "Bash", 3),
        );
        counts.add(&HashMap::from([(2, 61_000)]), tools(2, "Bash", 4));
        counts.add(&HashMap::from([(3, 62_000)]), tools(3, "Bash", 5));
        counts.followed(70_000);
        let calls = |since_ms| counts.counted(since_ms).map(|counted| counted[0].clone());
        assert_eq!(calls(0), Some(vec![(vec![Some("Bash".to_owned())], 12)]));
        // The minute straddling the window's start counts whole.
        assert_eq!(
            calls(61_500),
            Some(vec![(vec![Some("Bash".to_owned())], 9)])
        );
        assert_eq!(calls(120_000), Some(Vec::new()));
        assert_eq!(counts.cursor(), Some(3));
    }

    #[test]
    fn a_finished_minute_keeps_its_largest_keys() {
        let counts = InsightCounts::default();
        counts.start(0);
        let mut files: ByBatch = Default::default();
        for file in 0..MINUTE_KEYS as i64 + 500 {
            files[4].push((1, vec![Some(format!("f{file}"))], file + 1));
        }
        counts.add(&HashMap::from([(1, 1_000)]), files);
        counts.followed(MINUTE_MS + SETTLE_MS - 1);
        assert_eq!(counts.counted(0).unwrap()[4].len(), MINUTE_KEYS + 500);
        counts.followed(MINUTE_MS + SETTLE_MS);
        let kept = &counts.counted(0).unwrap()[4];
        assert_eq!(kept.len(), MINUTE_KEYS);
        assert!(kept.iter().all(|(_, rows)| *rows > 500));
    }

    #[test]
    fn counts_answer_only_once_loaded_and_within_what_they_hold() {
        let counts = InsightCounts::default();
        counts.start(5_000);
        assert!(counts.counted(5_000).is_none());
        counts.followed(10_000);
        assert!(counts.counted(5_000).is_some());
        assert!(counts.counted(4_999).is_none());
    }
}
