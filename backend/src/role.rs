//! The replayer: a background role of the backend that plays the replay's sessions as a fleet of
//! coding agents, each exporting its OpenTelemetry logs to the app's `/v1/logs` (see `engine` and
//! `clients`). Its sessions reach `events` the way every connected agent's do.
//!
//! The replay plays the demo's pool into one Project at a time: the one whose settings an
//! administrator started from that Project's load generator, the demo or a connected Project of
//! theirs. Only one backend replays at a time: the role holds a PostgreSQL lease on the demo, since
//! two would play every session twice. Taking it first, the role pauses every replay, so a deploy
//! or a restart never starts sending by itself. Holding it, the role connects the demo Project as
//! a user connects theirs and revokes the ingest keys of earlier runs; it mints a key in each
//! Project it plays into, and revokes it when it moves to another.
//!
//! Every tick the players send the exports they reached, each as a request of its own, retried as
//! OTLP exporters retry. Every second the role reads which Project runs; none, it plays nothing,
//! and started again, or moved to another Project, it plays a new run. Every round it logs and
//! records, for the Project it plays into, what it delivered, which the load generator shows.

use std::io::{self, Write as _};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Error, Result};
use axum::body::Bytes;
use flate2::Compression;
use flate2::write::GzEncoder;
use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use parking_lot::Mutex;
use prost::Message as _;
use rand::Rng as _;
use reqwest_middleware::reqwest::header::{CONTENT_ENCODING, CONTENT_TYPE, RETRY_AFTER};
use reqwest_middleware::reqwest::{Client as Http, Response, StatusCode};
use serde_json::json;
use tokio::sync::{Semaphore, watch};
use tokio::time::MissedTickBehavior;

use crate::config::Config;
use crate::db::{Lease, Store, Tenant};
use crate::engine::{Replay, now_ns};
use crate::ingest::mint_key;
use crate::log;
use crate::platform::{POOL, embedded_installation_client, installation_organization};

const RETRY: Duration = Duration::from_secs(30);
/// How often the players send the exports they reached.
const TICK: Duration = Duration::from_millis(250);
const SETTINGS_EVERY: Duration = Duration::from_secs(1);
/// How often the role logs and records what it delivered, and renews its lease.
const ROUND: Duration = Duration::from_secs(10);
/// Exports on their way at once. Past it a new export is dropped, as an exporter's queue drops
/// records once full.
const IN_FLIGHT: usize = 8192;
/// How an export is retried: on a transport error, 429, 502, 503 or 504, as OTLP/HTTP says, after
/// the `Retry-After` the server sends or a backoff that doubles from 1 s.
const ATTEMPTS: u32 = 5;
/// How long one attempt may take: `OTEL_EXPORTER_OTLP_TIMEOUT`'s default.
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(10);
/// The longest a `Retry-After` may hold an export, which holds one of the `IN_FLIGHT` places.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(30);
/// Who the role's ingest keys name as their creator.
const KEY_CREATOR: &str = "replayer";

pub struct ReplayerRole {
    config: Arc<Config>,
    store: Store,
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

impl ReplayerRole {
    pub fn new(config: Arc<Config>, store: Store) -> Self {
        Self { config, store }
    }

