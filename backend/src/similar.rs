//! Similarity search: the prompts nearest a phrase, and the sessions nearest a session.
//!
//! It searches the live vector tables, which grow with the stream (see `vectors`): the Vector
//! Indexes over them answer with the viewer's own credentials, and an Automation refreshes each
//! every minute, so a search covers what arrived a minute or two ago. A phrase is embedded as a
//! query with the model the vectors came from, Vertex AI's `gemini-embedding-001`, as the service
//! account the app runs as.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use arrow_array::cast::AsArray;
use arrow_array::types::{Float32Type, Float64Type};
use arrow_array::{Array, RecordBatch};
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use reqwest_middleware::ClientWithMiddleware;
use serde_json::{Value, json};
use spiral::expr;
use spiral::scandal::vector::DISTANCE_COLUMN;
use spiral::{Expression, ScanOptions, VectorIndex, VectorSearchOptions};

use crate::arrow_util::{column, i64_values, read_all, strings};
use crate::platform::{
    BRANCH, PROMPT_VECTOR_INDEX, SESSION_VECTOR_INDEX, SESSION_VECTORS, SESSIONS,
};
use crate::projects::ProjectScope;
use crate::reads::{ROW_ID, expression, timestamp_literal, user_table};
use crate::server::{ApiError, AppState, query_int};
use crate::sessions::by_id;
use crate::snapshot::admit;

const MODEL: &str = "gemini-embedding-001";
const DIMENSIONS: usize = 1024;
const NS_PER_MS: i64 = 1_000_000;
/// How far back a search reaches unless it names a time: the last hour.
const WINDOW_MS: i64 = 60 * 60_000;
/// A match's text as the page shows it.
const SNIPPET_CHARS: usize = 280;
/// The longest phrase a search embeds.
const MAX_QUERY_CHARS: usize = 1_000;
const DEFAULT_PROMPTS: i64 = 30;
const MAX_PROMPTS: i64 = 60;
const SIMILAR_SESSIONS: usize = 6;

/// Embeds phrases as queries with Vertex AI.
pub struct Embedder {
    http: ClientWithMiddleware,
    url: String,
    /// A token from the environment, for a backend that runs outside Google Cloud.
    fixed_token: Option<String>,
    /// The metadata server's token and when to fetch the next.
    token: tokio::sync::Mutex<Option<(String, Instant)>>,
}

impl Embedder {
    /// The project and region default to the app's own; `AGENT_TRACES_VERTEX_TOKEN` stands in for
    /// the metadata server on a developer's machine (`gcloud auth print-access-token`).
    pub fn from_env() -> Result<Self> {
        let var =
            |name: &str, default: &str| std::env::var(name).unwrap_or_else(|_| default.to_owned());
        let project = var("AGENT_TRACES_VERTEX_PROJECT", "spiral-agent-traces");
        let region = var("AGENT_TRACES_VERTEX_REGION", "us-east4");
        Ok(Self {
            http: spiral::http::default_http_client()?,
            url: format!(
                "https://{region}-aiplatform.googleapis.com/v1/projects/{project}/locations/{region}/publishers/google/models/{MODEL}:predict"
            ),
            fixed_token: std::env::var("AGENT_TRACES_VERTEX_TOKEN")
                .ok()
                .filter(|t| !t.is_empty()),
            token: tokio::sync::Mutex::new(None),
        })
    }

    async fn bearer(&self) -> Result<String> {
        if let Some(token) = &self.fixed_token {
            return Ok(token.clone());
        }
        let mut held = self.token.lock().await;
        if let Some((token, refresh_at)) = held.as_ref()
            && Instant::now() < *refresh_at
        {
            return Ok(token.clone());
        }
        let issued: Value = self
            .http
            .get("http://metadata.google.internal/computeMetadata/v1/instance/service-accounts/default/token")
            .header("Metadata-Flavor", "Google")
            .send()
            .await
            .context("the metadata server issues no token")?
            .error_for_status()?
            .json()
            .await?;
        let token = issued["access_token"]
            .as_str()
            .ok_or_else(|| anyhow!("the metadata server's token has no access_token"))?
            .to_owned();
        let lifetime = issued["expires_in"].as_u64().unwrap_or(300);
        *held = Some((
            token.clone(),
            Instant::now() + Duration::from_secs(lifetime.saturating_sub(60)),
        ));
        Ok(token)
    }

