//! The replayer: a background role of the backend that keeps `events` growing.
//!
//! It acts as the Application's installation, never as a signed-in user. Only one backend
//! replays a project at a time: the role holds a PostgreSQL lease, and a second backend waits for
//! it, because each replayer ingests through a writer of its own and two would store every batch
//! twice.
//!
//! Every interval it reads its settings. Stopped, it ingests nothing; started again, it resumes
//! with the schedule shifted by the stop. A new rate or pace applies from the next batch on.
//!
//! Resuming: the state after batch N is stored before N is ingested. On start the role folds
//! every segment earlier runs stored, so the table holds every batch that reached it, then
//! resumes from the state of the newest `batch_seq` in the table and forgets the states of later
//! batches, which never reached it. It finds that batch among the rows folded since the newest
//! row a fold watcher recorded in a state, and reads the whole table only when none has.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use arrow_array::RecordBatch;
use arrow_schema::SchemaRef;
use chrono::Utc;
use parking_lot::Mutex;
use rand::Rng as _;
use spiral::scandal::api::Segment;
use spiral::{Client, Table};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::arrow_util::cast_to;
use crate::config::Config;
use crate::db::{Lease, Store};
use crate::engine::{BatchTimings, FoldStatus, Replay, ReplayState, now_ns};
use crate::log;
use crate::platform::{
    BRANCH, LIVE, POOL, drain, embedded_installation_client, folded_since, main_head, newest_batch,
};
use crate::rollup::run_roller;
use crate::slices::{MAX_BYTES, RECORD_BATCH_BYTES, record_batches};

const RETRY: Duration = Duration::from_secs(30);
const INGEST_ATTEMPTS: u32 = 30;
/// How often the replayer looks how far folds have reached.
const FOLD_CHECK: Duration = Duration::from_secs(15);

pub struct ReplayerRole {
    config: Arc<Config>,
    store: Store,
}

/// Where the table ends once the role has folded what earlier runs ingested: its newest batch,
/// and a row ID that the rows later folds append follow.
#[derive(Clone, Copy, Debug, Default)]
struct Resumed {
    batch: Option<i64>,
    row: u64,
}

/// The process's resident memory in MB, where Linux reports it: what Cloud Run's limit counts.
fn resident_mb() -> String {
    std::fs::read_to_string("/proc/self/statm")
        .ok()
        .and_then(|statm| statm.split_whitespace().nth(1)?.parse::<u64>().ok())
        .map_or_else(
            || "?".to_owned(),
            |pages| (pages * 4096 / 1_000_000).to_string(),
        )
}

/// Waits `duration` unless the role is stopping; returns whether it is.
async fn wait(stopping: &mut watch::Receiver<bool>, duration: Duration) -> bool {
    if *stopping.borrow() {
        return true;
    }
    let _ = tokio::time::timeout(duration, stopping.changed()).await;
    *stopping.borrow()
}

/// Looks every FOLD_CHECK how far folds have reached and how long the batches ingested after
/// that have waited, logs it, and keeps it in `status` for the next batch's state, where the app
/// reads it and a restart finds the row to resume from. It reads only the rows from the newest
/// row it has seen on, starting at `resumed`'s.
async fn watch_folds(
    client: Client,
    project: String,
    store: Store,
    status: Arc<Mutex<Option<FoldStatus>>>,
    resumed: Resumed,
) {
    let mut from = resumed.row;
    let mut folded = resumed.batch;
    loop {
        tokio::time::sleep(FOLD_CHECK).await;
        let measured = async {
            let head = main_head(&client, &project).await?;
            let (batch, newest_row) = folded_since(&head, from).await?;
            from = newest_row.unwrap_or(from);
            folded = folded.max(batch);
            let (waiting, oldest) = store.unfolded(&project, folded.unwrap_or(-1)).await?;
            let now = Utc::now();
            anyhow::Ok(FoldStatus {
                batch: folded,
                row: Some(from),
                waiting,
                lag_ms: oldest.map_or(0, |at| (now - at).num_milliseconds().max(0)),
                measured_at_ms: now.timestamp_millis(),
            })
        }
        .await;
        match measured {
            Ok(fold) => {
                log!(
                    "replayer: folds reached batch {}; {} batches wait, the oldest for {:.1}s",
                    fold.batch.map_or("none".to_owned(), |b| b.to_string()),
                    fold.waiting,
                    fold.lag_ms as f64 / 1e3,
                );
                *status.lock() = Some(fold);
            }
            Err(error) => log!("replayer: looking at folds failed: {error:#}"),
        }
    }
}

