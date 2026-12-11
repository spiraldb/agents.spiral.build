//! The replay pool's traces, embedded once: `embed-pool` plays each pool session as its agent
//! exports it, cuts it into traces as the indexer does, and keeps each trace's embedding in
//! `pool_traces`. The indexer reads them when it starts and gives a trace of a played session the
//! embedding of the pool trace it copies: the replay's copies are never embedded themselves.
//!
//! A pool trace is known by its session, its prompts and its document. A played copy takes the
//! pool trace with its own session, prompts and document; where it lost or gained rows on the way,
//! one with its session and prompts. A copy whose prompts its pool session never asked has no
//! embedding.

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

/// A digest of a pool trace's session and prompts, and of its document where it has one.
type Key = [u8; 32];

fn key(parts: &[&str]) -> Key {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(part);
        hasher.update([0]);
    }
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
        key(&[&self.session_id, &self.prompts, &self.document])
    }
}

/// The embeddings of the pool's traces, read when the indexer starts.
#[derive(Default)]
pub struct PoolVectors {
    vectors: Vec<Vec<f32>>,
    /// Each pool trace by its session, prompts and document, and the first by its session and
    /// prompts alone, as indexes into `vectors`.
    by_trace: HashMap<Key, usize>,
    by_prompts: HashMap<Key, usize>,
}

/// Where a trace's embedding comes from.
#[derive(Debug, PartialEq)]
pub enum Embedding<'a> {
    /// The pool trace it is a played copy of.
    Pool(&'a [f32]),
    /// Vertex AI: it is no played copy.
    Embed,
    /// Nowhere: it is a played copy of no pool trace.
    Missing,
}

impl PoolVectors {
    /// What `pool_traces` holds; nothing when it is missing.
    pub async fn read(head: &BranchHead) -> Result<Self> {
        if !has_table(head, POOL_TRACES).await? {
            return Ok(Self::default());
        }
        let table = head.table(POOL_TRACES).await?;
        let mut pool = Self::default();
        let columns = ["source_session_id", "prompt", "document", "embedding"];
        for batch in scan(&table, &columns).await? {
            let sessions = strings(column(&batch, "source_session_id")?.as_ref())?;
            let prompts = strings(column(&batch, "prompt")?.as_ref())?;
            let documents = strings(column(&batch, "document")?.as_ref())?;
            let embeddings = column(&batch, "embedding")?
                .as_fixed_size_list_opt()
                .context("pool_traces.embedding is not a fixed-size list")?;
            for i in 0..batch.num_rows() {
                let vector = embeddings.value(i);
                pool.insert(
                    &PoolTrace {
                        session_id: sessions.value(i).to_owned(),
                        prompts: prompts.value(i).to_owned(),
                        document: documents.value(i).to_owned(),
                    },
                    vector.as_primitive::<Float32Type>().values().to_vec(),
                );
            }
        }
        Ok(pool)
    }

    fn insert(&mut self, trace: &PoolTrace, vector: Vec<f32>) {
        let at = self.vectors.len();
        self.vectors.push(vector);
        self.by_trace.insert(trace.key(), at);
        self.by_prompts
            .entry(key(&[&trace.session_id, &trace.prompts]))
            .or_insert(at);
    }

    pub fn len(&self) -> usize {
        self.vectors.len()
    }

    /// Where the embedding of `trace`, whose document is `document`, comes from.
    pub fn embedding(&self, trace: &Trace<'_>, document: &str) -> Embedding<'_> {
        let Some(session) = played_from(&trace.prompt().root_session_id) else {
            return Embedding::Embed;
        };
        let prompts = trace.prompts();
        let found = self
            .by_trace
            .get(&key(&[session, &prompts, document]))
            .or_else(|| self.by_prompts.get(&key(&[session, &prompts])));
        match found {
            Some(&at) => Embedding::Pool(&self.vectors[at]),
            None => Embedding::Missing,
        }
    }
}

/// Embed each trace of the replay pool that `pool_traces` lacks, creating the table if it is
/// missing.
pub async fn embed_pool(client: &Client, project: &str, embedder: &Embedder) -> Result<()> {
    let mut traces = {
        let replay = Replay::open(client, project).await?;
        let mut traces = Vec::new();
        for session in replay.sessions() {
            traces.extend(session_traces(session)?);
        }
        traces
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
        "embed-pool: {pooled} pool traces, {} already in {POOL_TRACES}, {} to embed",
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

/// The traces of one pool session, played as its agent exports it, each outcome of a prompt once.
fn session_traces(session: &SessionExports) -> Result<Vec<PoolTrace>> {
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
        .filter(|trace| !trace.document.is_empty());
    let mut seen = HashSet::new();
    Ok(traces.filter(|trace| seen.insert(trace.key())).collect())
}

/// The pool traces `pool_traces` holds.
async fn known(table: &Table) -> Result<HashSet<Key>> {
    let mut known = HashSet::new();
    for batch in scan(table, &["source_session_id", "prompt", "document"]).await? {
        let sessions = strings(column(&batch, "source_session_id")?.as_ref())?;
        let prompts = strings(column(&batch, "prompt")?.as_ref())?;
        let documents = strings(column(&batch, "document")?.as_ref())?;
        known.extend(
            (0..batch.num_rows())
                .map(|i| key(&[sessions.value(i), prompts.value(i), documents.value(i)])),
        );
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
    fn a_played_copy_takes_the_pool_trace_it_copies() {
        let mut pool = PoolVectors::default();
        pool.insert(
            &pooled("continue", "continue\n\nTools: Bash"),
            vec![1.0, 0.0],
        );
        pool.insert(
            &pooled("continue", "continue\n\nTools: Edit"),
            vec![0.0, 1.0],
        );
        let prompt = |session: &str, text: &str| Row {
            root_session_id: session.to_owned(),
            session_id: session.to_owned(),
            is_top_level: true,
            kind: PROMPT.to_owned(),
            prompt_text: Some(text.to_owned()),
            ..Row::default()
        };
        let embedding = |row: &Row, document: &str| {
            let trace = Trace {
                id: String::new(),
                rows: vec![row],
                closed_ns: 0,
            };
            format!("{:?}", pool.embedding(&trace, document))
        };
        let played = prompt("s~r0p1g0k2", "continue");
        assert_eq!(
            embedding(&played, "continue\n\nTools: Edit"),
            "Pool([0.0, 1.0])"
        );
        // A copy that lost rows on the way takes an outcome of its prompts.
        assert_eq!(embedding(&played, "continue"), "Pool([1.0, 0.0])");
        assert_eq!(embedding(&prompt("s~r0p1g0k2", "stop"), "stop"), "Missing");
        assert_eq!(embedding(&prompt("s", "continue"), "continue"), "Embed");
    }
}
