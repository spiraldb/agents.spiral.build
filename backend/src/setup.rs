//! `setup`: create `events`, empty, the Automations that fold and maintain it, and its rollups.
//!
//! The table takes the agent-neutral columns of `events::schema`. It is sorted by session and
//! time, so each fold writes a session's rows together, and keeps a bloom filter on `session_id`,
//! so a lookup of one session skips the files without it: every file spans the whole range of
//! session IDs, which min/max statistics cannot rule out. Both are set right after creating the
//! table, before any rows, because files written earlier never get them.
//!
//! Each fold appends a file, and every scan pays a request per file, so a maintenance Automation
//! merges them. An existing table and Automations are kept, so this is safe to rerun, and a
//! nullable column `events::schema` gained since is added to an existing `events`, as the OTLP
//! receiver adds them to a tenant's before its first write (see `ingest`). `--reset`
//! drops the table, its Automations and its rollups first.
//!
//! `traces` (see `traces`) is created the same way, sorted by when each trace closed, with a
//! Vector Index over its `embedding` and Automations that maintain the table and refresh the
//! index. A commit cannot drop a Vector Index, so `--reset` empties `traces` and keeps both.

use std::sync::Arc;

use anyhow::{Context, Result, bail};
use arrow_array::RecordBatch;
use arrow_schema::{Field, Schema};
use spiral::{Client, Error, SchemaChange, SortColumn, VectorIndexOptions};

use crate::config::Platform;
use crate::events;
use crate::log;
use crate::platform::{
    BRANCH, FOLD, LIVE, MAINTENANCE, MIN_INTERVAL_SECONDS, automations, create_automation,
    create_refresh_automation, delete_automation, fold_name, has_table, main_head,
    maintenance_name, refresh_name,
};
use crate::rollups;
use crate::traces::{self, TRACE_VECTOR_INDEX, TRACES};

/// A session's rows sit together, so a scan for one session reads few zones of each file.
const LIVE_ORDERING: [&str; 2] = ["session_id", "observed_time"];
/// The column a reader looks sessions up by, which gets a bloom filter.
const LIVE_LOOKUP: &str = "session_id";
pub const FOLD_EVERY: u32 = MIN_INTERVAL_SECONDS;
pub const MAINTAIN_EVERY: u32 = 900;
/// The indexer resumes from the newest closing time, and appends in that order.
const TRACES_ORDERING: [&str; 1] = ["closed_at"];
/// The column a conversation's traces are looked up by.
const TRACES_LOOKUP: &str = "root_session_id";
/// How often the traces' Vector Index takes the traces since its last build: how soon a search by
/// meaning finds a trace. Each refresh writes files the Project keeps.
const REFRESH_EVERY: u32 = 300;

/// Intervals of the fold and maintenance Automations, in seconds.
pub struct Intervals {
    pub fold_every: u32,
    pub maintain_every: u32,
}

