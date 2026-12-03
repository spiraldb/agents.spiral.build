//! `setup`: create `events` and its rollups, empty, and the Automations that fold and
//! maintain them.
//!
//! The table takes the source's schema plus the replay's columns. It is sorted by session and
//! time, so each fold writes a session's rows together, and keeps a bloom filter on `session_id`,
//! so a lookup of one session skips the files without it: every file spans the whole range of
//! session IDs, which min/max statistics cannot rule out. Both are set right after creating the
//! table, before any rows, because files written earlier never get them.
//!
//! The rollup and vector tables (see `rollup` and `vectors`) are created the same way, with their
//! own sort orders. Each vector table gets a Vector Index over its `embedding` and an Automation
//! that refreshes it every minute with the rows that came since its last build.
//!
//! Each fold appends a file, and every scan pays a request per file, so a maintenance Automation
//! merges them. Existing tables, indexes and Automations are kept, so this is safe to rerun;
//! `--reset` drops the tables and Automations first, and the replayer then starts the replay
//! afresh. A commit cannot drop a Vector Index, so delete both indexes in Studio before a reset.

use std::sync::Arc;

use anyhow::{Context, Result, bail};
use arrow_array::RecordBatch;
use arrow_schema::{DataType, Field, Schema};
use spiral::{Client, Error, SchemaChange, SortColumn, VectorIndexOptions};

use crate::config::Platform;
use crate::log;
use crate::platform::{
    ACTIVITY, BRANCH, FOLD, LIVE, MAINTENANCE, MIN_INTERVAL_SECONDS, PROMPT_VECTOR_INDEX,
    PROMPT_VECTORS, SESSION_VECTOR_INDEX, SESSION_VECTORS, SESSIONS, SOURCE, automations,
    create_automation, create_refresh_automation, delete_automation, fold_name, has_table,
    main_head, maintenance_name, refresh_name,
};
use crate::{rollup, vectors};

/// A session's rows sit together, so a scan for one session reads few zones of each file.
const LIVE_ORDERING: [&str; 2] = ["session_id", "observed_time"];
/// The column a reader looks sessions up by, which gets a bloom filter.
const LIVE_LOOKUP: &str = "session_id";
/// Every table setup creates, which the replayer writes and folds.
const TABLES: [&str; 5] = [LIVE, ACTIVITY, SESSIONS, PROMPT_VECTORS, SESSION_VECTORS];
/// The Vector Index over each vector table's `embedding`.
const INDEXES: [(&str, &str); 2] = [
    (PROMPT_VECTORS, PROMPT_VECTOR_INDEX),
    (SESSION_VECTORS, SESSION_VECTOR_INDEX),
];
/// How often an Automation refreshes each Vector Index with the rows that came since its last
/// build, which is how fresh a similarity search is.
const REFRESH_EVERY: u32 = MIN_INTERVAL_SECONDS;
pub const FOLD_EVERY: u32 = MIN_INTERVAL_SECONDS;
pub const MAINTAIN_EVERY: u32 = 900;

/// The columns `events` adds to the source's.
fn live_columns() -> Vec<Field> {
    vec![
        // Every pass replays each source session again as a new session, with new IDs.
        Field::new("replay_pass", DataType::Int64, false),
        Field::new("source_session_id", DataType::Utf8, true),
        Field::new("batch_seq", DataType::Int64, false),
        // Plain copies of values SWE-chat keeps in JSON text, which readers filter, aggregate
        // and list: `attributes.repo_id`, the `content` of a user prompt's `input`, and the
        // `aiTitle` in the `content` of an AI title's `output`.
        Field::new("repo_id", DataType::Utf8, true),
        Field::new("prompt_text", DataType::Utf8, true),
        Field::new("ai_title", DataType::Utf8, true),
        // Values readers would otherwise parse out of JSON in every scan: whether a tool result
        // failed, `attributes.bash_category`, `prompt_intent` and `prompt_pushback`, and the
        // `file_path` in a tool call's input. Older tables gain them nullable (see
        // `add_live_columns`), so every one is nullable.
        Field::new("tool_failed", DataType::Boolean, true),
        Field::new("bash_category", DataType::Utf8, true),
        Field::new("prompt_intent", DataType::Utf8, true),
        Field::new("prompt_pushback", DataType::Utf8, true),
        Field::new("file_path", DataType::Utf8, true),
    ]
}

/// Intervals of the fold and maintenance Automations, in seconds.
pub struct Intervals {
    pub fold_every: u32,
    pub maintain_every: u32,
}

