//! Live vector tables: the embedding of each user prompt and each session the replay streams.
//!
//! `embed_pool.py` embedded the pool once into `replay_pool_prompt_embeddings` and
//! `replay_pool_session_embeddings`. The roller attaches those vectors to the prompts of each range
//! of the live table it reads and appends them, with their live session IDs, to
//! `prompt_embeddings`: a row for each replayed prompt the pool has a vector for, which leaves out
//! harness context and utility commands. When a top-level replay reaches its session's first
//! embedded prompt, it also appends the session's vector to `session_embeddings`. Both grow with
//! the stream, as the tables of an app that embeds its traces as they arrive would, and an
//! Automation refreshes the Vector Index over each (see `setup`).

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::Result;
use arrow_array::{Array, ArrayRef, BooleanArray, RecordBatch, UInt32Array};
use arrow_schema::{DataType, Field, Schema, SchemaRef, TimeUnit};
use arrow_select::filter::filter_record_batch;
use arrow_select::take::take;
use spiral::{Client, ScanOptions};

use crate::arrow_util::{column, i64_values, read_all, strings};
use crate::events::PROMPT;
use crate::platform::{
    BRANCH, POOL_PROMPT_EMBEDDINGS, POOL_SESSION_EMBEDDINGS, PROMPT_VECTORS, SESSION_VECTORS,
};

/// The length of every vector, as `embed_pool.py` asked the model for.
pub const DIMENSIONS: i32 = 1024;

/// The live table's columns that a prompt's vector row copies, which the roller's read includes.
const PROMPT_COLUMNS: [&str; 7] = [
    "batch_seq",
    "session_id",
    "parent_session_id",
    "source_session_id",
    "sequence",
    "observed_time",
    "prompt_text",
];

fn embedding_type() -> DataType {
    DataType::FixedSizeList(
        Arc::new(Field::new("item", DataType::Float32, true)),
        DIMENSIONS,
    )
}

fn time_type() -> DataType {
    DataType::Timestamp(TimeUnit::Nanosecond, None)
}

pub fn prompt_vectors_schema() -> SchemaRef {
    let text = |name: &str| Field::new(name, DataType::Utf8, true);
    Arc::new(Schema::new(vec![
        Field::new("batch_seq", DataType::Int64, false),
        text("session_id"),
        text("parent_session_id"),
        text("source_session_id"),
        Field::new("sequence", DataType::Int64, true),
        Field::new("observed_time", time_type(), true),
        text("text"),
        Field::new("embedding", embedding_type(), false),
    ]))
}

pub fn session_vectors_schema() -> SchemaRef {
    let text = |name: &str| Field::new(name, DataType::Utf8, true);
    Arc::new(Schema::new(vec![
        Field::new("batch_seq", DataType::Int64, false),
        text("session_id"),
        text("source_session_id"),
        Field::new("observed_time", time_type(), true),
        text("title"),
        text("text"),
        Field::new("embedding", embedding_type(), false),
    ]))
}

/// The vector tables as `setup` creates them beside the rollups: name, schema, sort order and
/// the column a bloom filter covers.
pub fn tables() -> [(
    &'static str,
    SchemaRef,
    &'static [&'static str],
    Option<&'static str>,
); 2] {
    [
        (
            PROMPT_VECTORS,
            prompt_vectors_schema(),
            &["batch_seq", "session_id"],
            None,
        ),
        (
            SESSION_VECTORS,
            session_vectors_schema(),
            &["session_id", "batch_seq"],
            Some("session_id"),
        ),
    ]
}

/// The user prompts among `rows`, which the roller read from the live table, with the columns
/// their vector rows copy.
pub fn prompts_of(rows: &RecordBatch) -> Result<RecordBatch> {
    let kinds = strings(column(rows, "kind")?.as_ref())?;
    let texts = strings(column(rows, "prompt_text")?.as_ref())?;
    let keep: BooleanArray = (0..rows.num_rows())
        .map(|i| Some(kinds.is_valid(i) && kinds.value(i) == PROMPT && texts.is_valid(i)))
        .collect();
    let schema = rows.schema();
    let indices = PROMPT_COLUMNS
        .iter()
        .map(|name| schema.index_of(name))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(filter_record_batch(&rows.project(&indices)?, &keep)?)
}

/// The pool's vectors, held while the roller runs: about 110 MB.
pub struct PoolVectors {
    /// Each pool prompt's embedding.
    prompts: ArrayRef,
    /// The row of `prompts` of each pool session's prompt, by session and `session_seq`.
    prompt_rows: HashMap<(String, i64), u32>,
    /// Each pool session's title, text and embedding.
    sessions: RecordBatch,
    /// The row of `sessions` of each pool session, and the `session_seq` of its first embedded
    /// prompt, at which a replay appends the session's vector.
    session_rows: HashMap<String, (u32, i64)>,
}

