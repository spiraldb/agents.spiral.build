//! Embeddings from Vertex AI's `gemini-embedding-001` of traces' documents (`traces`) and of the
//! questions that search them, as the service account the app runs as.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use arrow_array::ArrayRef;
use arrow_array::builder::{FixedSizeListBuilder, Float32Builder};
use arrow_schema::{DataType, Field};
use futures::{StreamExt, TryStreamExt, stream};
use reqwest_middleware::ClientWithMiddleware;
use serde_json::{Value, json};

const MODEL: &str = "gemini-embedding-001";
/// The length the model's embeddings are cut to; it is trained so a prefix keeps their meaning.
pub const DIMENSIONS: usize = 768;
/// Each request carries one text. Limit parallel requests to the model.
const MAX_REQUESTS: usize = 8;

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
        let requests: Vec<_> = texts
            .iter()
            .map(|text| self.embed(text, Task::Document))
            .collect();
        stream::iter(requests)
            .buffered(MAX_REQUESTS)
            .try_collect()
            .await
    }

    pub async fn embed_query(&self, query: &str) -> Result<Vec<f32>> {
        self.embed(query, Task::Query).await
    }

    async fn embed(&self, text: &str, task: Task) -> Result<Vec<f32>> {
        let body = request(text, task);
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
        let values = answer["predictions"][0]["embeddings"]["values"]
            .as_array()
            .context("Vertex AI returned no vector.")?;
        if values.len() != DIMENSIONS {
            bail!(
                "Vertex AI returned an unexpected vector length of {}.",
                values.len()
            );
        }
        let vector = values
            .iter()
            .map(|v| v.as_f64().map(|n| n as f32))
            .collect::<Option<Vec<_>>>()
            .context("Vertex AI returned a nonnumeric vector.")?;
        Ok(unit(vector))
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

fn request(text: &str, task: Task) -> Value {
    json!({
        "instances": [{ "content": text, "task_type": task.name() }],
        "parameters": { "outputDimensionality": DIMENSIONS, "autoTruncate": true },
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
    fn each_request_has_one_input_and_the_correct_task() {
        for (task, name) in [
            (Task::Document, "RETRIEVAL_DOCUMENT"),
            (Task::Query, "RETRIEVAL_QUERY"),
        ] {
            assert_eq!(
                request("test", task)["instances"],
                json!([{"content":"test", "task_type":name}])
            );
        }
    }
}
