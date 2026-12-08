//! The HTTP server: browser sign-in, the app's reads, replayer control and readiness.
//!
//! It serves on `AGENT_TRACES_BIND` (127.0.0.1:8081 by default) behind the web container, which
//! forwards `/api/` and `/oauth/` to it. Errors are JSON `{"detail": ...}`, as the app reads them.

use std::collections::HashMap;
use std::fmt::Display;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::header::{CACHE_CONTROL, REFERRER_POLICY};
use axum::http::{HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::watch;

use crate::activity;
use crate::auth::{self, Auth};
use crate::calls;
use crate::config::{Config, Migrations};
use crate::control::{self, Decisions};
use crate::conversations;
use crate::db::Store;
use crate::followed::{self, FollowedSessions};
use crate::ingest::{self, Tenants};
use crate::insight_counts::{self, InsightCounts};
use crate::insights;
use crate::live;
use crate::log;
use crate::new_projects;
use crate::projects;
use crate::reads;
use crate::role::ReplayerRole;
use crate::sessions;
use crate::similar::{self, Embedder};
use crate::snapshot::{self, Snapshot};

/// An HTTP error with the `detail` the app shows.
#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    pub detail: Value,
}

impl ApiError {
    pub fn new(status: u16, detail: impl Into<String>) -> Self {
        Self {
            status: StatusCode::from_u16(status).expect("a valid status"),
            detail: Value::String(detail.into()),
        }
    }

    /// An unexpected failure: logged, and reported without its details.
    pub fn internal(error: impl Display) -> Self {
        log!("request failed: {error}");
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            detail: json!("Internal Server Error"),
        }
    }

    /// A request value that does not validate, as FastAPI reports it.
    pub fn unprocessable(field: &str, kind: &str, message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            detail: json!([{"type": kind, "loc": ["body", field], "msg": message.into()}]),
        }
    }
}

impl From<ApiError> for anyhow::Error {
    fn from(error: ApiError) -> Self {
        anyhow::anyhow!("{} {}", error.status, error.detail)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status, Json(json!({"detail": self.detail}))).into_response()
    }
}

/// An integer query parameter, or `default` when it is absent.
pub fn query_int(
    query: &HashMap<String, String>,
    name: &str,
    default: i64,
) -> Result<i64, ApiError> {
    match query.get(name) {
        None => Ok(default),
        Some(value) => value.trim().parse().map_err(|_| ApiError {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            detail: json!([{
                "type": "int_parsing",
                "loc": ["query", name],
                "msg": "Input should be a valid integer, unable to parse string as an integer",
                "input": value,
            }]),
        }),
    }
}

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<Config>,
    pub auth: Arc<Auth>,
    pub store: Store,
    pub decisions: Arc<Decisions>,
    pub snapshot: Arc<Snapshot>,
    pub insight_counts: Arc<InsightCounts>,
    pub followed: Arc<FollowedSessions>,
    pub embedder: Arc<Embedder>,
    pub tenants: Arc<Tenants>,
}

async fn readiness(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    match tokio::time::timeout(
        Duration::from_secs(10),
        state.store.migrate(Migrations::Verify),
    )
    .await
    {
        Ok(Ok(())) => Ok(Json(json!({"ready": true}))),
        _ => Err(ApiError::new(503, "the database is not ready")),
    }
}

async fn no_store(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
    headers.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    response
}

/// The app's routes, or, for a backend that only replays, its readiness alone: a replayer runs as
/// its own service, which answers nothing else.
pub fn router(state: AppState) -> Router {
    if !state.config.serve_app {
        return Router::new()
            .route("/api/readiness", get(readiness))
            .fallback(|| async { ApiError::new(404, "Not Found") })
            .layer(middleware::from_fn(no_store))
            .with_state(state);
    }
    Router::new()
        .route("/oauth/cookie/login", post(auth::login))
        .route("/oauth/callback", get(auth::callback))
        .route(
            "/api/browser/session",
            get(auth::session).delete(auth::logout),
        )
        .route("/api/projects", get(projects::list))
        .route("/api/new-projects", post(new_projects::propose))
        .route("/api/new-projects/{request_id}", post(new_projects::finish))
        .nest("/api/projects/{project}", project_routes())
        .merge(otlp_routes())
        .route("/api/readiness", get(readiness))
        .fallback(|| async { ApiError::new(404, "Not Found") })
        .method_not_allowed_fallback(|| async { ApiError::new(405, "Method Not Allowed") })
        .layer(middleware::from_fn(no_store))
        .with_state(state)
}

