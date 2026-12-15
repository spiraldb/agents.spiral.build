//! Search over traces (`traces`): a question finds the turns that did what it asks, by meaning
//! and by its words.
//!
//! `GET /traces?q=` embeds the question and searches the traces' Vector Index within the page's
//! range, agent, person and repository. It also reads the newest traces whose document holds every
//! word of the question, which finds exact names the embedding blurs and the traces the index has
//! not taken in yet: a refresh adds them every few minutes. It ranks the two lists together by
//! reciprocal rank fusion. Traces that ask the same prompts fold into the best ranked of them,
//! which counts them: people ask the same thing again, and the replay plays each pool session many
//! times. `GET /traces/{id}` reads one trace, and `GET /traces/{id}/similar` the traces nearest it
//! by meaning, in any range, that ask something else.

use std::collections::HashMap;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use arrow_array::cast::AsArray;
use arrow_array::types::Float32Type;
use arrow_array::{Array, RecordBatch, StringArray};
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use serde::Serialize;
use serde_json::{Value, json};
use spiral::emit::{Emit, SortKey, TopK};
use spiral::expr::{self, Expr};
use spiral::{BranchHead, Error, ScanOptions, Table, VectorSearchOptions};

use crate::arrow_util::{column, i64_values, plain_batch, read_all, strings};
use crate::events::PROMPT;
use crate::log;
use crate::platform::{LIVE, has_table};
use crate::projects::ProjectScope;
use crate::reads::{SCAN_LANES, expression, read_head, table_at};
use crate::selection::{Selection, contains};
use crate::server::{ApiError, AppState};
use crate::traces::{TRACE_VECTOR_INDEX, TRACES, newest};

/// The nearest traces the Vector Index returns, and the newest the word search reads, before the
/// two are ranked together and folded.
const CANDIDATES: u32 = 200;
/// Traces a search answers with, and the similar traces of one, once folded.
const RESULTS: usize = 30;
const SIMILAR: usize = 10;
/// Reciprocal rank fusion's constant: the larger, the less a top rank outweighs the next.
const FUSION_K: f64 = 60.0;
/// Characters of a question that are searched, and the most of its words that must match.
const QUESTION_CHARS: usize = 1_000;
const MOST_WORDS: usize = 8;
/// Characters of a trace's prompts and answer that a result carries.
const SHOWN_CHARS: usize = 400;
/// The columns of a trace that a result shows.
const SHOWN: [&str; 11] = [
    "trace_id",
    "root_session_id",
    "agent",
    "user_id",
    "repo",
    "started_at",
    "ended_at",
    "prompt",
    "response",
    "tool_calls",
    "tool_failures",
];

/// A trace as a search answers it, its times in milliseconds.
#[derive(Debug, Serialize)]
struct Found {
    trace_id: String,
    root_session_id: String,
    agent: Option<String>,
    user_id: Option<String>,
    repo: Option<String>,
    started_at: i64,
    ended_at: i64,
    prompt: String,
    response: Option<String>,
    tool_calls: i64,
    tool_failures: i64,
    /// Whether it is among the question's nearest by meaning, and whether its document holds
    /// every word of the question.
    by_meaning: bool,
    by_words: bool,
    /// How many of the ranked traces ask its prompts, itself included.
    alike: usize,
}

/// `GET /traces?q=&from_ms=&to_ms=&agent=&user=&repo=`: the traces that ended in the range and do
/// what `q` asks, best first.
pub async fn search(
    State(state): State<AppState>,
    scope: ProjectScope,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let question: String = query
        .get("q")
        .map(|q| q.trim())
        .filter(|q| !q.is_empty())
        .ok_or_else(|| ApiError::new(422, "q names what to search for"))?
        .chars()
        .take(QUESTION_CHARS)
        .collect();
    let selection = Selection::from_query(&query, None)?;
    let head = demo_head(&state, &headers, &scope).await?;
    let in_selection = selection
        .filter_from("ended_at", selection.from_ms)
        .map_err(ApiError::internal)?;
    let indexed = indexed(&head, &in_selection).await.unwrap_or_else(|error| {
        log!("The trace lookup failed. Prompt search will run. {error:#}");
        None
    });
    if let Some(traces) = indexed {
        let semantic = nearest(
            &head,
            state.embedder.embed_query(&question),
            in_selection.clone(),
        );
        let (meaning, words) = tokio::join!(
            tokio::time::timeout(Duration::from_secs(5), semantic),
            newest_with_words(&traces, in_selection, &question)
        );
        let meaning = meaning
            .context("The vector search timed out.")
            .and_then(|r| r);
        return combine(meaning, words)
            .map(Json)
            .map_err(ApiError::internal);
    }

    // A new demo or a historical interval can lack traces.
    let events = table_at(&head, LIVE).await?;
    let prompts = prompt_matches(&events, &selection, &question)
        .await
        .map_err(ApiError::internal)?;
    Ok(Json(
        json!({ "mode": "prompts", "traces": folded(prompts, RESULTS) }),
    ))
}

