//! PostgreSQL: the replayer's settings, its resume state, and the lease that lets one backend
//! replay.
//!
//! Each live project has one settings row, one row per batch with the replay's state after it,
//! and the backend that holds the replay. Migrations are the SQL files in `migrations/`, applied
//! in name order and recorded in `schema_migrations`.

use std::collections::BTreeSet;
use std::str::FromStr;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, Utc};
use deadpool_postgres::{Manager, ManagerConfig, Pool, RecyclingMethod, Runtime};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_postgres::types::ToSql;
use tokio_postgres::{Client, NoTls};
use uuid::Uuid;

use crate::config::Migrations;
use crate::engine::ReplayState;

/// The committed migrations, in name order.
const MIGRATIONS: &[(&str, &str)] = &[
    (
        "0001_replayer",
        include_str!("../migrations/0001_replayer.sql"),
    ),
    (
        "0002_active_sessions",
        include_str!("../migrations/0002_active_sessions.sql"),
    ),
    ("0003_ingest", include_str!("../migrations/0003_ingest.sql")),
    (
        "0004_tenants",
        include_str!("../migrations/0004_tenants.sql"),
    ),
];
const LEASE_RETRY: Duration = Duration::from_secs(5);
/// How long opening a connection may take; a database that accepts a socket but never answers
/// fails instead of hanging the caller.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// `apply` the committed migrations a database lacks, or `verify` that it has exactly them.
pub async fn migrate(client: &Client, mode: Migrations) -> Result<()> {
    client
        .batch_execute(
            "CREATE TABLE IF NOT EXISTS schema_migrations (version text PRIMARY KEY, \
             applied_at timestamptz NOT NULL DEFAULT now())",
        )
        .await?;
    let applied: BTreeSet<String> = client
        .query("SELECT version FROM schema_migrations", &[])
        .await?
        .iter()
        .map(|row| row.get(0))
        .collect();
    let names: BTreeSet<String> = MIGRATIONS
        .iter()
        .map(|(name, _)| (*name).to_owned())
        .collect();
    let unknown: Vec<&String> = applied.difference(&names).collect();
    if !unknown.is_empty() {
        bail!("the database has migrations this release lacks: {unknown:?}");
    }
    let missing: Vec<&(&str, &str)> = MIGRATIONS
        .iter()
        .filter(|(name, _)| !applied.contains(*name))
        .collect();
    if mode == Migrations::Verify {
        if !missing.is_empty() {
            let names: Vec<&str> = missing.iter().map(|(name, _)| *name).collect();
            bail!("the database lacks migrations: {names:?}");
        }
        return Ok(());
    }
    for (name, sql) in missing {
        client.batch_execute("BEGIN").await?;
        let applied = async {
            client.batch_execute(sql).await?;
            client
                .execute(
                    "INSERT INTO schema_migrations (version) VALUES ($1)",
                    &[name],
                )
                .await?;
            client.batch_execute("COMMIT").await
        }
        .await;
        if let Err(error) = applied {
            let _ = client.batch_execute("ROLLBACK").await;
            return Err(error).with_context(|| format!("apply migration {name}"));
        }
    }
    Ok(())
}

/// One connection of its own, outside the pool.
pub async fn connect(url: &str) -> Result<(Client, JoinHandle<()>)> {
    let (client, connection) =
        tokio::time::timeout(CONNECT_TIMEOUT, tokio_postgres::connect(url, NoTls))
            .await
            .map_err(|_| anyhow!("the database did not answer within {CONNECT_TIMEOUT:?}"))??;
    let task = tokio::spawn(async move {
        let _ = connection.await;
    });
    Ok((client, task))
}

/// An ingest key to keep: its ID, Project, the prefix that names it, the hash of its secret, and
/// who made it.
pub struct NewIngestKey<'a> {
    pub id: &'a str,
    pub project: &'a str,
    pub prefix: &'a str,
    pub hash: &'a [u8],
    pub created_by: &'a str,
}

