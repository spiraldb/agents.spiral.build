//! `setup`: create `events`, empty, and the Automations that fold and maintain it.
//!
//! The table takes the agent-neutral columns of `events::schema`. It is sorted by session and
//! time, so each fold writes a session's rows together, and keeps a bloom filter on `session_id`,
//! so a lookup of one session skips the files without it: every file spans the whole range of
//! session IDs, which min/max statistics cannot rule out. Both are set right after creating the
//! table, before any rows, because files written earlier never get them.
//!
//! Each fold appends a file, and every scan pays a request per file, so a maintenance Automation
//! merges them. An existing table and Automations are kept, so this is safe to rerun, and a
//! nullable column `events::schema` gained since is added to an existing `events`. `--reset`
//! drops the table and its Automations first.

use std::sync::Arc;

use anyhow::{Context, Result, bail};
use arrow_array::RecordBatch;
use arrow_schema::Field;
use spiral::{Client, SchemaChange, SortColumn};

use crate::config::Platform;
use crate::events;
use crate::log;
use crate::platform::{
    FOLD, LIVE, MAINTENANCE, MIN_INTERVAL_SECONDS, automations, create_automation,
    delete_automation, fold_name, has_table, main_head, maintenance_name,
};
use crate::transcripts::{self, ATTACHMENTS, TRANSCRIPT};

/// A session's rows sit together, so a scan for one session reads few zones of each file.
const LIVE_ORDERING: [&str; 2] = ["session_id", "observed_time"];
/// The column a reader looks sessions up by, which gets a bloom filter.
const LIVE_LOOKUP: &str = "session_id";
pub const FOLD_EVERY: u32 = MIN_INTERVAL_SECONDS;
pub const MAINTAIN_EVERY: u32 = 900;

/// Intervals of the fold and maintenance Automations, in seconds.
pub struct Intervals {
    pub fold_every: u32,
    pub maintain_every: u32,
}

async fn reset(client: &Client, project: &str) -> Result<()> {
    for name in [fold_name(LIVE), maintenance_name(LIVE)] {
        delete_automation(client, project, &name).await?;
    }
    let head = main_head(client, project).await?;
    if has_table(&head, LIVE).await? {
        let handle = head.table(LIVE).await?;
        let mut commit = head
            .commit()
            .message(format!("Reset the live replay: drop {LIVE}"));
        commit.drop_table(&handle)?;
        let published = commit.publish().await?;
        log!("dropped {LIVE} in commit {}", published.commit_id().0);
    }
    Ok(())
}

async fn create_table(client: &Client, platform: &Platform) -> Result<()> {
    let project_id = &platform.project;
    let project = client.project(project_id)?;
    let head = main_head(client, project_id).await?;
    if has_table(&head, LIVE).await? {
        return add_live_columns(client, project_id).await;
    }
    create_empty(client, &project, project_id, LIVE, events::schema()).await?;
    order(client, project_id, LIVE, &LIVE_ORDERING, Some(LIVE_LOOKUP)).await
}

/// How often adding columns to `LIVE` starts again when a fold published first.
const ALTER_ATTEMPTS: u32 = 10;

/// Add the columns of `events::schema` an older `LIVE` lacks, at its end; rows written before
/// hold nulls in them. The replayer must not write a column before the table has it, as a fold
/// rejects the segment.
async fn add_live_columns(client: &Client, project_id: &str) -> Result<()> {
    for attempt in 1..=ALTER_ATTEMPTS {
        let head = main_head(client, project_id).await?;
        let table = head.table(LIVE).await?;
        let schema = table.schema().await?;
        let missing: Vec<Field> = events::schema()
            .fields()
            .iter()
            .filter(|field| field.is_nullable() && schema.field_with_name(field.name()).is_err())
            .map(|field| field.as_ref().clone())
            .collect();
        if missing.is_empty() {
            log!("kept {LIVE}");
            return Ok(());
        }
        let names: Vec<String> = missing.iter().map(|f| f.name().clone()).collect();
        let changes: Vec<SchemaChange> = missing
            .into_iter()
            .map(|field| SchemaChange::AddColumn {
                field: Arc::new(field),
                after: None,
            })
            .collect();
        let altered = table.alter_schema(changes).await?;
        let mut commit = head
            .commit()
            .message(format!("Add {} to {LIVE}", names.join(", ")));
        commit.update_table(&altered)?;
        match commit.publish().await {
            Ok(published) => {
                log!(
                    "added {} to {LIVE} in commit {}",
                    names.join(", "),
                    published.commit_id().0
                );
                return Ok(());
            }
            Err(error) if attempt < ALTER_ATTEMPTS => {
                log!("adding columns to {LIVE} starts again: {error}");
            }
            Err(error) => return Err(error.into()),
        }
    }
    bail!("could not add columns to {LIVE}")
}