/// Ingest `batches` as one segment, retrying with the same rows after an error: the handle's
/// writer then stores them once.
pub(crate) async fn ingest(table: &Table, batches: &[RecordBatch]) -> Result<Segment> {
    let schema = batches
        .first()
        .ok_or_else(|| anyhow!("an empty batch"))?
        .schema();
    let mut attempt = 0;
    loop {
        match table.ingest((Arc::clone(&schema), batches.to_vec())).await {
            Ok(segment) => return Ok(segment),
            Err(error) if attempt + 1 < INGEST_ATTEMPTS => {
                attempt += 1;
                let message: String = error.to_string().chars().take(200).collect();
                log!("ingest failed, retrying ({attempt}/{INGEST_ATTEMPTS}): {message}");
                let backoff = (0.5 * 2f64.powi(attempt.min(6) as i32 - 1)).min(10.0);
                let jitter = 0.5 + rand::rng().random::<f64>();
                tokio::time::sleep(Duration::from_secs_f64(backoff * jitter)).await;
            }
            Err(error) => return Err(error.into()),
        }
    }
}

impl ReplayerRole {
    pub fn new(config: Arc<Config>, store: Store) -> Self {
        Self { config, store }
    }

    pub async fn run(self, mut stopping: watch::Receiver<bool>) {
        while !*stopping.borrow() {
            let served = async {
                let Some(lease) = self
                    .store
                    .lease(&self.config.platform.project, &mut stopping)
                    .await?
                else {
                    return Ok(());
                };
                log!(
                    "replayer: holding the lease for {}",
                    self.config.platform.project
                );
                self.serve(&lease, &mut stopping).await
            }
            .await;
            if let Err(error) = served {
                let message: String = format!("{error:#}").chars().take(300).collect();
                log!("replayer: {message}; retrying in {} s", RETRY.as_secs());
                wait(&mut stopping, RETRY).await;
            }
        }
    }

    async fn recover(&self, client: &spiral::Client) -> Result<(Option<ReplayState>, Resumed)> {
        let project = &self.config.platform.project;
        log!("replayer: folding what earlier runs ingested");
        drain(client, project, LIVE).await?;
        let head = main_head(client, project).await?;
        // A row a watcher saw stays in the table, so the rows from it on hold the newest batch.
        let mut newest = (None, None);
        if let Some(seen) = self.store.seen_row(project).await? {
            newest = folded_since(&head, seen).await?;
        }
        if newest.0.is_none() {
            newest = newest_batch(&head, LIVE).await?;
        }
        let (Some(batch), row) = newest else {
            self.store.forget_after(project, -1).await?;
            return Ok((None, Resumed::default()));
        };
        let state = self.store.state(project, batch).await?.ok_or_else(|| {
            anyhow!(
                "{LIVE} ends at batch {batch}, but the database has no state for it; \
                 run `agent-traces setup --reset` to start the replay again"
            )
        })?;
        self.store.forget_after(project, batch).await?;
        let resumed = Resumed {
            batch: Some(batch),
            row: row.unwrap_or(0),
        };
        Ok((Some(state), resumed))
    }

    async fn serve(&self, lease: &Lease, stopping: &mut watch::Receiver<bool>) -> Result<()> {
        let config = &self.config;
        let project = &config.platform.project;
        let client = embedded_installation_client(&config.platform).await?;
        let mut replay = Replay::open(&client, project, config.interval_ns()).await?;
        let (sessions, rows) = replay.pool_size();
        log!(
            "replayer: read {POOL}: {sessions} sessions, {rows} rows; {} MB resident",
            resident_mb()
        );
        // One handle for the whole run, so its segments come from one writer, numbered in order.
        let table = client.project(project)?.table(BRANCH, LIVE).await?;
        let schema = table.schema().await?;
        let (mut state, resumed) = self.recover(&client).await?;
        match &state {
            Some(state) => log!("replayer: resuming after batch {}", state.batch_seq),
            None => log!("replayer: starting afresh"),
        }
        let fold = Arc::new(Mutex::new(None));
        let watcher = tokio::spawn(watch_folds(
            client.clone(),
            project.clone(),
            self.store.clone(),
            Arc::clone(&fold),
            resumed,
        ));
        let roller = tokio::spawn(run_roller(
            client.clone(),
            project.clone(),
            Arc::clone(&fold),
        ));
        let served = self
            .replay(
                lease,
                &mut replay,
                &table,
                &schema,
                &mut state,
                &fold,
                stopping,
            )
            .await;
        watcher.abort();
        roller.abort();
        served
    }