async fn reset(client: &Client, project: &str) -> Result<()> {
    for (_, index) in INDEXES {
        delete_automation(client, project, &refresh_name(index)).await?;
    }
    for table in TABLES {
        for name in [fold_name(table), maintenance_name(table)] {
            delete_automation(client, project, &name).await?;
        }
        let head = main_head(client, project).await?;
        if has_table(&head, table).await? {
            let handle = head.table(table).await?;
            let mut commit = head
                .commit()
                .message(format!("Reset the live replay: drop {table}"));
            commit.drop_table(&handle)?;
            let published = commit.publish().await?;
            log!("dropped {table} in commit {}", published.commit_id().0);
        }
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
    let source = head.table(SOURCE).await.context(SOURCE)?.schema().await?;
    let mut fields: Vec<Field> = source.fields().iter().map(|f| f.as_ref().clone()).collect();
    fields.extend(live_columns());
    let schema = Arc::new(Schema::new_with_metadata(fields, source.metadata().clone()));
    create_empty(client, &project, project_id, LIVE, schema).await?;
    order(client, project_id, LIVE, &LIVE_ORDERING, Some(LIVE_LOOKUP)).await
}

/// How often adding columns to `LIVE` starts again when a fold published first.
const ALTER_ATTEMPTS: u32 = 10;

/// Add the live columns an older `LIVE` lacks, at its end; rows written before hold nulls in them.
/// The replayer must not write a column before the table has it, as a fold rejects the segment.
async fn add_live_columns(client: &Client, project_id: &str) -> Result<()> {
    for attempt in 1..=ALTER_ATTEMPTS {
        let head = main_head(client, project_id).await?;
        let table = head.table(LIVE).await?;
        let schema = table.schema().await?;
        let missing: Vec<Field> = live_columns()
            .into_iter()
            .filter(|field| schema.field_with_name(field.name()).is_err())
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

/// Create each rollup and vector table, empty, sorted and with its lookup column's bloom filter,
/// where it is missing.
async fn create_rollups(client: &Client, platform: &Platform) -> Result<()> {
    let project_id = &platform.project;
    let project = client.project(project_id)?;
    for (name, schema, ordering, lookup) in rollup::tables().into_iter().chain(vectors::tables()) {
        if has_table(&main_head(client, project_id).await?, name).await? {
            log!("kept {name}");
            continue;
        }
        create_empty(client, &project, project_id, name, schema).await?;
        order(client, project_id, name, ordering, lookup).await?;
    }
    Ok(())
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

async fn create_automations(client: &Client, project: &str, intervals: &Intervals) -> Result<()> {
    for table in TABLES {
        create_table_automations(client, project, table, intervals).await?;
    }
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

/// Create the Vector Index over each vector table, and the Automation that refreshes it, where
/// they are missing. An index over an empty table has nothing to build until rows come.
async fn create_vector_indexes(client: &Client, project_id: &str) -> Result<()> {
    let project = client.project(project_id)?;
    let existing = automations(client, project_id).await?;
    for (table_name, index_name) in INDEXES {
        let head = main_head(client, project_id).await?;
        let table = head.table(table_name).await?;
        let index = match project.vector_index(BRANCH, index_name).await {
            Ok(index) => {
                log!("kept {index_name}");
                index
            }
            Err(Error::NotFound(_)) => {
                let created = project
                    .create_vector_index(&table, "embedding", VectorIndexOptions::default())
                    .await?;
                let mut commit = head.commit().message(format!("Create {index_name}"));
                commit.create_vector_index(index_name, &created)?;
                let published = commit.publish().await?;
                log!("created {index_name} in commit {}", published.commit_id().0);
                created
            }
            Err(error) => return Err(error).context(format!("resolve {index_name}")),
        };
        let name = refresh_name(index_name);
        if existing.contains_key(&name) {
            log!("kept the Automation '{name}'");
            continue;
        }
        let head = main_head(client, project_id).await?;
        let trigger_id =
            create_refresh_automation(client, &head, &name, &index, &table, REFRESH_EVERY)
                .await
                .with_context(|| format!("create the Automation '{name}'"))?;
        log!("created the Automation '{name}' ({trigger_id}), every {REFRESH_EVERY} s");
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
    create_rollups(client, platform).await?;
    create_automations(client, &platform.project, intervals).await?;
    create_vector_indexes(client, &platform.project).await
}
