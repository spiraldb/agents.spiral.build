//! Embeddings from Vertex AI's `gemini-embedding-001` of traces' documents (`traces`) and of the
//! questions that search them, as the service account the app runs as.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use arrow_array::ArrayRef;
use arrow_array::builder::{FixedSizeListBuilder, Float32Builder};
use arrow_schema::{DataType, Field};
use reqwest_middleware::ClientWithMiddleware;
use serde_json::{Value, json};

const MODEL: &str = "gemini-embedding-001";
/// The length the model's embeddings are cut to; it is trained so a prefix keeps their meaning.
pub const DIMENSIONS: usize = 768;
/// The most texts, and characters across them, one request embeds.
const BATCH_TEXTS: usize = 64;
const BATCH_CHARS: usize = 40_000;

/// What a text is embedded as: the model places a question near the documents that answer it.
#[derive(Clone, Copy)]
enum Task {
    Document,
    Query,
}

impl Task {
    fn name(self) -> &'static str {
        match self {
            Self::Document => "RETRIEVAL_DOCUMENT",
            Self::Query => "RETRIEVAL_QUERY",
        }
    }
}

/// The type of a column of embeddings.
pub fn embedding_type() -> DataType {
    DataType::FixedSizeList(
        Arc::new(Field::new("item", DataType::Float32, true)),
        DIMENSIONS as i32,
    )
}

/// `vectors` as a column of `embedding_type`.
pub fn embedding_column(vectors: &[Vec<f32>]) -> ArrayRef {
    let mut embeddings = FixedSizeListBuilder::new(Float32Builder::new(), DIMENSIONS as i32)
        .with_field(Arc::new(Field::new("item", DataType::Float32, true)));
    for vector in vectors {
        embeddings.values().append_slice(vector);
        embeddings.append(true);
    }
    Arc::new(embeddings.finish())
}

/// Embeds texts with Vertex AI.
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

    /// `texts` as unit vectors to be searched, in order.
    pub async fn embed_documents(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        let mut vectors = Vec::with_capacity(texts.len());
        for batch in batches(texts) {
            vectors.extend(self.embed(batch, Task::Document).await?);
        }
        Ok(vectors)
    }

    /// `query` as a unit vector to search documents with.
    pub async fn embed_query(&self, query: &str) -> Result<Vec<f32>> {
        self.embed(&[query.to_owned()], Task::Query)
            .await?
            .pop()
            .ok_or_else(|| anyhow!("Vertex AI returned no embedding"))
    }

    async fn embed(&self, texts: &[String], task: Task) -> Result<Vec<Vec<f32>>> {
        let instances: Vec<Value> = texts
            .iter()
            .map(|text| json!({ "content": text, "task_type": task.name() }))
            .collect();
        let body = json!({
            "instances": instances,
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
        let predictions = answer["predictions"]
            .as_array()
            .filter(|predictions| predictions.len() == texts.len())
            .ok_or_else(|| anyhow!("Vertex AI returned no embedding for some texts"))?;
        predictions
            .iter()
            .map(|prediction| {
                let values: Vec<f32> = prediction["embeddings"]["values"]
                    .as_array()
                    .ok_or_else(|| anyhow!("Vertex AI returned no embedding"))?
                    .iter()
                    .filter_map(Value::as_f64)
                    .map(|value| value as f32)
                    .collect();
                if values.len() != DIMENSIONS {
                    bail!(
                        "Vertex AI returned {} dimensions, not {DIMENSIONS}",
                        values.len()
                    );
                }
                Ok(unit(values))
            })
            .collect()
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
}

/// `texts` in runs that one request embeds.
fn batches(texts: &[String]) -> impl Iterator<Item = &[String]> {
    let mut start = 0;
    std::iter::from_fn(move || {
        if start == texts.len() {
            return None;
        }
        let mut end = start;
        let mut chars = 0;
        while end < texts.len()
            && end - start < BATCH_TEXTS
            && (end == start || chars + texts[end].len() <= BATCH_CHARS)
        {
            chars += texts[end].len();
            end += 1;
        }
        let batch = &texts[start..end];
        start = end;
        Some(batch)
    })
}

/// The model returns unit vectors only at its full length; cut ones are scaled back to one.
fn unit(values: Vec<f32>) -> Vec<f32> {
    let norm = values.iter().map(|v| v * v).sum::<f32>().sqrt();
    if norm == 0.0 {
        values
    } else {
        values.into_iter().map(|v| v / norm).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batches_hold_at_most_their_texts_and_characters_but_always_one_text() {
        let texts: Vec<String> = [30_000, 20_000, 50_000, 10, 10]
            .iter()
            .map(|&n| "x".repeat(n))
            .collect();
        let sizes: Vec<usize> = batches(&texts).map(<[String]>::len).collect();
        assert_eq!(sizes, [1, 1, 1, 2]);
        let many: Vec<String> = vec!["x".to_owned(); BATCH_TEXTS + 1];
        let sizes: Vec<usize> = batches(&many).map(<[String]>::len).collect();
        assert_eq!(sizes, [BATCH_TEXTS, 1]);
    }
}