/// A Project connected to Agents, and the Organization whose installation writes to it.
#[derive(Clone, Debug)]
pub struct Tenant {
    pub project: String,
    pub organization: String,
}

/// An ingest key as its Project's page lists it; never its secret.
pub struct IngestKey {
    pub id: String,
    pub prefix: String,
    pub created_by: String,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub last_used_at: Option<chrono::DateTime<chrono::Utc>>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Settings {
    pub running: bool,
    /// How many sessions the replay plays at once.
    pub active_sessions: u32,
    pub realtime_minutes: f64,
    pub revision: i64,
}

impl Settings {
    fn from_row(row: &tokio_postgres::Row) -> Self {
        Self {
            running: row.get(0),
            active_sessions: row.get::<_, i32>(1).max(1) as u32,
            realtime_minutes: row.get(2),
            revision: row.get(3),
        }
    }
}

pub struct LastBatch {
    pub batch_seq: i64,
    pub rows: i32,
    pub ingested_at: DateTime<Utc>,
    /// How far folds had reached when the replay took the batch, as `FoldStatus` JSON.
    pub fold: Option<serde_json::Value>,
}

pub struct Status {
    pub last_batch: Option<LastBatch>,
    /// Rows ingested in the last minute and in the last 15 minutes.
    pub rows_last_minute: i64,
    pub rows_last_15_minutes: i64,
    /// Whether a backend holds the replay and has checked in within the last half minute.
    pub holder_active: bool,
}

#[derive(Clone)]
pub struct Store {
    url: String,
    pool: Pool,
}

impl Store {
    pub fn new(url: &str) -> Result<Self> {
        let config = tokio_postgres::Config::from_str(url).context("AGENT_TRACES_DATABASE_URL")?;
        let manager = Manager::from_config(
            config,
            NoTls,
            ManagerConfig {
                recycling_method: RecyclingMethod::Fast,
            },
        );
        let pool = Pool::builder(manager)
            .max_size(4)
            .runtime(Runtime::Tokio1)
            .create_timeout(Some(CONNECT_TIMEOUT))
            .wait_timeout(Some(CONNECT_TIMEOUT))
            .recycle_timeout(Some(CONNECT_TIMEOUT))
            .build()?;
        Ok(Self {
            url: url.to_owned(),
            pool,
        })
    }

    async fn client(&self) -> Result<deadpool_postgres::Object> {
        self.pool
            .get()
            .await
            .map_err(|error| anyhow!("database connection: {error}"))
    }

    pub async fn migrate(&self, mode: Migrations) -> Result<()> {
        let client = self.client().await?;
        migrate(&client, mode).await
    }

    pub async fn settings(&self, project: &str) -> Result<Settings> {
        let client = self.client().await?;
        client
            .execute(
                "INSERT INTO replayer_settings (project_id) VALUES ($1) ON CONFLICT DO NOTHING",
                &[&project],
            )
            .await?;
        let row = client
            .query_one(
                "SELECT running, active_sessions, realtime_minutes, revision \
                 FROM replayer_settings WHERE project_id = $1",
                &[&project],
            )
            .await?;
        Ok(Settings::from_row(&row))
    }

    pub async fn update_settings(
        &self,
        project: &str,
        user: &str,
        running: Option<bool>,
        active_sessions: Option<u32>,
        realtime_minutes: Option<f64>,
    ) -> Result<Settings> {
        self.settings(project).await?;
        let active_sessions = active_sessions.map(|n| i32::try_from(n).unwrap_or(i32::MAX));
        let row = self
            .client()
            .await?
            .query_one(
                "UPDATE replayer_settings SET running = coalesce($1, running), \
                 active_sessions = coalesce($2, active_sessions), \
                 realtime_minutes = coalesce($3, realtime_minutes), revision = revision + 1, \
                 updated_at = now(), updated_by = $4 WHERE project_id = $5 \
                 RETURNING running, active_sessions, realtime_minutes, revision",
                &[
                    &running,
                    &active_sessions,
                    &realtime_minutes,
                    &user,
                    &project,
                ],
            )
            .await?;
        Ok(Settings::from_row(&row))
    }

