//! The replay pool's traces, embedded once: `embed-pool` plays each pool session as its agent
//! exports it, cuts it into traces as the indexer does, and keeps each trace's embedding in
//! `pool_traces`. The indexer gives a trace of a played session the embedding of the pool trace
//! it copies, so the replay's many copies of a trace are not embedded again.
//!
//! A pool trace is known by its session and its prompts. A played copy matches it when it holds
//! the same prompts, whatever rows it lost or gained on the way; a session that asks the same
//! thing twice with different outcomes has no pool trace for it, and its copies are embedded.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use anyhow::{Context, Result};
use arrow_array::cast::AsArray;
use arrow_array::types::Float32Type;
use arrow_array::{ArrayRef, RecordBatch, StringArray};
use arrow_schema::{DataType, Field, Schema, SchemaRef};
use sha2::{Digest, Sha256};
use spiral::{BranchHead, Client, ScanOptions, Table};

use crate::arrow_util::{column, read_batches, strings};
use crate::clients::SessionExports;
use crate::embedder::{Embedder, embedding_column, embedding_type};
use crate::engine::{Replay, played_from};
use crate::log;
use crate::otlp;
use crate::platform::{has_table, main_head};
use crate::setup::create_empty;
use crate::traces::{Trace, closed_traces, document, rows_of};

pub const POOL_TRACES: &str = "pool_traces";

/// When `embed-pool` plays each pool session from: any time does, as a trace's document holds
/// none.
const PLAYED_AT_NS: i64 = 1_700_000_000_000_000_000;
/// Pool traces embedded and written in one commit.
const TRACES_PER_COMMIT: usize = 2_048;

fn schema() -> SchemaRef {
    Arc::new(Schema::new(vec![
        Field::new("source_session_id", DataType::Utf8, false),
        Field::new("prompt", DataType::Utf8, false),
        Field::new("document", DataType::Utf8, false),
        Field::new("embedding", embedding_type(), false),
    ]))
}

/// What identifies a pool trace: its session and its prompts.
type Key = [u8; 32];

fn key(session_id: &str, prompts: &str) -> Key {
    let mut hasher = Sha256::new();
    hasher.update(session_id);
    hasher.update([0]);
    hasher.update(prompts);
    hasher.finalize().into()
}

/// One trace of a pool session.
struct PoolTrace {
    session_id: String,
    prompts: String,
    document: String,
}

impl PoolTrace {
    fn key(&self) -> Key {
        key(&self.session_id, &self.prompts)
    }
}

/// The embeddings of the pool's traces, read when the indexer starts.
#[derive(Default)]
pub struct PoolVectors {
    by_trace: HashMap<Key, Vec<f32>>,
}

impl PoolVectors {
    /// What `pool_traces` holds; nothing when it is missing.
    pub async fn read(head: &BranchHead) -> Result<Self> {
        if !has_table(head, POOL_TRACES).await? {
            return Ok(Self::default());
        }
        let table = head.table(POOL_TRACES).await?;
        let mut by_trace = HashMap::new();
        for batch in scan(&table, &["source_session_id", "prompt", "embedding"]).await? {
            let sessions = strings(column(&batch, "source_session_id")?.as_ref())?;
            let prompts = strings(column(&batch, "prompt")?.as_ref())?;
            let embeddings = column(&batch, "embedding")?
                .as_fixed_size_list_opt()
                .context("pool_traces.embedding is not a fixed-size list")?;
            for i in 0..batch.num_rows() {
                let vector = embeddings.value(i);
                by_trace.insert(
                    key(sessions.value(i), prompts.value(i)),
                    vector.as_primitive::<Float32Type>().values().to_vec(),
                );
            }
        }
        Ok(Self { by_trace })
    }

    pub fn len(&self) -> usize {
        self.by_trace.len()
    }

    /// The embedding of the pool trace that `trace` is a played copy of, if it is one.
    pub fn vector(&self, trace: &Trace<'_>) -> Option<&[f32]> {
        let session = played_from(&trace.prompt().root_session_id)?;
        self.by_trace
            .get(&key(session, &trace.prompts()))
            .map(Vec::as_slice)
    }
}

/// Embed each trace of the replay pool that `pool_traces` lacks, creating the table if it is
/// missing.
pub async fn embed_pool(client: &Client, project: &str, embedder: &Embedder) -> Result<()> {
    let (mut traces, repeated) = {
        let replay = Replay::open(client, project).await?;
        let mut traces = Vec::new();
        let mut repeated = 0;
        for session in replay.sessions() {
            let (distinct, ambiguous) = session_traces(session)?;
            traces.extend(distinct);
            repeated += ambiguous;
        }
        (traces, repeated)
    };
    let head = main_head(client, project).await?;
    if !has_table(&head, POOL_TRACES).await? {
        create_empty(
            client,
            &client.project(project)?,
            project,
            POOL_TRACES,
            schema(),
        )
        .await?;
    }
    let known = known(&main_head(client, project).await?.table(POOL_TRACES).await?).await?;
    let pooled = traces.len();
    traces.retain(|trace| !known.contains(&trace.key()));
    log!(
        "embed-pool: {pooled} pool traces, {} already in {POOL_TRACES}, {} to embed; {repeated} \
         repeat their session's prompts with other outcomes and are left out",
        pooled - traces.len(),
        traces.len(),
    );
    let mut written = 0;
    for chunk in traces.chunks(TRACES_PER_COMMIT) {
        let documents: Vec<String> = chunk.iter().map(|trace| trace.document.clone()).collect();
        let vectors = embedder.embed_documents(&documents).await?;
        let head = main_head(client, project).await?;
        let appended = head
            .table(POOL_TRACES)
            .await?
            .append((schema(), vec![pool_batch(chunk, &vectors)?]))
            .await?;
        let mut commit = head
            .commit()
            .message(format!("Embed {} pool traces", chunk.len()));
        commit.update_table(&appended)?;
        commit.publish().await?;
        written += chunk.len();
        log!("embed-pool: wrote {written} of {}", traces.len());
    }
    Ok(())
}