    /// `text` as a unit vector for searching documents embedded for retrieval.
    pub async fn embed_query(&self, text: &str) -> Result<Vec<f64>> {
        let body = json!({
            "instances": [{ "content": text, "task_type": "RETRIEVAL_QUERY" }],
            "parameters": { "outputDimensionality": DIMENSIONS, "autoTruncate": true },
        });
        let response = self
            .http
            .post(&self.url)
            .bearer_auth(self.bearer().await?)
            .json(&body)
            .send()
            .await
            .context("Vertex AI did not answer")?;
        let status = response.status();
        let answer: Value = response.json().await?;
        if !status.is_success() {
            bail!(
                "Vertex AI answered {status}: {}",
                answer["error"]["message"]
            );
        }
        let values: Vec<f64> = answer["predictions"][0]["embeddings"]["values"]
            .as_array()
            .ok_or_else(|| anyhow!("Vertex AI returned no embedding"))?
            .iter()
            .filter_map(Value::as_f64)
            .collect();
        if values.len() != DIMENSIONS {
            bail!(
                "Vertex AI returned {} dimensions, not {DIMENSIONS}",
                values.len()
            );
        }
        Ok(unit(values))
    }
}

fn unit(values: Vec<f64>) -> Vec<f64> {
    let norm = values.iter().map(|v| v * v).sum::<f64>().sqrt();
    if norm == 0.0 {
        values
    } else {
        values.into_iter().map(|v| v / norm).collect()
    }
}

/// `GET /api/search/similar?q=&since_ms=&limit=`: the prompts since `since_ms` nearest the phrase
/// `q` in meaning, each prompt text once.
pub async fn similar_prompts(
    State(state): State<AppState>,
    scope: ProjectScope,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let q = query
        .get("q")
        .map(|q| q.trim().to_owned())
        .unwrap_or_default();
    match q.chars().count() {
        0..2 => return Err(ApiError::new(422, "Search for at least two characters.")),
        count if count > MAX_QUERY_CHARS => {
            return Err(ApiError::new(422, "Search for at most 1,000 characters."));
        }
        _ => {}
    }
    let limit = query_int(&query, "limit", DEFAULT_PROMPTS)?.clamp(1, MAX_PROMPTS) as usize;
    let since_ms = query_int(&query, "since_ms", now_ms() - WINDOW_MS)?;
    // The model call is paid for by the app: only a caller whose own credentials open the index
    // makes one.
    let index = user_index(&state, &headers, &scope.id, PROMPT_VECTOR_INDEX).await?;
    let vector = state
        .embedder
        .embed_query(&q)
        .await
        .map_err(ApiError::internal)?;
    let read = async {
        let rows = neighbors(
            &index,
            vector,
            limit * 3,
            Some(observed_since(since_ms)?),
            &["session_id", "observed_time", "text"],
            vec![],
        )
        .await?;
        let sessions = strings(column(&rows, "session_id")?.as_ref())?;
        let times = i64_values(column(&rows, "observed_time")?.as_ref())?;
        let texts = strings(column(&rows, "text")?.as_ref())?;
        let distances = column(&rows, DISTANCE_COLUMN)?
            .as_primitive::<Float64Type>()
            .clone();
        // Replays send the same prompts again: show each text once, where it ranked first.
        let mut seen = HashSet::new();
        let found: Vec<Value> = (0..rows.num_rows())
            .filter(|&i| sessions.is_valid(i) && seen.insert(collapsed(texts.value(i))))
            .take(limit)
            .map(|i| {
                json!({
                    "sessionId": sessions.value(i),
                    "at": times[i].map(|ns| ns.div_euclid(NS_PER_MS)),
                    "snippet": snippet(texts.value(i)),
                    "score": score(distances.value(i)),
                })
            })
            .collect();
        Ok::<_, anyhow::Error>(found)
    };
    let matches = read.await.map_err(ApiError::internal)?;
    let ids: HashSet<String> = matches
        .iter()
        .filter_map(|m| m["sessionId"].as_str().map(str::to_owned))
        .collect();
    let shown = sessions_by_id(&state, &scope, &headers, &ids, since_ms).await?;
    Ok(Json(json!({ "matches": matches, "sessions": shown })))
}