impl PoolVectors {
    pub async fn load(client: &Client, project: &str) -> Result<Self> {
        let project = client.project(project)?;
        let read = |name: &'static str, columns: &'static [&'static str]| {
            let project = project.clone();
            async move {
                let table = project.table(BRANCH, name).await?;
                let scan = table
                    .scan(ScanOptions {
                        columns: Some(columns.iter().map(|c| (*c).to_owned()).collect()),
                        ..ScanOptions::default()
                    })
                    .await?;
                read_all(scan).await
            }
        };
        let (prompts, sessions) = tokio::try_join!(
            read(
                POOL_PROMPT_EMBEDDINGS,
                &["source_session_id", "session_seq", "embedding"]
            ),
            read(
                POOL_SESSION_EMBEDDINGS,
                &["source_session_id", "title", "text", "embedding"]
            ),
        )?;

        let sources = strings(column(&prompts, "source_session_id")?.as_ref())?;
        let seqs = i64_values(column(&prompts, "session_seq")?.as_ref())?;
        let mut prompt_rows = HashMap::new();
        let mut first_seq: HashMap<&str, i64> = HashMap::new();
        for (i, seq) in seqs.into_iter().enumerate() {
            let Some(seq) = seq.filter(|_| sources.is_valid(i)) else {
                continue;
            };
            let source = sources.value(i);
            prompt_rows.insert((source.to_owned(), seq), u32::try_from(i)?);
            let first = first_seq.entry(source).or_insert(seq);
            *first = (*first).min(seq);
        }

        let session_sources = strings(column(&sessions, "source_session_id")?.as_ref())?;
        let session_rows = (0..sessions.num_rows())
            .filter(|&i| session_sources.is_valid(i))
            .filter_map(|i| {
                let source = session_sources.value(i);
                let seq = *first_seq.get(source)?;
                Some(u32::try_from(i).map(|row| (source.to_owned(), (row, seq))))
            })
            .collect::<Result<_, _>>()?;
        Ok(Self {
            prompts: canonical(column(&prompts, "embedding")?)?,
            prompt_rows,
            sessions: RecordBatch::try_from_iter([
                ("title", Arc::clone(column(&sessions, "title")?)),
                ("text", Arc::clone(column(&sessions, "text")?)),
                ("embedding", canonical(column(&sessions, "embedding")?)?),
            ])?,
            session_rows,
        })
    }

    /// How many pool prompts and sessions have vectors.
    pub fn size(&self) -> (usize, usize) {
        (self.prompt_rows.len(), self.session_rows.len())
    }

    /// The rows to append for `prompts`, as `prompts_of` returns them: to `PROMPT_VECTORS`, one
    /// for each prompt the pool has a vector for; to `SESSION_VECTORS`, one for each top-level
    /// replay that reached its session's first embedded prompt.
    pub fn rows(&self, prompts: &RecordBatch) -> Result<(RecordBatch, RecordBatch)> {
        let sources = strings(column(prompts, "source_session_id")?.as_ref())?;
        let parents = strings(column(prompts, "parent_session_id")?.as_ref())?;
        let seqs = i64_values(column(prompts, "sequence")?.as_ref())?;
        let (mut prompt_at, mut prompt_from) = (Vec::new(), Vec::new());
        let (mut session_at, mut session_from) = (Vec::new(), Vec::new());
        for (i, seq) in seqs.into_iter().enumerate() {
            let Some(seq) = seq.filter(|_| sources.is_valid(i)) else {
                continue;
            };
            let source = sources.value(i);
            let at = u32::try_from(i)?;
            if let Some(&row) = self.prompt_rows.get(&(source.to_owned(), seq)) {
                prompt_at.push(at);
                prompt_from.push(row);
            }
            if parents.is_null(i)
                && let Some(&(row, first)) = self.session_rows.get(source)
                && first == seq
            {
                session_at.push(at);
                session_from.push(row);
            }
        }
        let prompt_at = UInt32Array::from(prompt_at);
        let session_at = UInt32Array::from(session_at);
        let session_from = UInt32Array::from(session_from);
        let live = |name: &str, at: &UInt32Array| -> Result<ArrayRef> {
            Ok(take(column(prompts, name)?.as_ref(), at, None)?)
        };
        let pool = |name: &str| -> Result<ArrayRef> {
            Ok(take(
                column(&self.sessions, name)?.as_ref(),
                &session_from,
                None,
            )?)
        };
        let prompt_rows = conform(
            prompt_vectors_schema(),
            vec![
                live("batch_seq", &prompt_at)?,
                live("session_id", &prompt_at)?,
                live("parent_session_id", &prompt_at)?,
                live("source_session_id", &prompt_at)?,
                live("sequence", &prompt_at)?,
                live("observed_time", &prompt_at)?,
                live("prompt_text", &prompt_at)?,
                take(self.prompts.as_ref(), &UInt32Array::from(prompt_from), None)?,
            ],
        )?;
        let session_rows = conform(
            session_vectors_schema(),
            vec![
                live("batch_seq", &session_at)?,
                live("session_id", &session_at)?,
                live("source_session_id", &session_at)?,
                live("observed_time", &session_at)?,
                pool("title")?,
                pool("text")?,
                pool("embedding")?,
            ],
        )?;
        Ok((prompt_rows, session_rows))
    }
}