    pub async fn state(&self, project: &str, batch_seq: i64) -> Result<Option<ReplayState>> {
        let row = self
            .client()
            .await?
            .query_opt(
                "SELECT state FROM replayer_batches WHERE project_id = $1 AND batch_seq = $2",
                &[&project, &batch_seq],
            )
            .await?;
        row.map(|row| {
            let state: serde_json::Value = row.get(0);
            serde_json::from_value(state).context("read a stored replay state")
        })
        .transpose()
    }

    /// The newest row ID a fold watcher recorded in a stored state: rows that folds appended
    /// after it saw that row follow it.
    pub async fn seen_row(&self, project: &str) -> Result<Option<u64>> {
        let row = self
            .client()
            .await?
            .query_opt(
                "SELECT (state->'fold'->>'row')::bigint FROM replayer_batches \
                 WHERE project_id = $1 AND state->'fold'->>'row' IS NOT NULL \
                 ORDER BY batch_seq DESC LIMIT 1",
                &[&project],
            )
            .await?;
        row.map(|row| u64::try_from(row.get::<_, i64>(0)).context("read a stored row ID"))
            .transpose()
    }

    /// Drop the states of batches after `batch_seq`, which never reached the table.
    pub async fn forget_after(&self, project: &str, batch_seq: i64) -> Result<()> {
        self.client()
            .await?
            .execute(
                "DELETE FROM replayer_batches WHERE project_id = $1 AND batch_seq > $2",
                &[&project, &batch_seq],
            )
            .await?;
        Ok(())
    }

    /// Record the state after a batch, before the batch is ingested.
    pub async fn save(&self, project: &str, state: &ReplayState, rows: usize) -> Result<()> {
        let json = serde_json::to_value(state)?;
        let rows = i32::try_from(rows)?;
        self.client()
            .await?
            .execute(
                "INSERT INTO replayer_batches (project_id, batch_seq, state, rows, taken_at) \
                 VALUES ($1, $2, $3, $4, to_timestamp($5::bigint / 1e9)) \
                 ON CONFLICT (project_id, batch_seq) DO UPDATE SET state = excluded.state, \
                 rows = excluded.rows, taken_at = excluded.taken_at, ingested_at = NULL",
                &[&project, &state.batch_seq, &json, &rows, &state.taken_at],
            )
            .await?;
        Ok(())
    }

    /// The batches ingested after `folded`, which wait for a fold: how many, and when the oldest
    /// was ingested.
    pub async fn unfolded(
        &self,
        project: &str,
        folded: i64,
    ) -> Result<(i64, Option<DateTime<Utc>>)> {
        let row = self
            .client()
            .await?
            .query_one(
                "SELECT count(*), min(ingested_at) FROM replayer_batches \
                 WHERE project_id = $1 AND batch_seq > $2 AND ingested_at IS NOT NULL",
                &[&project, &folded],
            )
            .await?;
        Ok((row.get(0), row.get(1)))
    }

    pub async fn ingested(&self, project: &str, batch_seq: i64) -> Result<()> {
        let client = self.client().await?;
        client
            .execute(
                "UPDATE replayer_batches SET ingested_at = now() \
                 WHERE project_id = $1 AND batch_seq = $2",
                &[&project, &batch_seq],
            )
            .await?;
        // Keep a day of batches for status; restarts need only the newest.
        client
            .execute(
                "DELETE FROM replayer_batches WHERE project_id = $1 AND batch_seq < $2::bigint - 10 \
                 AND taken_at < now() - interval '1 day'",
                &[&project, &batch_seq],
            )
            .await?;
        Ok(())
    }