async fn create_empty(
    client: &Client,
    project: &spiral::Project,
    project_id: &str,
    name: &str,
    schema: arrow_schema::SchemaRef,
) -> Result<()> {
    let empty: Vec<RecordBatch> = Vec::new();
    let table = project.write_table((schema, empty)).await?;
    let head = main_head(client, project_id).await?;
    let mut commit = head.commit().message(format!("Create {name}"));
    commit.create_table(name, &table)?;
    let published = commit.publish().await?;
    log!("created {name} in commit {}", published.commit_id().0);
    Ok(())
}

/// Sort `name` by `ordering` and give `lookup` a bloom filter: before any rows, as files written
/// earlier never get them.
async fn order(
    client: &Client,
    project_id: &str,
    name: &str,
    ordering: &[&str],
    lookup: Option<&str>,
) -> Result<()> {
    let head = main_head(client, project_id).await?;
    let table = head.table(name).await?;
    let mut changes = vec![SchemaChange::SetOrdering {
        ordering: ordering.iter().map(|c| SortColumn::ascending(*c)).collect(),
    }];
    if let Some(column) = lookup {
        changes.push(SchemaChange::AddBloomFilter {
            column: column.to_owned(),
        });
    }
    let altered = table.alter_schema(changes).await?;
    let mut commit = head
        .commit()
        .message(format!("Sort {name} by {}", ordering.join(", ")));
    commit.update_table(&altered)?;
    let published = commit.publish().await?;
    log!("sorted {name} in commit {}", published.commit_id().0);
    Ok(())
}

async fn create_table_automations(
    client: &Client,
    project: &str,
    table_name: &str,
    intervals: &Intervals,
) -> Result<()> {
    let existing = automations(client, project).await?;
    let head = main_head(client, project).await?;
    let table = head.table(table_name).await?;
    for (name, spec, every) in [
        (fold_name(table_name), FOLD, intervals.fold_every),
        (
            maintenance_name(table_name),
            MAINTENANCE,
            intervals.maintain_every,
        ),
    ] {
        if existing.contains_key(&name) {
            log!("kept the Automation '{name}'");
            continue;
        }
        let trigger_id = create_automation(client, &head, &name, spec, &table, every)
            .await
            .with_context(|| {
                format!(
                    "create the Automation '{name}'; Spiral runs Automations as a user or workload, \
                     so set AGENT_TRACES_SETUP_TOKEN to a user's access token"
                )
            })?;
        log!("created the Automation '{name}' ({trigger_id}), every {every} s");
    }
    Ok(())
}

/// Create a tenant Project's `events` and transcript tables where they are missing, as the
/// installation: the OTLP receiver appends to `events`, the transcript receiver to the others.
/// An installation can create tables but not Automations, so the receivers' writers ask for
/// folds as they ingest and the backend asks for maintenance itself (see `ingest`).
pub async fn ensure_tenant(client: &Client, project_id: &str) -> Result<()> {
    if !has_table(&main_head(client, project_id).await?, LIVE).await? {
        let project = client.project(project_id)?;
        create_empty(client, &project, project_id, LIVE, events::schema()).await?;
        order(client, project_id, LIVE, &LIVE_ORDERING, Some(LIVE_LOOKUP)).await?;
    }
    ensure_transcripts(client, project_id).await
}

/// Create a tenant Project's `transcript` and `attachments` where they are missing. Both are
/// sorted by session and look sessions up by a bloom filter, as `events` is.
pub async fn ensure_transcripts(client: &Client, project_id: &str) -> Result<()> {
    let head = main_head(client, project_id).await?;
    let project = client.project(project_id)?;
    for (name, schema, ordering) in [
        (
            TRANSCRIPT,
            transcripts::transcript_schema(),
            &transcripts::TRANSCRIPT_ORDERING[..],
        ),
        (
            ATTACHMENTS,
            transcripts::attachments_schema(),
            &transcripts::ATTACHMENTS_ORDERING[..],
        ),
    ] {
        if has_table(&head, name).await? {
            continue;
        }
        create_empty(client, &project, project_id, name, schema).await?;
        order(client, project_id, name, ordering, Some(LIVE_LOOKUP)).await?;
    }
    Ok(())
}

/// Create the live table and its Automations where they are missing, after dropping them when
/// `reset_first`. Without a reset and with both present, it only reads.
pub async fn ensure_live(
    client: &Client,
    platform: &Platform,
    reset_first: bool,
    intervals: &Intervals,
) -> Result<()> {
    if intervals.fold_every.min(intervals.maintain_every) < MIN_INTERVAL_SECONDS {
        bail!("intervals must be at least {MIN_INTERVAL_SECONDS} s");
    }
    if reset_first {
        reset(client, &platform.project).await?;
    }
    create_table(client, platform).await?;
    create_table_automations(client, &platform.project, LIVE, intervals).await
}
