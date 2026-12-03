//! Similarity search: the prompts nearest a phrase, and the sessions nearest a session.
//!
//! `embed_pool.py` embeds the pool once: `prompt_embeddings` holds a vector for each user prompt
//! and `session_embeddings` one for each session, keyed by the pool session's own ID, which the
//! live tables keep as `source_session_id`. Their Vector Indexes answer with the viewer's own
//! credentials. A phrase is embedded as a query with the model the pool was embedded with, Vertex
//! AI's `gemini-embedding-001`, as the service account the app runs as. A match leads to the
//! newest replay of its pool session in the last hour, which is nearly always there: every pool
//! session replays several times an hour.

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
use spiral::{ScanOptions, VectorIndex, VectorSearchOptions};

use crate::arrow_util::{column, i64_values, read_all, strings};
use crate::platform::{BRANCH, SESSIONS};
use crate::reads::{ROW_ID, expression, user_table};
use crate::server::{ApiError, AppState, query_int};
use crate::sessions::{Session, active_since, sessions};
use crate::snapshot::admit;

const PROMPT_INDEX: &str = "prompt_search";
const SESSION_INDEX: &str = "session_search";
const SESSION_EMBEDDINGS: &str = "session_embeddings";

const MODEL: &str = "gemini-embedding-001";
const DIMENSIONS: usize = 1024;
/// How far back a match looks for a replay of its pool session.
const REPLAY_WINDOW_MS: i64 = 60 * 60_000;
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

/// `GET /api/search/similar?q=&limit=`: the prompts nearest the phrase `q` in meaning.
pub async fn similar_prompts(
    State(state): State<AppState>,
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
    // The model call is paid for by the app: only a caller whose own credentials open the index
    // makes one.
    let index = user_index(&state, &headers, PROMPT_INDEX).await?;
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
            &["source_session_id", "session_seq", "text"],
            vec![],
        )
        .await?;
        let sources = strings(column(&rows, "source_session_id")?.as_ref())?;
        let seqs = i64_values(column(&rows, "session_seq")?.as_ref())?;
        let texts = strings(column(&rows, "text")?.as_ref())?;
        let distances = column(&rows, DISTANCE_COLUMN)?
            .as_primitive::<Float64Type>()
            .clone();
        let mut seen = HashSet::new();
        let found: Vec<(String, Option<i64>, String, f64)> = (0..rows.num_rows())
            .filter(|&i| seen.insert(collapsed(texts.value(i))))
            .take(limit)
            .map(|i| {
                (
                    sources.value(i).to_owned(),
                    seqs[i],
                    texts.value(i).to_owned(),
                    distances.value(i),
                )
            })
            .collect();
        Ok::<_, anyhow::Error>(found)
    };
    let found = read.await.map_err(ApiError::internal)?;
    let replays = latest_replays(&state, &headers).await?;
    let mut shown = serde_json::Map::new();
    let matches: Vec<Value> = found
        .into_iter()
        .map(|(source, seq, text, distance)| {
            let replay = replays.get(&source);
            if let Some(session) = replay {
                shown.insert(session.id.clone(), session.json());
            }
            json!({
                "sessionId": replay.map(|s| s.id.as_str()),
                "sourceSessionId": source,
                "seq": seq,
                "snippet": snippet(&text),
                "score": score(distance),
            })
        })
        .collect();
    Ok(Json(json!({ "matches": matches, "sessions": shown })))
}