async fn demo_head(
    state: &AppState,
    headers: &HeaderMap,
    scope: &ProjectScope,
) -> Result<BranchHead, ApiError> {
    if !scope.is_demo {
        return Err(ApiError::new(404, "Not Found"));
    }
    read_head(state, headers, &scope.id).await
}

async fn indexed(head: &BranchHead, filter: &Expr) -> Result<Option<Table>> {
    if !has_table(head, TRACES).await? {
        return Ok(None);
    }
    let table = head.table(TRACES).await?;
    Ok(newest(&table, "ended_at", Some(filter.clone()))
        .await?
        .map(|_| table))
}

fn combine(meaning: Result<Vec<Found>>, words: Result<Vec<Found>>) -> Result<Value> {
    let (mode, ranked) = match (meaning, words) {
        (Ok(semantic), Ok(literal)) => ("hybrid", fused(semantic, literal)),
        (Err(_), Ok(literal)) => {
            log!("The vector search failed. The response contains word matches only.");
            ("words", literal)
        }
        (Ok(semantic), Err(_)) => {
            log!("The word search failed. The response contains semantic matches only.");
            ("semantic", semantic)
        }
        (Err(_), Err(error)) => return Err(error.context("Both search methods failed.")),
    };
    Ok(json!({ "mode": mode, "traces": folded(ranked, RESULTS) }))
}