    /// Takes and ingests due batches until the role stops, following the settings each interval.
    #[expect(clippy::too_many_arguments)]
    async fn replay(
        &self,
        lease: &Lease,
        replay: &mut Replay,
        table: &Table,
        schema: &SchemaRef,
        state: &mut Option<ReplayState>,
        fold: &Mutex<Option<FoldStatus>>,
        stopping: &mut watch::Receiver<bool>,
    ) -> Result<()> {
        let config = &self.config;
        let project = &config.platform.project;
        let interval = Duration::from_secs_f64(config.interval_seconds);
        // The sessions the replay plays at once; None until it (re)starts.
        let mut applied: Option<u32> = None;
        while !*stopping.borrow() {
            let tick = Instant::now();
            lease.check().await?;
            let settings = self.store.settings(project).await?;
            if !settings.running {
                applied = None;
                wait(stopping, interval).await;
                continue;
            }
            if applied != Some(settings.active_sessions) {
                replay.start(
                    state.as_ref(),
                    settings.active_sessions,
                    now_ns(),
                    applied.is_none(),
                );
                applied = Some(settings.active_sessions);
            }
            // Each batch is shaped while the one before it uploads. The writer stores one segment
            // at a time, so batches reach the table, and their states the database, in order.
            let mut uploading: Option<Upload> = None;
            loop {
                let taken = if *stopping.borrow() {
                    None
                } else {
                    replay
                        .take(now_ns(), config.max_batch_rows, MAX_BYTES)?
                        .map(|(rows, next)| (rows, next, replay.timings()))
                };
                if let Some(upload) = uploading.take() {
                    *state = Some(self.finish(project, upload).await?);
                }
                let Some((rows, mut next, took)) = taken else {
                    break;
                };
                next.fold = *fold.lock();
                self.store.save(project, &next, rows.num_rows()).await?;
                uploading = Some(Upload::start(table, schema, rows, next, took));
            }
            wait(stopping, interval.saturating_sub(tick.elapsed())).await;
        }
        Ok(())
    }

    /// Waits for `upload` to store its batch, records it as ingested, and returns its state.
    async fn finish(&self, project: &str, upload: Upload) -> Result<ReplayState> {
        let Upload {
            next,
            rows,
            took,
            started,
            task,
        } = upload;
        let segment = task.await??;
        self.store.ingested(project, next.batch_seq).await?;
        let writer: String = segment.writer.to_string().chars().take(13).collect();
        log!(
            "replayer: batch {}: {rows} rows ({:.1} MB) from {} sessions, ingested in {:.2}s \
             (segment {} of writer {writer}); gather {:.2}s, shape {:.2}s; {:.1}s behind; \
             {} MB resident",
            next.batch_seq,
            took.bytes as f64 / 1e6,
            took.players,
            started.elapsed().as_secs_f64(),
            segment.sequence.0,
            took.gather.as_secs_f64(),
            took.shape.as_secs_f64(),
            took.behind.as_secs_f64(),
            resident_mb(),
        );
        Ok(next)
    }
}

/// A batch on its way into the table: its rows convert and upload on a task of their own, while
/// the replay shapes the next batch.
struct Upload {
    next: ReplayState,
    rows: usize,
    took: BatchTimings,
    started: Instant,
    task: JoinHandle<Result<Segment>>,
}

impl Upload {
    fn start(
        table: &Table,
        schema: &SchemaRef,
        rows: RecordBatch,
        next: ReplayState,
        took: BatchTimings,
    ) -> Self {
        let (table, schema) = (table.clone(), Arc::clone(schema));
        let count = rows.num_rows();
        let task = tokio::spawn(async move {
            let batches = record_batches(&cast_to(&rows, &schema)?, RECORD_BATCH_BYTES)?;
            ingest(&table, &batches).await
        });
        Self {
            next,
            rows: count,
            took,
            started: Instant::now(),
            task,
        }
    }
}