/// `GET /api/sessions/{session_id}/similar`: the sessions nearest this one, each pool session once.
pub async fn similar_sessions(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let replays = latest_replays(&state, &headers).await?;
    let source = match replays.values().find(|s| s.id == session_id) {
        Some(session) => session.source.clone(),
        None => {
            let table = user_table(&state, &headers, SESSIONS).await?;
            let filter = expr::eq(expr::col("session_id"), expr::lit(session_id.as_str()));
            sessions(&table, filter)
                .await
                .map_err(ApiError::internal)?
                .into_iter()
                .next()
                .and_then(|s| s.source)
        }
    };
    let Some(source) = source else {
        return Ok(Json(json!({ "sessions": [] })));
    };
    let (embeddings, index) = tokio::try_join!(
        user_table(&state, &headers, SESSION_EMBEDDINGS),
        user_index(&state, &headers, SESSION_INDEX),
    )?;
    let read = async {
        let scan = embeddings
            .scan(ScanOptions {
                columns: Some(vec!["embedding".to_owned(), "text".to_owned()]),
                filter: Some(expression(expr::eq(
                    expr::col("source_session_id"),
                    expr::lit(source.as_str()),
                ))?),
                row_id_column: Some(ROW_ID.to_owned()),
                ..ScanOptions::default()
            })
            .await?;
        let own = read_all(scan).await?;
        if own.num_rows() == 0 {
            return Ok(Vec::new());
        }
        let own_text = collapsed(strings(column(&own, "text")?.as_ref())?.value(0));
        let own_row = i64_values(column(&own, ROW_ID)?.as_ref())?[0].map(|id| id as u64);
        let rows = neighbors(
            &index,
            vector(&own)?,
            SIMILAR_SESSIONS * 6,
            &["source_session_id", "title", "text"],
            own_row.into_iter().collect(),
        )
        .await?;
        let sources = strings(column(&rows, "source_session_id")?.as_ref())?;
        let titles = strings(column(&rows, "title")?.as_ref())?;
        let texts = strings(column(&rows, "text")?.as_ref())?;
        let distances = column(&rows, DISTANCE_COLUMN)?
            .as_primitive::<Float64Type>()
            .clone();
        // Checkpoints of one conversation share its document: show the conversation once.
        let mut seen = HashSet::from([own_text]);
        Ok::<_, anyhow::Error>(
            (0..rows.num_rows())
                .filter(|&i| sources.value(i) != source && seen.insert(collapsed(texts.value(i))))
                .take(SIMILAR_SESSIONS)
                .map(|i| {
                    let title = titles.is_valid(i).then(|| titles.value(i).to_owned());
                    (
                        sources.value(i).to_owned(),
                        title,
                        texts.value(i).to_owned(),
                        distances.value(i),
                    )
                })
                .collect(),
        )
    };
    let found: Vec<(String, Option<String>, String, f64)> =
        read.await.map_err(ApiError::internal)?;
    let similar: Vec<Value> = found
        .into_iter()
        .map(|(source, title, text, distance)| {
            json!({
                "session": replays.get(&source).map(Session::json),
                "sourceSessionId": source,
                "title": title,
                "snippet": snippet(&text),
                "score": score(distance),
            })
        })
        .collect();
    Ok(Json(json!({ "sessions": similar })))
}

/// The Vector Index `name`, opened with the caller's own credentials.
async fn user_index(
    state: &AppState,
    headers: &HeaderMap,
    name: &str,
) -> Result<VectorIndex, ApiError> {
    let caller = state.auth.caller(headers)?;
    let client = state.auth.client(&caller)?;
    let unreadable = |_| ApiError::new(404, format!("{name} is not readable"));
    client
        .project(&state.config.platform.project)
        .map_err(unreadable)?
        .vector_index(BRANCH, name)
        .await
        .map_err(unreadable)
}

/// The `limit` rows of `index` nearest `query`, with `columns`, distances and RowIDs.
async fn neighbors(
    index: &VectorIndex,
    query: Vec<f64>,
    limit: usize,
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

/// The newest top-level replay of each pool session in the last hour, by pool session ID.
async fn latest_replays(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<HashMap<String, Session>, ApiError> {
    let since_ms = chrono::Utc::now().timestamp_millis() - REPLAY_WINDOW_MS;
    let all = match state.snapshot.sessions_since(since_ms) {
        Some(all) => {
            admit(state, headers, &[SESSIONS]).await?;
            all
        }
        None => {
            let table = user_table(state, headers, SESSIONS).await?;
            sessions(&table, active_since(since_ms).map_err(ApiError::internal)?)
                .await
                .map_err(ApiError::internal)?
        }
    };
    Ok(newest_by_source(all))
}

fn newest_by_source(all: Vec<Session>) -> HashMap<String, Session> {
    let mut newest: HashMap<String, Session> = HashMap::new();
    for session in all.into_iter().filter(|s| s.parent.is_none()) {
        let Some(source) = session.source.clone() else {
            continue;
        };
        match newest.get(&source) {
            Some(held) if held.last_at >= session.last_at => {}
            _ => {
                newest.insert(source, session);
            }
        }
    }
    newest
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

    fn replay(id: &str, source: &str, last_at: i64, parent: Option<&str>) -> Session {
        Session {
            id: id.to_owned(),
            source: Some(source.to_owned()),
            last_at,
            parent: parent.map(str::to_owned),
            ..Session::default()
        }
    }

    #[test]
    fn a_pool_session_leads_to_its_newest_top_level_replay() {
        let newest = newest_by_source(vec![
            replay("a~p1", "a", 10, None),
            replay("a~p2", "a", 30, None),
            replay("a~p2:sub", "a", 40, Some("a~p2")),
            replay("b~p1", "b", 20, None),
        ]);
        assert_eq!(newest["a"].id, "a~p2");
        assert_eq!(newest["b"].id, "b~p1");
        assert_eq!(newest.len(), 2);
    }

    #[test]
    fn snippets_flatten_and_cut_long_text() {
        assert_eq!(snippet("fix\n  the   test"), "fix the test");
        let long = "word ".repeat(100);
        let cut = snippet(&long);
        assert!(cut.ends_with('…') && cut.chars().count() == SNIPPET_CHARS + 1);
        assert_eq!(collapsed("Fix  the\nTest"), "fix the test");
    }
}