async fn reset(client: &Client, project: &str) -> Result<()> {
    for name in [fold_name(LIVE), maintenance_name(LIVE)] {
        delete_automation(client, project, &name).await?;
    }
    rollups::drop_all(main_head(client, project).await?).await?;
    empty_traces(client, project).await?;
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

/// Delete every row of `traces`, where it exists.
async fn empty_traces(client: &Client, project: &str) -> Result<()> {
    let head = main_head(client, project).await?;
    if !has_table(&head, TRACES).await? {
        return Ok(());
    }
    let emptied = head.table(TRACES).await?.delete_rows(None).await?.table;
    let mut commit = head
        .commit()
        .message(format!("Reset the live replay: empty {TRACES}"));
    commit.update_table(&emptied)?;
    let published = commit.publish().await?;
    log!("emptied {TRACES} in commit {}", published.commit_id().0);
    Ok(())
}

async fn create_table(client: &Client, platform: &Platform) -> Result<()> {
    let project_id = &platform.project;
    let project = client.project(project_id)?;
    let head = main_head(client, project_id).await?;
    if has_table(&head, LIVE).await? {
        return add_missing_columns(client, project_id, LIVE, &events::schema()).await;
    }
    create_empty(client, &project, project_id, LIVE, events::schema()).await?;
    order(client, project_id, LIVE, &LIVE_ORDERING, Some(LIVE_LOOKUP)).await
}

/// How often adding columns to a table starts again when a fold published first.
const ALTER_ATTEMPTS: u32 = 10;

/// Add the nullable columns of `schema` that table `name`, created before them, lacks, at its
/// end; rows written before hold nulls in them. A writer must not write a column before the table
/// has it, as a fold rejects the segment; a segment may lack nullable columns, so writers that
/// predate the columns keep working.
pub async fn add_missing_columns(
    client: &Client,
    project_id: &str,
    name: &str,
    schema: &Schema,
) -> Result<()> {
    for attempt in 1..=ALTER_ATTEMPTS {
        let head = main_head(client, project_id).await?;
        let table = head.table(name).await?;
        let found = table.schema().await?;
        let missing: Vec<Field> = schema
            .fields()
            .iter()
            .filter(|field| field.is_nullable() && found.field_with_name(field.name()).is_err())
            .map(|field| field.as_ref().clone())
            .collect();
        if missing.is_empty() {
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
            .message(format!("Add {} to {name}", names.join(", ")));
        commit.update_table(&altered)?;
        match commit.publish().await {
            Ok(published) => {
                log!(
                    "added {} to {name} in {project_id} in commit {}",
                    names.join(", "),
                    published.commit_id().0
                );
                return Ok(());
            }
            Err(error) if attempt < ALTER_ATTEMPTS => {
                log!("adding columns to {name} starts again: {error}");
            }
            Err(error) => return Err(error.into()),
        }
    }
    bail!("could not add columns to {name}")
}

pub async fn create_empty(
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

/// Create a tenant Project's `events` where it is missing, as the installation: the OTLP
/// receiver appends to it. An installation can create tables but not Automations, so the
/// receiver's writers ask for folds as they ingest and the backend asks for maintenance itself
/// (see `ingest`).
pub async fn ensure_tenant(client: &Client, project_id: &str) -> Result<()> {
    let head = main_head(client, project_id).await.context("open main")?;
    if has_table(&head, LIVE)
        .await
        .context("list tables on main")?
    {
        return Ok(());
    }
    let project = client.project(project_id)?;
    create_empty(client, &project, project_id, LIVE, events::schema())
        .await
        .context("create events")?;
    order(client, project_id, LIVE, &LIVE_ORDERING, Some(LIVE_LOOKUP))
        .await
        .context("set the sort order and bloom filter on events")
}

/// Create the live table, its Automations and its rollups where they are missing, after dropping
/// them all when `reset_first`. With all of them present, it only reads.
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
    create_table_automations(client, &platform.project, LIVE, intervals).await?;
    rollups::ensure(main_head(client, &platform.project).await?).await?;
    create_traces(client, &platform.project, intervals.maintain_every).await
}

/// Create `traces`, its Vector Index and the Automations that maintain the table and refresh the
/// index, where they are missing.
async fn create_traces(client: &Client, project_id: &str, maintain_every: u32) -> Result<()> {
    let project = client.project(project_id)?;
    if !has_table(&main_head(client, project_id).await?, TRACES).await? {
        create_empty(client, &project, project_id, TRACES, traces::schema()).await?;
        order(
            client,
            project_id,
            TRACES,
            &TRACES_ORDERING,
            Some(TRACES_LOOKUP),
        )
        .await?;
    }
    let head = main_head(client, project_id).await?;
    let table = head.table(TRACES).await?;
    let index = match project.vector_index(BRANCH, TRACE_VECTOR_INDEX).await {
        Ok(index) => {
            log!("kept {TRACE_VECTOR_INDEX}");
            index
        }
        Err(Error::NotFound(_)) => {
            let created = project
                .create_vector_index(&table, "embedding", VectorIndexOptions::default())
                .await?;
            let mut commit = head
                .commit()
                .message(format!("Create {TRACE_VECTOR_INDEX}"));
            commit.create_vector_index(TRACE_VECTOR_INDEX, &created)?;
            let published = commit.publish().await?;
            log!(
                "created {TRACE_VECTOR_INDEX} in commit {}",
                published.commit_id().0
            );
            created
        }
        Err(error) => return Err(error).context(format!("resolve {TRACE_VECTOR_INDEX}")),
    };
    let existing = automations(client, project_id).await?;
    let head = main_head(client, project_id).await?;
    let maintain = maintenance_name(TRACES);
    if existing.contains_key(&maintain) {
        log!("kept the Automation '{maintain}'");
    } else {
        let trigger_id = create_automation(
            client,
            &head,
            &maintain,
            MAINTENANCE,
            &table,
            maintain_every,
        )
        .await
        .with_context(|| format!("create the Automation '{maintain}'"))?;
        log!("created the Automation '{maintain}' ({trigger_id}), every {maintain_every} s");
    }
    let refresh = refresh_name(TRACE_VECTOR_INDEX);
    if existing.contains_key(&refresh) {
        log!("kept the Automation '{refresh}'");
        return Ok(());
    }
    let trigger_id =
        create_refresh_automation(client, &head, &refresh, &index, &table, REFRESH_EVERY)
            .await
            .with_context(|| format!("create the Automation '{refresh}'"))?;
    log!("created the Automation '{refresh}' ({trigger_id}), every {REFRESH_EVERY} s");
    Ok(())
}
