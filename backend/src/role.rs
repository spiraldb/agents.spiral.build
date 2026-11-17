//! The replayer: a background role of the backend that keeps `observations_live` growing.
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
//! batches, which never reached it.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use arrow_array::RecordBatch;
use rand::Rng as _;
use spiral::Table;
use tokio::sync::watch;

use crate::arrow_util::cast_to;
use crate::config::Config;
use crate::db::{Lease, Store};
use crate::engine::{Replay, ReplayState, now_ns};
use crate::log;
use crate::platform::{BRANCH, LIVE, drain, installation_client, main_head, newest_batch};
use crate::slices::{MAX_BYTES, RECORD_BATCH_BYTES, record_batches};

const RETRY: Duration = Duration::from_secs(30);
const INGEST_ATTEMPTS: u32 = 30;

pub struct ReplayerRole {
    config: Arc<Config>,
    store: Store,
}

/// Waits `duration` unless the role is stopping; returns whether it is.
async fn wait(stopping: &mut watch::Receiver<bool>, duration: Duration) -> bool {
    if *stopping.borrow() {
        return true;
    }
    let _ = tokio::time::timeout(duration, stopping.changed()).await;
    *stopping.borrow()
}

/// Ingest `batches` as one segment, retrying with the same rows after an error: the handle's
/// writer then stores them once.
async fn ingest(table: &Table, batches: &[RecordBatch]) -> Result<spiral::scandal::api::Segment> {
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

    async fn recover(&self, client: &spiral::Client) -> Result<Option<ReplayState>> {
        let project = &self.config.platform.project;
        log!("replayer: folding what earlier runs ingested");
        drain(client, project, LIVE).await?;
        let Some(newest) = newest_batch(&main_head(client, project).await?).await? else {
            self.store.forget_after(project, -1).await?;
            return Ok(None);
        };
        let state = self.store.state(project, newest).await?.ok_or_else(|| {
            anyhow!(
                "{LIVE} ends at batch {newest}, but the database has no state for it; \
                 run `agent-traces setup --reset` to start the replay again"
            )
        })?;
        self.store.forget_after(project, newest).await?;
        Ok(Some(state))
    }

    async fn serve(&self, lease: &Lease, stopping: &mut watch::Receiver<bool>) -> Result<()> {
        let config = &self.config;
        let project = &config.platform.project;
        let client = installation_client(&config.platform).await?;
        let mut replay = Replay::open(
            &client,
            &config.platform.source_project,
            config.interval_ns(),
            config.backfill_ns,
        )
        .await?;
        // One handle for the whole run, so its segments come from one writer, numbered in order.
        let table = client.project(project)?.table(BRANCH, LIVE).await?;
        let schema = table.schema().await?;
        let mut state = self.recover(&client).await?;
        match &state {
            Some(state) => log!("replayer: resuming after batch {}", state.batch_seq),
            None => log!("replayer: starting afresh"),
        }
        let interval = Duration::from_secs_f64(config.interval_seconds);
        // The schedule settings the replay runs with; None until it (re)starts.
        let mut applied: Option<(f64, f64)> = None;
        while !*stopping.borrow() {
            let tick = Instant::now();
            lease.check().await?;
            let settings = self.store.settings(project).await?;
            if !settings.running {
                applied = None;
                wait(stopping, interval).await;
                continue;
            }
            if applied != Some(settings.schedule()) {
                replay.start(
                    state.as_ref(),
                    60e9 / settings.sessions_per_minute,
                    (settings.realtime_minutes * 60e9) as i64,
                    now_ns(),
                    applied.is_none(),
                );
                applied = Some(settings.schedule());
            }
            while !*stopping.borrow() {
                let Some((rows, next)) = replay
                    .take(now_ns(), config.max_batch_rows, MAX_BYTES)
                    .await?
                else {
                    break;
                };
                self.store.save(project, &next, rows.num_rows()).await?;
                let started = Instant::now();
                let batches = record_batches(&cast_to(&rows, &schema)?, RECORD_BATCH_BYTES)?;
                let segment = ingest(&table, &batches).await?;
                self.store.ingested(project, next.batch_seq).await?;
                let writer: String = segment.writer.to_string().chars().take(13).collect();
                log!(
                    "replayer: batch {}: {} rows in pass {}, ingested in {:.2}s (segment {} of writer {writer})",
                    next.batch_seq,
                    rows.num_rows(),
                    next.replay_pass,
                    started.elapsed().as_secs_f64(),
                    segment.sequence.0,
                );
                state = Some(next);
            }
            wait(stopping, interval.saturating_sub(tick.elapsed())).await;
        }
        Ok(())
    }
}