    pub async fn run(self, mut stopping: watch::Receiver<bool>) {
        // Only this process's first lease pauses: a retry after an error resumes what it played.
        let mut is_new_holder = true;
        while !*stopping.borrow() {
            let served = async {
                let Some(lease) = self
                    .store
                    .lease("replayer", &self.config.platform.project, &mut stopping)
                    .await?
                else {
                    return Ok(());
                };
                log!(
                    "replayer: holding the lease for {}",
                    self.config.platform.project
                );
                if is_new_holder {
                    if self.store.pause_all(KEY_CREATOR).await? > 0 {
                        log!("replayer: paused the replay an earlier backend left running");
                    }
                    is_new_holder = false;
                }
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

    async fn serve(&self, lease: &Lease, stopping: &mut watch::Receiver<bool>) -> Result<()> {
        let config = &self.config;
        let project = &config.platform.project;
        let client = embedded_installation_client(&config.platform).await?;
        let mut replay = Replay::open(&client, project).await?;
        let pool = replay.pool_size();
        log!(
            "replayer: read {POOL}: {} sessions as {} exports of {} records, {:.3} exports per \
             session-second; {} MB resident",
            pool.sessions,
            pool.exports,
            pool.records,
            pool.exports_per_session_second,
            resident_mb()
        );
        self.connect().await?;
        let exporter = Exporter::new(config.otlp_endpoint.clone())?;
        log!("replayer: exporting to {}", config.otlp_endpoint);
        self.replay(lease, &mut replay, &exporter, stopping).await
    }

    /// Connects the demo Project as a user connects theirs, and revokes the keys of earlier runs
    /// in every Project.
    async fn connect(&self) -> Result<()> {
        let tenant = Tenant {
            project: self.config.platform.project.clone(),
            organization: installation_organization(&self.config.platform).await?,
        };
        self.store.connect_tenant(&tenant, KEY_CREATOR).await?;
        let revoked = self.store.revoke_all_keys_by(KEY_CREATOR).await?;
        log!("replayer: revoked {revoked} ingest keys of earlier runs");
        Ok(())
    }

    /// Follows the settings: stops the run when no Project's replay runs, moves to the Project
    /// that runs, and plays as many sessions as it asks for.
    async fn follow(&self, replay: &mut Replay, target: &mut Option<Target>) -> Result<()> {
        let Some((project, settings)) = self.store.running().await? else {
            replay.stop();
            return Ok(());
        };
        if target
            .as_ref()
            .is_none_or(|target| target.project != project)
        {
            replay.stop();
            *target = self.retarget(target.take(), project).await?;
        }
        if target.is_some() && replay.players() != Some(settings.active_sessions) {
            replay.play(settings.active_sessions, now_ns());
        }
        Ok(())
    }

    /// Moves the replay from `previous` to `project`: revokes the key it sent `previous` with and
    /// mints one in `project`. A Project whose tables were never created takes no events, so its
    /// replay is paused instead.
    async fn retarget(&self, previous: Option<Target>, project: String) -> Result<Option<Target>> {
        if let Some(previous) = previous {
            self.store
                .revoke_keys_by(&previous.project, KEY_CREATOR)
                .await?;
        }
        if !self.store.is_tenant(&project).await? {
            self.store
                .update_settings(&project, KEY_CREATOR, Some(false), None, None)
                .await?;
            log!("replayer: paused {project}: its tables were never created");
            return Ok(None);
        }
        let key = mint_key(&self.store, &project, KEY_CREATOR).await?;
        let round = self.store.next_round(&project).await?;
        log!(
            "replayer: replaying into {project} with ingest key {}",
            key.prefix
        );
        Ok(Some(Target {
            project,
            key: key.secret.into(),
            round,
        }))
    }

    /// Plays the replay until the role stops, following the settings every second.
    async fn replay(
        &self,
        lease: &Lease,
        replay: &mut Replay,
        exporter: &Exporter,
        stopping: &mut watch::Receiver<bool>,
    ) -> Result<()> {
        let mut target: Option<Target> = None;
        let mut ticks = tokio::time::interval(TICK);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let (mut read_at, mut round_at) = (Instant::now() - SETTINGS_EVERY, Instant::now());
        while !*stopping.borrow() {
            tokio::select! {
                _ = ticks.tick() => {}
                _ = stopping.changed() => continue,
            }
            if read_at.elapsed() >= SETTINGS_EVERY {
                read_at = Instant::now();
                self.follow(replay, &mut target).await?;
            }
            // Without a target the replay is stopped and nothing is due.
            let due = replay.take(now_ns());
            if let Some(target) = &target {
                for due in due {
                    let (request, records) = replay.request(&due);
                    exporter.send(request, records, &target.key);
                }
            }
            if round_at.elapsed() >= ROUND {
                round_at = Instant::now();
                lease.check().await?;
                let delivered = exporter.tally.take();
                let Some(target) = &mut target else {
                    log!("replayer: paused; {} MB resident", resident_mb());
                    continue;
                };
                let players = replay.players().unwrap_or(0);
                log!(
                    "replayer: {} round {}: {players} sessions delivered {} exports of {} \
                     records; {} retried, {} failed{}, {} dropped; {} in flight; {} MB resident",
                    target.project,
                    target.round,
                    delivered.exports,
                    delivered.records,
                    delivered.retried,
                    delivered.failed,
                    exporter
                        .last_failure
                        .lock()
                        .take()
                        .map_or_else(String::new, |why| format!(" ({why})")),
                    delivered.dropped,
                    IN_FLIGHT - exporter.in_flight.available_permits(),
                    resident_mb(),
                );
                let state = json!({
                    "sessions": players,
                    "exports": delivered.exports,
                    "retried": delivered.retried,
                    "failed": delivered.failed,
                    "dropped": delivered.dropped,
                });
                self.store
                    .record_round(&target.project, target.round, &state, delivered.records)
                    .await?;
                target.round += 1;
            }
        }
        Ok(())
    }
}

/// The Project the replay plays into, the key it sends with, and the number of its next round.
struct Target {
    project: String,
    key: Arc<str>,
    round: i64,
}

/// What the exporter did since the last round.
#[derive(Default)]
struct Tally {
    exports: AtomicU64,
    records: AtomicU64,
    retried: AtomicU64,
    failed: AtomicU64,
    dropped: AtomicU64,
}

struct Delivered {
    exports: u64,
    records: u64,
    retried: u64,
    failed: u64,
    dropped: u64,
}

impl Tally {
    fn take(&self) -> Delivered {
        let take = |count: &AtomicU64| count.swap(0, Ordering::Relaxed);
        Delivered {
            exports: take(&self.exports),
            records: take(&self.records),
            retried: take(&self.retried),
            failed: take(&self.failed),
            dropped: take(&self.dropped),
        }
    }
}

/// Sends exports to the OTLP endpoint as agents' exporters do: protobuf, gzip, the ingest key of
/// the Project in `x-agents-key`.
struct Exporter {
    http: Http,
    endpoint: Arc<str>,
    in_flight: Arc<Semaphore>,
    tally: Arc<Tally>,
    /// Why the latest export that failed did, for the round's log.
    last_failure: Arc<Mutex<Option<String>>>,
}

impl Exporter {
    fn new(endpoint: String) -> Result<Self> {
        Ok(Self {
            // HTTP/1.1, as Claude Code's exporter sends: a connection for each export on its way.
            // One HTTP/2 connection carries every export to a host, and Cloud Run's frontend lets
            // it have 100 requests open, which caps the replay at 100 exports per server round trip.
            http: Http::builder()
                .http1_only()
                .timeout(ATTEMPT_TIMEOUT)
                .build()?,
            endpoint: endpoint.into(),
            in_flight: Arc::new(Semaphore::new(IN_FLIGHT)),
            tally: Arc::default(),
            last_failure: Arc::default(),
        })
    }

    /// Sends `request` with `key` on a task of its own, or drops it when too many exports are on
    /// their way.
    fn send(&self, request: ExportLogsServiceRequest, records: usize, key: &Arc<str>) {
        let Ok(permit) = Arc::clone(&self.in_flight).try_acquire_owned() else {
            self.tally.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        };
        let (http, endpoint, key) = (
            self.http.clone(),
            Arc::clone(&self.endpoint),
            Arc::clone(key),
        );
        let (tally, last_failure) = (Arc::clone(&self.tally), Arc::clone(&self.last_failure));
        tokio::spawn(async move {
            let _permit = permit;
            let body = gzip(&request.encode_to_vec());
            drop(request);
            let delivered = match body {
                Ok(body) => deliver(&http, &endpoint, &key, body.into(), &tally).await,
                Err(error) => Err(format!("compressing: {error}")),
            };
            match delivered {
                Ok(()) => {
                    tally.exports.fetch_add(1, Ordering::Relaxed);
                    tally.records.fetch_add(records as u64, Ordering::Relaxed);
                }
                Err(why) => {
                    tally.failed.fetch_add(1, Ordering::Relaxed);
                    *last_failure.lock() = Some(why);
                }
            }
        });
    }
}

/// Posts `body` until the endpoint accepts it, retrying what OTLP/HTTP says to retry; why it
/// failed otherwise.
async fn deliver(
    http: &Http,
    endpoint: &str,
    key: &str,
    body: Bytes,
    tally: &Tally,
) -> Result<(), String> {
    let mut attempt = 1;
    loop {
        let sent = http
            .post(endpoint)
            .header(CONTENT_TYPE, "application/x-protobuf")
            .header(CONTENT_ENCODING, "gzip")
            .header("x-agents-key", key)
            .body(body.clone())
            .send()
            .await;
        let (why, retry_after) = match sent {
            Ok(response) if response.status().is_success() => return Ok(()),
            Ok(response) if is_retryable(response.status()) => (
                format!("HTTP {}", response.status()),
                retry_after(&response),
            ),
            Ok(response) => return Err(format!("HTTP {}", response.status())),
            Err(error) => (format!("{:#}", Error::new(error.without_url())), None),
        };
        if attempt == ATTEMPTS {
            return Err(why);
        }
        tally.retried.fetch_add(1, Ordering::Relaxed);
        let backoff =
            Duration::from_secs(1 << (attempt - 1)).mul_f64(rand::rng().random_range(0.8..1.2));
        tokio::time::sleep(retry_after.unwrap_or(backoff)).await;
        attempt += 1;
    }
}

fn is_retryable(status: StatusCode) -> bool {
    matches!(status.as_u16(), 429 | 502 | 503 | 504)
}

/// The delay a `Retry-After` of seconds asks for, up to `MAX_RETRY_AFTER`.
fn retry_after(response: &Response) -> Option<Duration> {
    let seconds = response
        .headers()
        .get(RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse()
        .ok()?;
    Some(Duration::from_secs(seconds).min(MAX_RETRY_AFTER))
}

fn gzip(bytes: &[u8]) -> io::Result<Vec<u8>> {
    let mut encoder = GzEncoder::new(Vec::with_capacity(bytes.len() / 4), Compression::fast());
    encoder.write_all(bytes)?;
    encoder.finish()
}