/// `GET /traces/{id}`: the trace.
pub async fn trace(
    State(state): State<AppState>,
    scope: ProjectScope,
    headers: HeaderMap,
    Path((_, trace_id)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    let head = demo_head(&state, &headers, &scope).await?;
    let traces = table_at(&head, TRACES).await?;
    let mut found = found_in(&read_trace(&traces, &trace_id, &SHOWN).await?)
        .map_err(ApiError::internal)?
        .into_iter()
        .next()
        .ok_or_else(|| ApiError::new(404, format!("no trace {trace_id}")))?;
    found.clip();
    Ok(Json(json!(found)))
}

/// `GET /traces/{id}/similar`: the traces nearest the trace by meaning, in any range, that ask
/// something else, nearest first.
pub async fn similar(
    State(state): State<AppState>,
    scope: ProjectScope,
    headers: HeaderMap,
    Path((_, trace_id)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    let head = demo_head(&state, &headers, &scope).await?;
    let traces = table_at(&head, TRACES).await?;
    let row = read_trace(&traces, &trace_id, &["prompt", "embedding"]).await?;
    if row.num_rows() == 0 {
        return Err(ApiError::new(404, format!("no trace {trace_id}")));
    }
    let (prompt, vector) = prompt_and_embedding(&row).map_err(ApiError::internal)?;
    let asks_else = expr::not_eq(expr::col("prompt"), expr::lit(prompt.as_str()));
    let found = nearest(&head, async { Ok(vector) }, asks_else)
        .await
        .map_err(ApiError::internal)?;
    Ok(Json(json!({ "traces": folded(found, SIMILAR) })))
}

/// Resolve the index before the first request to Vertex AI.
async fn nearest(
    head: &BranchHead,
    vector: impl Future<Output = Result<Vec<f32>>>,
    filter: Expr,
) -> Result<Vec<Found>> {
    let index = match head.snapshot().vector_index(TRACE_VECTOR_INDEX).await {
        Ok(index) => index,
        Err(Error::NotFound(_)) => return Err(anyhow!("The vector index is unavailable.")),
        Err(error) => return Err(error.into()),
    };
    let columns: Vec<String> = SHOWN.map(str::to_owned).to_vec();
    let neighbors = index
        .search(
            vector.await?.into_iter().map(f64::from).collect(),
            VectorSearchOptions {
                limit: CANDIDATES,
                filter: Some(expression(filter)?),
                columns: columns.clone(),
                ..VectorSearchOptions::default()
            },
        )
        .await?;
    let page = neighbors.page(0..neighbors.len(), columns).await?;
    let mut found = found_in(&plain_batch(&page)?)?;
    for trace in &mut found {
        trace.by_meaning = true;
    }
    Ok(found)
}

/// The newest traces among those `filter` keeps whose document holds every word of `question`,
/// whatever their case.
async fn newest_with_words(traces: &Table, filter: Expr, question: &str) -> Result<Vec<Found>> {
    let batch = matches_in(traces, &SHOWN, filter, "document", "ended_at", question).await?;
    let mut found = found_in(&batch)?;
    for trace in &mut found {
        trace.by_words = true;
    }
    Ok(found)
}

/// Search top-level prompts directly if the selected interval lacks indexed turns.
async fn prompt_matches(
    events: &Table,
    selection: &Selection,
    question: &str,
) -> Result<Vec<Found>> {
    let filter = expr::and_collect([
        selection.filter()?,
        expr::eq(expr::col("kind"), expr::lit(PROMPT)),
        expr::is_null(expr::col("parent_session_id")),
        expr::is_not_null(expr::col("root_session_id")),
    ])
    .expect("the selection has a time range");
    let columns = [
        "root_session_id",
        "observed_time",
        "event_time",
        "agent",
        "user_id",
        "repo",
        "prompt_text",
    ];
    let batch = matches_in(
        events,
        &columns,
        filter,
        "prompt_text",
        "observed_time",
        question,
    )
    .await?;
    prompts_in(&batch)
}

fn prompts_in(batch: &RecordBatch) -> Result<Vec<Found>> {
    let text = |name: &str| strings(column(batch, name)?.as_ref());
    let roots = text("root_session_id")?;
    let prompts = text("prompt_text")?;
    let agents = text("agent")?;
    let users = text("user_id")?;
    let repos = text("repo")?;
    let observed = i64_values(column(batch, "observed_time")?.as_ref())?;
    let happened = i64_values(column(batch, "event_time")?.as_ref())?;
    Ok((0..batch.num_rows())
        .filter_map(|i| {
            let at = happened[i].or(observed[i])? / 1_000_000;
            let optional = |a: &StringArray| a.is_valid(i).then(|| a.value(i).to_owned());
            Some(Found {
                trace_id: format!("{}@{at}", roots.value(i)),
                root_session_id: roots.value(i).to_owned(),
                agent: optional(&agents),
                user_id: optional(&users),
                repo: optional(&repos),
                started_at: at,
                ended_at: at,
                prompt: prompts.value(i).to_owned(),
                response: None,
                tool_calls: 0,
                tool_failures: 0,
                by_words: true,
                by_meaning: false,
                alike: 1,
            })
        })
        .collect())
}

async fn matches_in(
    table: &Table,
    columns: &[&str],
    filter: Expr,
    text: &str,
    time: &str,
    question: &str,
) -> Result<RecordBatch> {
    let has_words = expr::and_collect(
        words(question)
            .into_iter()
            .map(|word| contains(expr::col(text), word)),
    )
    .context("The query needs a word.")?;
    let scan = table
        .scan(ScanOptions {
            columns: Some(columns.iter().map(|c| (*c).to_owned()).collect()),
            filter: Some(expression(expr::and(filter, has_words))?),
            emit: Some(Emit::TopK(TopK {
                k: CANDIDATES,
                keys: vec![SortKey {
                    column: time.to_owned(),
                    descending: Some(true),
                    nulls_first: None,
                }],
            })),
            max_streams: Some(SCAN_LANES),
            ..ScanOptions::default()
        })
        .await?;
    read_all(scan).await
}

/// The distinct words of `question`, the first `MOST_WORDS` of them.
fn words(question: &str) -> Vec<&str> {
    let mut words: Vec<&str> = Vec::new();
    for word in question.split_whitespace() {
        if words.len() == MOST_WORDS {
            break;
        }
        if !words.iter().any(|seen| seen.eq_ignore_ascii_case(word)) {
            words.push(word);
        }
    }
    words
}

/// The rows of trace `trace_id`, of `columns`.
async fn read_trace(
    traces: &Table,
    trace_id: &str,
    columns: &[&str],
) -> Result<RecordBatch, ApiError> {
    let scan = traces
        .scan(ScanOptions {
            columns: Some(columns.iter().map(|c| (*c).to_owned()).collect()),
            filter: Some(
                expression(expr::eq(expr::col("trace_id"), expr::lit(trace_id)))
                    .map_err(ApiError::internal)?,
            ),
            ..ScanOptions::default()
        })
        .await
        .map_err(ApiError::internal)?;
    read_all(scan).await.map_err(ApiError::internal)
}

fn prompt_and_embedding(row: &RecordBatch) -> Result<(String, Vec<f32>)> {
    let prompt = strings(column(row, "prompt")?.as_ref())?
        .value(0)
        .to_owned();
    let embeddings = column(row, "embedding")?
        .as_fixed_size_list_opt()
        .context("traces.embedding is not a fixed-size list")?;
    let vector = embeddings.value(0);
    Ok((
        prompt,
        vector.as_primitive::<Float32Type>().values().to_vec(),
    ))
}

/// `by_meaning` and `by_words`, each best first, as one list ranked by reciprocal rank fusion:
/// each list a trace is in adds `1 / (FUSION_K + its rank there)`.
fn fused(by_meaning: Vec<Found>, by_words: Vec<Found>) -> Vec<Found> {
    let mut scored: HashMap<String, (f64, Found)> = HashMap::new();
    for list in [by_meaning, by_words] {
        for (rank, found) in list.into_iter().enumerate() {
            let (by_meaning, by_words) = (found.by_meaning, found.by_words);
            let (total, kept) = scored.entry(found.trace_id.clone()).or_insert((0.0, found));
            *total += 1.0 / (FUSION_K + rank as f64 + 1.0);
            kept.by_meaning |= by_meaning;
            kept.by_words |= by_words;
        }
    }
    let mut ranked: Vec<(f64, Found)> = scored.into_values().collect();
    ranked.sort_by(|(a, x), (b, y)| b.total_cmp(a).then(y.ended_at.cmp(&x.ended_at)));
    ranked.into_iter().map(|(_, found)| found).collect()
}

/// The first `most` of `ranked` that ask prompts no better ranked one asks, each counting those
/// that ask its prompts, and clipped to what a result shows.
fn folded(ranked: Vec<Found>, most: usize) -> Vec<Found> {
    let mut kept: Vec<Found> = Vec::new();
    let mut by_prompt: HashMap<String, usize> = HashMap::new();
    for found in ranked {
        match by_prompt.get(&found.prompt) {
            Some(&i) => kept[i].alike += 1,
            None => {
                by_prompt.insert(found.prompt.clone(), kept.len());
                kept.push(found);
            }
        }
    }
    kept.truncate(most);
    for found in &mut kept {
        found.clip();
    }
    kept
}

impl Found {
    fn clip(&mut self) {
        clip(&mut self.prompt);
        if let Some(response) = &mut self.response {
            clip(response);
        }
    }
}

fn clip(text: &mut String) {
    if let Some((cut, _)) = text.char_indices().nth(SHOWN_CHARS) {
        text.truncate(cut);
    }
}

/// The traces of `batch`, a read of `SHOWN`.
fn found_in(batch: &RecordBatch) -> Result<Vec<Found>> {
    let text = |name: &str| strings(column(batch, name)?.as_ref());
    let int = |name: &str| i64_values(column(batch, name)?.as_ref());
    let (ids, roots, agents, users, repos) = (
        text("trace_id")?,
        text("root_session_id")?,
        text("agent")?,
        text("user_id")?,
        text("repo")?,
    );
    let (prompts, responses) = (text("prompt")?, text("response")?);
    let (started, ended) = (int("started_at")?, int("ended_at")?);
    let (calls, failures) = (int("tool_calls")?, int("tool_failures")?);
    let optional =
        |values: &StringArray, i: usize| values.is_valid(i).then(|| values.value(i).to_owned());
    let ms = |values: &[Option<i64>], i: usize| -> Result<i64> {
        values[i]
            .map(|ns| ns / 1_000_000)
            .ok_or_else(|| anyhow!("a trace lacks a time"))
    };
    (0..batch.num_rows())
        .map(|i| {
            Ok(Found {
                trace_id: ids.value(i).to_owned(),
                root_session_id: roots.value(i).to_owned(),
                agent: optional(&agents, i),
                user_id: optional(&users, i),
                repo: optional(&repos, i),
                started_at: ms(&started, i)?,
                ended_at: ms(&ended, i)?,
                prompt: prompts.value(i).to_owned(),
                response: optional(&responses, i),
                tool_calls: calls[i].unwrap_or(0),
                tool_failures: failures[i].unwrap_or(0),
                by_meaning: false,
                by_words: false,
                alike: 1,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(id: &str, prompt: &str) -> Found {
        Found {
            trace_id: id.to_owned(),
            root_session_id: format!("{id}-session"),
            agent: None,
            user_id: None,
            repo: None,
            started_at: 0,
            ended_at: 0,
            prompt: prompt.to_owned(),
            response: None,
            tool_calls: 0,
            tool_failures: 0,
            by_meaning: false,
            by_words: false,
            alike: 1,
        }
    }

    #[test]
    fn a_failure_preserves_matches_from_the_other_method() {
        let failure = || Err(anyhow!("unavailable"));
        let hits = || Ok(vec![found("a", "fix tests")]);
        for (mode, result) in [
            ("words", combine(failure(), hits())),
            ("semantic", combine(hits(), failure())),
            ("hybrid", combine(hits(), hits())),
        ] {
            let response = result.unwrap();
            assert_eq!(response["mode"], mode);
            assert_eq!(response["traces"][0]["trace_id"], "a");
        }
        assert!(combine(failure(), failure()).is_err());
    }

    #[test]
    fn a_prompt_uses_the_event_time_or_its_arrival_for_the_transcript() {
        use arrow_array::{ArrayRef, TimestampNanosecondArray};
        use std::sync::Arc;
        let text = |value: &str| -> ArrayRef { Arc::new(StringArray::from(vec![value, value])) };
        let batch = RecordBatch::try_from_iter([
            ("root_session_id", text("root")),
            ("prompt_text", text("fix tests")),
            ("agent", text("codex")),
            ("repo", text("demo")),
            ("user_id", text("user")),
            (
                "observed_time",
                Arc::new(TimestampNanosecondArray::from(vec![10_000_000, 20_000_000])) as ArrayRef,
            ),
            (
                "event_time",
                Arc::new(TimestampNanosecondArray::from(vec![Some(9_000_000), None])) as ArrayRef,
            ),
        ])
        .unwrap();
        let hits = prompts_in(&batch).unwrap();
        assert_eq!((hits[0].started_at, hits[1].started_at), (9, 20));
        assert_eq!(hits[0].root_session_id, "root");
        assert_eq!(folded(hits, RESULTS)[0].alike, 2);
    }

    #[test]
    fn a_trace_found_both_ways_ranks_first_and_traces_asking_alike_fold() {
        let meaning = |id, prompt| Found {
            by_meaning: true,
            ..found(id, prompt)
        };
        let by_meaning = vec![
            meaning("a", "fix the flaky test"),
            meaning("b", "rename the crate"),
            meaning("c", "fix the flaky test"),
        ];
        let by_words = vec![Found {
            by_words: true,
            ..found("b", "rename the crate")
        }];
        let results = folded(fused(by_meaning, by_words), RESULTS);
        let shown: Vec<(&str, usize, bool, bool)> = results
            .iter()
            .map(|f| (f.trace_id.as_str(), f.alike, f.by_meaning, f.by_words))
            .collect();
        assert_eq!(shown, [("b", 1, true, true), ("a", 2, true, false)]);
    }
}