/// The traces of one pool session, played as its agent exports it, but those `unambiguous` leaves
/// out, and how many it left out.
fn session_traces(session: &SessionExports) -> Result<(Vec<PoolTrace>, usize)> {
    let mut rows = Vec::new();
    for export in &session.exports {
        let request = export.request(PLAYED_AT_NS, "");
        rows.extend(rows_of(&otlp::rows(&request, PLAYED_AT_NS + export.at)?)?);
    }
    let traces = closed_traces(&rows, i64::MAX)
        .into_iter()
        .map(|trace| PoolTrace {
            session_id: trace.prompt().root_session_id.clone(),
            prompts: trace.prompts(),
            document: document(&trace),
        })
        .filter(|trace| !trace.document.is_empty())
        .collect();
    Ok(unambiguous(traces))
}

/// One session's `traces`, each once, but those whose prompts the session asks again in a trace
/// that went differently, which a played copy could not be told apart from; and how many those
/// are.
fn unambiguous(traces: Vec<PoolTrace>) -> (Vec<PoolTrace>, usize) {
    let mut by_key: HashMap<Key, Vec<PoolTrace>> = HashMap::new();
    for trace in traces {
        by_key.entry(trace.key()).or_default().push(trace);
    }
    let mut distinct = Vec::new();
    let mut ambiguous = 0;
    for mut alike in by_key.into_values() {
        let first = alike.swap_remove(0);
        if alike.iter().all(|other| other.document == first.document) {
            distinct.push(first);
        } else {
            ambiguous += alike.len() + 1;
        }
    }
    (distinct, ambiguous)
}

/// The pool traces `pool_traces` holds.
async fn known(table: &Table) -> Result<HashSet<Key>> {
    let mut known = HashSet::new();
    for batch in scan(table, &["source_session_id", "prompt"]).await? {
        let sessions = strings(column(&batch, "source_session_id")?.as_ref())?;
        let prompts = strings(column(&batch, "prompt")?.as_ref())?;
        known.extend((0..batch.num_rows()).map(|i| key(sessions.value(i), prompts.value(i))));
    }
    Ok(known)
}

async fn scan(table: &Table, columns: &[&str]) -> Result<Vec<RecordBatch>> {
    read_batches(
        table
            .scan(ScanOptions {
                columns: Some(columns.iter().map(|c| (*c).to_owned()).collect()),
                ..ScanOptions::default()
            })
            .await?,
    )
    .await
}

fn pool_batch(traces: &[PoolTrace], vectors: &[Vec<f32>]) -> Result<RecordBatch> {
    let text = |value: fn(&PoolTrace) -> &str| -> ArrayRef {
        Arc::new(StringArray::from_iter_values(traces.iter().map(value)))
    };
    Ok(RecordBatch::try_new(
        schema(),
        vec![
            text(|trace| &trace.session_id),
            text(|trace| &trace.prompts),
            text(|trace| &trace.document),
            embedding_column(vectors),
        ],
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::PROMPT;
    use crate::traces::Row;

    fn pooled(prompts: &str, document: &str) -> PoolTrace {
        PoolTrace {
            session_id: "s".to_owned(),
            prompts: prompts.to_owned(),
            document: document.to_owned(),
        }
    }

    #[test]
    fn a_prompt_asked_again_with_another_outcome_is_left_out() {
        let (kept, left_out) = unambiguous(vec![
            pooled("/compact", "/compact"),
            pooled("continue", "continue\n\nTools: Bash"),
            pooled("/compact", "/compact"),
            pooled("continue", "continue\n\nTools: Edit"),
            pooled("fix the test", "fix the test"),
        ]);
        let mut kept: Vec<&str> = kept.iter().map(|trace| trace.prompts.as_str()).collect();
        kept.sort_unstable();
        assert_eq!(kept, ["/compact", "fix the test"]);
        assert_eq!(left_out, 2);
    }

    #[test]
    fn a_played_copy_takes_its_pool_traces_embedding() {
        let pool = PoolVectors {
            by_trace: HashMap::from([(key("s", "fix the test"), vec![1.0, 0.0])]),
        };
        let prompt = |session: &str, text: &str| Row {
            root_session_id: session.to_owned(),
            session_id: session.to_owned(),
            is_top_level: true,
            kind: PROMPT.to_owned(),
            prompt_text: Some(text.to_owned()),
            ..Row::default()
        };
        let vector = |row: &Row| {
            pool.vector(&Trace {
                id: String::new(),
                rows: vec![row],
                closed_ns: 0,
            })
            .map(<[f32]>::to_vec)
        };
        assert_eq!(
            vector(&prompt("s~r0p1g0k2", "fix the test")),
            Some(vec![1.0, 0.0])
        );
        assert_eq!(vector(&prompt("s~r0p1g0k2", "fix the build")), None);
        assert_eq!(vector(&prompt("s", "fix the test")), None);
    }
}