/// `GET /api/sessions/{session_id}/similar`: the sessions of the last hour nearest this one, each
/// recorded conversation once. A session has a vector from its first prompt on.
pub async fn similar_sessions(
    State(state): State<AppState>,
    scope: ProjectScope,
    headers: HeaderMap,
    Path((_, session_id)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    let since_ms = now_ms() - WINDOW_MS;
    let (vectors, index) = tokio::try_join!(
        user_table(&state, &headers, &scope.id, SESSION_VECTORS),
        user_index(&state, &headers, &scope.id, SESSION_VECTOR_INDEX),
    )?;
    let read = async {
        // `session_embeddings` keeps a bloom filter on `session_id`, so this reads few files.
        let scan = vectors
            .scan(ScanOptions {
                columns: Some(
                    ["embedding", "source_session_id", "text"]
                        .map(str::to_owned)
                        .to_vec(),
                ),
                filter: Some(expression(expr::eq(
                    expr::col("session_id"),
                    expr::lit(session_id.as_str()),
                ))?),
                row_id_column: Some(ROW_ID.to_owned()),
                ..ScanOptions::default()
            })
            .await?;
        let own = read_all(scan).await?;
        if own.num_rows() == 0 {
            return Ok(None);
        }
        let own_source = strings(column(&own, "source_session_id")?.as_ref())?
            .value(0)
            .to_owned();
        let own_text = collapsed(strings(column(&own, "text")?.as_ref())?.value(0));
        let own_row = i64_values(column(&own, ROW_ID)?.as_ref())?[0].map(|id| id as u64);
        let rows = neighbors(
            &index,
            vector(&own)?,
            SIMILAR_SESSIONS * 10,
            Some(observed_since(since_ms)?),
            &["session_id", "source_session_id", "title", "text"],
            own_row.into_iter().collect(),
        )
        .await?;
        let sessions = strings(column(&rows, "session_id")?.as_ref())?;
        let sources = strings(column(&rows, "source_session_id")?.as_ref())?;
        let titles = strings(column(&rows, "title")?.as_ref())?;
        let texts = strings(column(&rows, "text")?.as_ref())?;
        let distances = column(&rows, DISTANCE_COLUMN)?
            .as_primitive::<Float64Type>()
            .clone();
        // Replays of one recorded conversation, and checkpoints of it, share its vector: show
        // each conversation once, and none of this session's own.
        let mut seen_sources = HashSet::from([own_source]);
        let mut seen_texts = HashSet::from([own_text]);
        Ok::<_, anyhow::Error>(Some(
            (0..rows.num_rows())
                .filter(|&i| {
                    sessions.is_valid(i)
                        && seen_sources.insert(sources.value(i).to_owned())
                        && seen_texts.insert(collapsed(texts.value(i)))
                })
                .take(SIMILAR_SESSIONS)
                .map(|i| {
                    (
                        sessions.value(i).to_owned(),
                        titles.is_valid(i).then(|| titles.value(i).to_owned()),
                        texts.value(i).to_owned(),
                        distances.value(i),
                    )
                })
                .collect::<Vec<_>>(),
        ))
    };
    let Some(found) = read.await.map_err(ApiError::internal)? else {
        return Ok(Json(json!({ "sessions": [], "indexed": false })));
    };
    let ids: HashSet<String> = found.iter().map(|(id, ..)| id.clone()).collect();
    let shown = sessions_by_id(&state, &scope, &headers, &ids, since_ms).await?;
    let similar: Vec<Value> = found
        .into_iter()
        .map(|(id, title, text, distance)| {
            json!({
                "session": shown.get(&id),
                "sessionId": id,
                "title": title,
                "snippet": snippet(&text),
                "score": score(distance),
            })
        })
        .collect();
    Ok(Json(json!({ "sessions": similar, "indexed": true })))
}

/// The Vector Index `name` of Project `project`, opened with the caller's own credentials.
async fn user_index(
    state: &AppState,
    headers: &HeaderMap,
    project: &str,
    name: &str,
) -> Result<VectorIndex, ApiError> {
    let caller = state.auth.caller(headers)?;
    let client = state.auth.client(&caller)?;
    let unreadable = |_| ApiError::new(404, format!("{name} is not readable"));
    client
        .project(project)
        .map_err(unreadable)?
        .vector_index(BRANCH, name)
        .await
        .map_err(unreadable)
}

/// The `limit` rows of `index` that `filter` keeps nearest `query`, with `columns`, distances and
/// RowIDs.
async fn neighbors(
    index: &VectorIndex,
    query: Vec<f64>,
    limit: usize,
    filter: Option<Expression>,
    columns: &[&str],
    exclude_row_ids: Vec<u64>,
) -> Result<RecordBatch> {
    let columns: Vec<String> = columns.iter().map(|c| (*c).to_owned()).collect();
    let search = index
        .search(
            query,
            VectorSearchOptions {
                limit: u32::try_from(limit)?,
                columns: columns.clone(),
                exclude_row_ids,
                filter,
                ..VectorSearchOptions::default()
            },
        )
        .await?;
    // The neighbors come in rank order, with the columns the search already read.
    Ok(search.page(0..search.len(), columns).await?)
}

/// The first row's `embedding` as `f64`s.
fn vector(rows: &RecordBatch) -> Result<Vec<f64>> {
    let list = column(rows, "embedding")?.as_fixed_size_list();
    Ok(list
        .value(0)
        .as_primitive::<Float32Type>()
        .values()
        .iter()
        .map(|&v| f64::from(v))
        .collect())
}

/// What the summaries hold of the sessions `ids`, active since `since_ms`, by ID: from the demo's
/// snapshot when it holds that window, or read with the caller's credentials.
async fn sessions_by_id(
    state: &AppState,
    scope: &ProjectScope,
    headers: &HeaderMap,
    ids: &HashSet<String>,
    since_ms: i64,
) -> Result<serde_json::Map<String, Value>, ApiError> {
    if ids.is_empty() {
        return Ok(serde_json::Map::new());
    }
    if scope.is_demo
        && let Some(all) = state.snapshot.sessions_since(since_ms)
    {
        admit(state, headers, &[SESSIONS]).await?;
        return Ok(all
            .into_iter()
            .filter(|s| ids.contains(&s.id))
            .map(|s| (s.id.clone(), s.json()))
            .collect());
    }
    let table = user_table(state, headers, &scope.id, SESSIONS).await?;
    by_id(&table, ids).await.map_err(ApiError::internal)
}

/// Rows observed at or after `since_ms`.
fn observed_since(since_ms: i64) -> Result<Expression> {
    expression(expr::gt_eq(
        expr::col("observed_time"),
        timestamp_literal(since_ms.saturating_mul(NS_PER_MS))?,
    ))
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// `text` with runs of whitespace as one space, lowercased: the same text however it was spaced.
fn collapsed(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn snippet(text: &str) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match flat.char_indices().nth(SNIPPET_CHARS) {
        Some((cut, _)) => format!("{}…", &flat[..cut]),
        None => flat,
    }
}

/// Cosine similarity from cosine distance, as a share.
fn score(distance: f64) -> f64 {
    ((1.0 - distance) * 1000.0).round() / 1000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snippets_flatten_and_cut_long_text() {
        assert_eq!(snippet("fix\n  the   test"), "fix the test");
        let long = "word ".repeat(100);
        let cut = snippet(&long);
        assert!(cut.ends_with('…') && cut.chars().count() == SNIPPET_CHARS + 1);
        assert_eq!(collapsed("Fix  the\nTest"), "fix the test");
    }
}