/// The most an OTLP export's body may hold as sent.
const OTLP_BODY_BYTES: usize = 32 << 20;

/// The routes of one Project's pages, under `/api/projects/{project}`.
fn project_routes() -> Router<AppState> {
    Router::new()
        .route("/activity", get(activity::activity))
        .route("/conversations", get(conversations::list))
        .route(
            "/conversations/{conversation_id}",
            get(conversations::conversation),
        )
        .route("/calls", get(calls::calls))
        .route("/live", get(live::poll))
        .route("/live/followed", get(followed::followed))
        .route("/sessions", get(sessions::list))
        .route("/sessions/{session_id}/summary", get(sessions::summary))
        .route("/sessions/{session_id}/events", get(reads::session_events))
        .route(
            "/sessions/{session_id}/similar",
            get(similar::similar_sessions),
        )
        .route("/insights", get(insights::insights))
        .route("/search", get(insights::search))
        .route("/search/similar", get(similar::similar_prompts))
        .route(
            "/replayer",
            get(control::get_replayer).put(control::put_replayer),
        )
        .route("/connect", get(ingest::status))
        .route("/connect/setup", post(ingest::connect))
        .route("/connect/keys", post(ingest::create_key))
        .route("/connect/keys/{key}", delete(ingest::revoke_key))
}

/// The OTLP/HTTP endpoints agents export to, which take exports larger than the pages' requests.
fn otlp_routes() -> Router<AppState> {
    Router::new()
        .route("/v1/logs", post(ingest::logs))
        .route("/v1/metrics", post(ingest::dropped))
        .route("/v1/traces", post(ingest::dropped))
        .layer(DefaultBodyLimit::max(OTLP_BODY_BYTES))
}

/// Resolves on SIGTERM or Ctrl-C.
async fn shutdown_signal() {
    let interrupt = tokio::signal::ctrl_c();
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .expect("a SIGTERM handler");
        tokio::select! {
            _ = interrupt => {}
            _ = terminate.recv() => {}
        }
    }
    #[cfg(not(unix))]
    let _ = interrupt.await;
}

/// Serve the app's routes unless `AGENT_TRACES_APP` is off, and run the replayer role beside them
/// unless `AGENT_TRACES_REPLAYER` is: in production each runs in a service of its own.
pub async fn serve(config: Config) -> Result<()> {
    let store = Store::new(&config.database_url)?;
    store
        .migrate(config.migrations)
        .await
        .context("database migrations")?;
    let config = Arc::new(config);
    let state = AppState {
        auth: Arc::new(Auth::new(&config)?),
        store: store.clone(),
        decisions: Arc::new(Decisions::default()),
        config: Arc::clone(&config),
        snapshot: Arc::default(),
        insight_counts: Arc::default(),
        followed: Arc::default(),
        embedder: Arc::new(Embedder::from_env()?),
        tenants: Arc::default(),
    };
    // Without the installation's credentials, pages read the tables themselves.
    if config.serve_app && config.platform.installation().is_ok() {
        tokio::spawn(snapshot::keep(
            Arc::clone(&state.snapshot),
            Arc::clone(&config),
        ));
        tokio::spawn(insight_counts::keep(
            Arc::clone(&state.insight_counts),
            Arc::clone(&config),
        ));
        tokio::spawn(followed::keep(
            Arc::clone(&state.followed),
            Arc::clone(&state.snapshot),
            Arc::clone(&config),
        ));
        tokio::spawn(ingest::maintain(
            Arc::clone(&state.tenants),
            state.store.clone(),
            Arc::clone(&config),
        ));
    }
    let (stop, stopping) = watch::channel(false);
    let role = config
        .run_replayer
        .then(|| tokio::spawn(ReplayerRole::new(Arc::clone(&config), store).run(stopping)));
    let listener = TcpListener::bind(&config.bind)
        .await
        .with_context(|| format!("bind {}", config.bind))?;
    log!("serving on http://{}", config.bind);
    axum::serve(listener, router(state))
        .with_graceful_shutdown(async move {
            shutdown_signal().await;
            log!("stopping the replayer after its current batch");
            let _ = stop.send(true);
        })
        .await?;
    if let Some(role) = role {
        let _ = tokio::time::timeout(Duration::from_secs(60), role).await;
    }
    Ok(())
}
