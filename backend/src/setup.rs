//! `setup`: create `observations_live`, empty, and the Automations that fold and maintain it.
//!
//! The table takes the source's schema plus the replay's columns. It is sorted by session and
//! time, so each fold writes a session's rows together, and keeps a bloom filter on `session_id`,
//! so a lookup of one session skips the files without it: every file spans the whole range of
//! session IDs, which min/max statistics cannot rule out. Both are set right after creating the
//! table, before any rows, because files written earlier never get them.
//!
//! Each fold appends a file, and every scan pays a request per file, so a maintenance Automation
//! merges them. An existing table and Automations are kept, so this is safe to rerun; `--reset`
//! drops them first, and the replayer then starts the replay afresh.

use std::sync::Arc;

use anyhow::{Context, Result, bail};
use arrow_array::RecordBatch;
use arrow_schema::{DataType, Field, Schema};
use spiral::{Client, SchemaChange, SortColumn};

use crate::config::Platform;
use crate::log;
use crate::platform::{
    FOLD, LIVE, MAINTENANCE, MIN_INTERVAL_SECONDS, SOURCE, automations, create_automation,
    delete_automation, fold_name, has_table, main_head, maintenance_name,
};

/// A session's rows sit together, so a scan for one session reads few zones of each file.
const LIVE_ORDERING: [&str; 2] = ["session_id", "observed_time"];
/// The column a reader looks sessions up by, which gets a bloom filter.
const LIVE_LOOKUP: &str = "session_id";
pub const FOLD_EVERY: u32 = MIN_INTERVAL_SECONDS;
pub const MAINTAIN_EVERY: u32 = 900;

/// The columns `observations_live` adds to the source's.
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
    ]
}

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
        let table = head.table(LIVE).await?;
        let mut commit = head
            .commit()
            .message(format!("Reset the live replay: drop {LIVE}"));
        commit.drop_table(&table)?;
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
        log!("kept {LIVE}");
        return Ok(());
    }
    let source = main_head(client, &platform.source_project)
        .await?
        .table(SOURCE)
        .await
        .context(SOURCE)?
        .schema()
        .await?;
    let mut fields: Vec<Field> = source.fields().iter().map(|f| f.as_ref().clone()).collect();
    fields.extend(live_columns());
    let schema = Arc::new(Schema::new_with_metadata(fields, source.metadata().clone()));
    let empty: Vec<RecordBatch> = Vec::new();
    let table = project.write_table((schema, empty)).await?;
    let mut commit = head.commit().message(format!("Create {LIVE}"));
    commit.create_table(LIVE, &table)?;
    let published = commit.publish().await?;
    log!("created {LIVE} in commit {}", published.commit_id().0);

    let head = main_head(client, project_id).await?;
    let table = head.table(LIVE).await?;
    let altered = table
        .alter_schema([
            SchemaChange::SetOrdering {
                ordering: LIVE_ORDERING
                    .iter()
                    .map(|c| SortColumn::ascending(*c))
                    .collect(),
            },
            SchemaChange::AddBloomFilter {
                column: LIVE_LOOKUP.to_owned(),
            },
        ])
        .await?;
    let mut commit = head.commit().message(format!(
        "Sort {LIVE} by {} and filter {LIVE_LOOKUP} lookups",
        LIVE_ORDERING.join(", ")
    ));
    commit.update_table(&altered)?;
    let published = commit.publish().await?;
    log!(
        "sorted {LIVE} and gave {LIVE_LOOKUP} a bloom filter in commit {}",
        published.commit_id().0
    );
    Ok(())
}

async fn create_automations(client: &Client, project: &str, intervals: &Intervals) -> Result<()> {
    let existing = automations(client, project).await?;
    let head = main_head(client, project).await?;
    let table = head.table(LIVE).await?;
    for (name, spec, every) in [
        (fold_name(LIVE), FOLD, intervals.fold_every),
        (
            maintenance_name(LIVE),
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
    create_automations(client, &platform.project, intervals).await
}