/// `embedding` as `embedding_type`, whatever its list's item is named.
fn canonical(embedding: &ArrayRef) -> Result<ArrayRef> {
    Ok(arrow_cast::cast(embedding, &embedding_type())?)
}

/// `columns` as `schema`'s types, in its order.
fn conform(schema: SchemaRef, columns: Vec<ArrayRef>) -> Result<RecordBatch> {
    let columns = columns
        .iter()
        .zip(schema.fields())
        .map(|(values, field)| arrow_cast::cast(values, field.data_type()))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(RecordBatch::try_new(schema, columns)?)
}

#[cfg(test)]
mod tests {
    use arrow_array::builder::{FixedSizeListBuilder, Float32Builder};
    use arrow_array::cast::AsArray;
    use arrow_array::{Int64Array, StringArray, TimestampNanosecondArray};

    use super::*;

    fn vectors(values: &[f32]) -> ArrayRef {
        let mut builder = FixedSizeListBuilder::new(Float32Builder::new(), DIMENSIONS);
        for &value in values {
            builder.values().append_slice(&[value; DIMENSIONS as usize]);
            builder.append(true);
        }
        canonical(&(Arc::new(builder.finish()) as ArrayRef)).unwrap()
    }

    /// Pool session `s` has prompts at seqs 3 and 7, with vectors 1 and 2.
    fn pool() -> PoolVectors {
        PoolVectors {
            prompts: vectors(&[1.0, 2.0]),
            prompt_rows: HashMap::from([(("s".to_owned(), 3), 0), (("s".to_owned(), 7), 1)]),
            sessions: RecordBatch::try_from_iter([
                (
                    "title",
                    Arc::new(StringArray::from(vec![Some("Fix CI")])) as ArrayRef,
                ),
                (
                    "text",
                    Arc::new(StringArray::from(vec!["Fix CI\n\nmake the build pass"])),
                ),
                ("embedding", vectors(&[9.0])),
            ])
            .unwrap(),
            session_rows: HashMap::from([("s".to_owned(), (0, 3))]),
        }
    }

    fn prompts(rows: &[(&str, Option<&str>, i64)]) -> RecordBatch {
        let n = rows.len();
        RecordBatch::try_from_iter([
            (
                "batch_seq",
                Arc::new(Int64Array::from(vec![5; n])) as ArrayRef,
            ),
            (
                "session_id",
                Arc::new(StringArray::from_iter_values(rows.iter().map(|r| r.0))),
            ),
            (
                "parent_session_id",
                Arc::new(StringArray::from_iter(rows.iter().map(|r| r.1))),
            ),
            (
                "source_session_id",
                Arc::new(StringArray::from(vec!["s"; n])),
            ),
            (
                "sequence",
                Arc::new(Int64Array::from_iter_values(rows.iter().map(|r| r.2))),
            ),
            (
                "observed_time",
                Arc::new(TimestampNanosecondArray::from(vec![42; n])),
            ),
            (
                "prompt_text",
                Arc::new(StringArray::from(vec!["a prompt"; n])),
            ),
        ])
        .unwrap()
    }

    #[test]
    fn replayed_prompts_take_their_pool_vectors_and_a_first_prompt_its_sessions() {
        let (prompt_rows, session_rows) = pool()
            .rows(&prompts(&[
                ("s~p1", None, 3),
                ("s~p1", None, 5),
                ("s~p1", None, 7),
                ("s~p1:sub", Some("s~p1"), 3),
            ]))
            .unwrap();
        // Seq 5 has no pool vector: harness context, say.
        assert_eq!(prompt_rows.num_rows(), 3);
        let first = prompt_rows
            .column_by_name("embedding")
            .unwrap()
            .as_fixed_size_list()
            .value(0);
        assert_eq!(
            first
                .as_primitive::<arrow_array::types::Float32Type>()
                .value(0),
            1.0
        );
        // Only the top-level replay's first prompt appends the session, not its subagent's.
        assert_eq!(session_rows.num_rows(), 1);
        let sessions =
            strings(session_rows.column_by_name("session_id").unwrap().as_ref()).unwrap();
        assert_eq!(sessions.value(0), "s~p1");
        let titles = strings(session_rows.column_by_name("title").unwrap().as_ref()).unwrap();
        assert_eq!(titles.value(0), "Fix CI");
    }
}