    pub async fn status(&self, project: &str) -> Result<Status> {
        let client = self.client().await?;
        let last = client
            .query_opt(
                "SELECT batch_seq, rows, ingested_at, state->'fold' \
                 FROM replayer_batches \
                 WHERE project_id = $1 AND ingested_at IS NOT NULL ORDER BY batch_seq DESC LIMIT 1",
                &[&project],
            )
            .await?;
        let recent = client
            .query_one(
                "SELECT \
                 coalesce(sum(rows) FILTER (WHERE ingested_at > now() - interval '1 minute'), 0)::bigint, \
                 coalesce(sum(rows), 0)::bigint \
                 FROM replayer_batches \
                 WHERE project_id = $1 AND ingested_at > now() - interval '15 minutes'",
                &[&project],
            )
            .await?;
        let holder = client
            .query_opt(
                "SELECT heartbeat_at > now() - interval '30 seconds' FROM replayer_holders \
                 WHERE project_id = $1",
                &[&project],
            )
            .await?;
        Ok(Status {
            last_batch: last.map(|row| LastBatch {
                batch_seq: row.get(0),
                rows: row.get(1),
                ingested_at: row.get(2),
                fold: row.get(3),
            }),
            rows_last_minute: recent.get(0),
            rows_last_15_minutes: recent.get(1),
            holder_active: holder.is_some_and(|row| row.get(0)),
        })
    }
    /// Keep a new ingest key of `project`, by the hash of its secret.
    pub async fn create_ingest_key(&self, key: &NewIngestKey<'_>) -> Result<()> {
        let client = self.client().await?;
        client
            .execute(
                "INSERT INTO ingest_keys (id, project_id, prefix, key_hash, created_by) \
                 VALUES ($1, $2, $3, $4, $5)",
                &[
                    &key.id,
                    &key.project,
                    &key.prefix,
                    &key.hash as &(dyn ToSql + Sync),
                    &key.created_by,
                ],
            )
            .await?;
        Ok(())
    }

    /// The keys of `project` that are not revoked, newest first.
    pub async fn ingest_keys(&self, project: &str) -> Result<Vec<IngestKey>> {
        let client = self.client().await?;
        let rows = client
            .query(
                "SELECT id, prefix, created_by, created_at, last_used_at FROM ingest_keys \
                 WHERE project_id = $1 AND revoked_at IS NULL ORDER BY created_at DESC",
                &[&project],
            )
            .await?;
        Ok(rows
            .iter()
            .map(|row| IngestKey {
                id: row.get(0),
                prefix: row.get(1),
                created_by: row.get(2),
                created_at: row.get(3),
                last_used_at: row.get(4),
            })
            .collect())
    }

    /// Revoke key `id` of `project`; whether there was such a key to revoke.
    pub async fn revoke_ingest_key(&self, project: &str, id: &str) -> Result<bool> {
        let client = self.client().await?;
        let revoked = client
            .execute(
                "UPDATE ingest_keys SET revoked_at = now() \
                 WHERE project_id = $1 AND id = $2 AND revoked_at IS NULL",
                &[&project, &id],
            )
            .await?;
        Ok(revoked == 1)
    }

    /// The connected Project whose key's secret hashes to `hash`, unless the key is revoked;
    /// marks the key used.
    pub async fn ingest_key(&self, hash: &[u8]) -> Result<Option<Tenant>> {
        let client = self.client().await?;
        let row = client
            .query_opt(
                "UPDATE ingest_keys SET last_used_at = now() FROM tenants \
                 WHERE key_hash = $1 AND revoked_at IS NULL \
                   AND tenants.project_id = ingest_keys.project_id \
                 RETURNING tenants.project_id, tenants.organization_id",
                &[&hash],
            )
            .await?;
        Ok(row.map(|row| Tenant {
            project: row.get(0),
            organization: row.get(1),
        }))
    }

    /// The connected Projects that have a key that is not revoked.
    pub async fn ingest_projects(&self) -> Result<Vec<Tenant>> {
        let client = self.client().await?;
        let rows = client
            .query(
                "SELECT project_id, organization_id FROM tenants t WHERE EXISTS \
                 (SELECT 1 FROM ingest_keys k WHERE k.project_id = t.project_id AND k.revoked_at IS NULL)",
                &[],
            )
            .await?;
        Ok(rows
            .iter()
            .map(|row| Tenant {
                project: row.get(0),
                organization: row.get(1),
            })
            .collect())
    }

    /// Record that `tenant` is connected, by `user`, once its Organization's installation has
    /// reached the Project: that check, not this record, establishes the Organization, so the
    /// latest connection replaces an earlier one.
    pub async fn connect_tenant(&self, tenant: &Tenant, user: &str) -> Result<()> {
        let client = self.client().await?;
        client
            .execute(
                "INSERT INTO tenants (project_id, organization_id, connected_by) VALUES ($1, $2, $3) \
                 ON CONFLICT (project_id) DO UPDATE SET organization_id = excluded.organization_id, \
                 connected_by = excluded.connected_by, connected_at = now()",
                &[&tenant.project, &tenant.organization, &user],
            )
            .await?;
        Ok(())
    }

    /// Whether `project` is connected.
    pub async fn is_tenant(&self, project: &str) -> Result<bool> {
        let client = self.client().await?;
        let row = client
            .query_opt("SELECT 1 FROM tenants WHERE project_id = $1", &[&project])
            .await?;
        Ok(row.is_some())
    }

    /// The next `batch_seq` of `project`'s ingest.
    pub async fn next_ingest_batch(&self, project: &str) -> Result<i64> {
        let client = self.client().await?;
        let row = client
            .query_one(
                "INSERT INTO ingest_batches (project_id, next_batch) VALUES ($1, 1) \
                 ON CONFLICT (project_id) DO UPDATE SET next_batch = ingest_batches.next_batch + 1 \
                 RETURNING next_batch - 1",
                &[&project],
            )
            .await?;
        Ok(row.get(0))
    }

    /// Hold the project's replay lease, waiting while another backend holds it; None when
    /// `stopping` turned true first. A PostgreSQL session advisory lock is released when its
    /// connection closes, so a backend that dies gives the lease up.
    pub async fn lease(
        &self,
        project: &str,
        stopping: &mut watch::Receiver<bool>,
    ) -> Result<Option<Lease>> {
        let (client, connection) = connect(&self.url).await?;
        let key = format!("agent-traces:replayer:{project}");
        loop {
            let held: bool = client
                .query_one(
                    "SELECT pg_try_advisory_lock(hashtextextended($1, 0))",
                    &[&key],
                )
                .await?
                .get(0);
            if held {
                return Ok(Some(Lease {
                    client,
                    connection,
                    project: project.to_owned(),
                }));
            }
            if *stopping.borrow() {
                return Ok(None);
            }
            let _ = tokio::time::timeout(LEASE_RETRY, stopping.changed()).await;
        }
    }
}

/// Which backend holds a replay, for status; the advisory lock is what keeps it to one.
pub fn holder() -> &'static str {
    static HOLDER: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    HOLDER.get_or_init(|| {
        let host = gethostname::gethostname().to_string_lossy().into_owned();
        let id = Uuid::new_v4().simple().to_string();
        format!("{host}:{}:{}", std::process::id(), &id[..8])
    })
}

/// A held replay lease. `check` fails once the lock's connection is gone.
pub struct Lease {
    client: Client,
    connection: JoinHandle<()>,
    project: String,
}

impl Lease {
    pub async fn check(&self) -> Result<()> {
        let revision = std::env::var("K_REVISION").ok();
        self.client
            .execute(
                "INSERT INTO replayer_holders (project_id, holder, revision, heartbeat_at) \
                 VALUES ($1, $2, $3, now()) ON CONFLICT (project_id) DO UPDATE SET \
                 holder = excluded.holder, revision = excluded.revision, \
                 heartbeat_at = excluded.heartbeat_at",
                &[&self.project, &holder(), &revision],
            )
            .await?;
        Ok(())
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.connection.abort();
    }
}
