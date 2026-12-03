//! Agents' OpenTelemetry export into a tenant Project, and the page that connects them.
//!
//! A Project's owner connects it on the Connect page: the backend creates the Project's tables
//! as its installation and issues ingest keys. An agent's OTLP exporter sends log records to
//! `/v1/logs` with a key; the key alone names the Project, and lets the bearer only append to it.
//! Spiral credentials expire within a quarter of an hour, and some agents can only send a fixed
//! header, so the key is the app's own: random, shown once, kept as a hash and revocable.
//!
//! Each accepted request becomes one batch of the Project's `events`, and its rollups go to the
//! Project's summary tables in the same request, so a tenant needs no roller. The writers ask for
//! folds as they ingest; an installation cannot create Automations, so the backend asks for each
//! tenant table's maintenance itself.

use std::collections::HashMap;
use std::io::Read as _;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::header::{CONTENT_ENCODING, CONTENT_TYPE};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use flate2::read::GzDecoder;
use opentelemetry_proto::tonic::collector::logs::v1::{
    ExportLogsServiceRequest, ExportLogsServiceResponse,
};
use parking_lot::Mutex;
use prost::Message as _;
use rand::RngCore as _;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use spiral::api::authorization::PermissionBatchRequest;
use spiral::{Client, Run, Table};
use tokio::sync::OnceCell;
use uuid::Uuid;

use crate::config::Config;
use crate::db::{NewIngestKey, Store};
use crate::log;
use crate::otlp;
use crate::platform::{ACTIVITY, BRANCH, LIVE, SESSIONS, installation_client};
use crate::projects::ProjectScope;
use crate::reads::user_table;
use crate::role::ingest;
use crate::rollup::roll_events;
use crate::server::{ApiError, AppState};
use crate::setup::ensure_tenant;

/// What a key's secret starts with, so secret scanners and people recognize it.
const KEY_PREFIX: &str = "agt_";
/// How much of a key its Project's page shows to tell keys apart.
const SHOWN_PREFIX: usize = 12;
/// The most an export may hold once decompressed.
const MAX_EXPORT_BYTES: u64 = 32 << 20;
/// The permission a viewer needs to connect a Project and manage its keys.
const MANAGE: &str = "table:write";
/// How often the backend asks for each tenant table's maintenance.
const MAINTAIN_EVERY: Duration = Duration::from_secs(15 * 60);

/// The installation's client and each tenant Project's open tables, whose writers last.
#[derive(Default)]
pub struct Tenants {
    installation: OnceCell<Client>,
    tables: Mutex<HashMap<String, Arc<TenantTables>>>,
}

struct TenantTables {
    events: Table,
    activity: Table,
    sessions: Table,
}

impl Tenants {
    async fn installation(&self, config: &Config) -> Result<&Client> {
        self.installation
            .get_or_try_init(|| installation_client(&config.platform))
            .await
    }

    async fn tables(&self, config: &Config, project: &str) -> Result<Arc<TenantTables>> {
        if let Some(tables) = self.tables.lock().get(project) {
            return Ok(Arc::clone(tables));
        }
        let handle = self.installation(config).await?.project(project)?;
        let (events, activity, sessions) = tokio::try_join!(
            handle.table(BRANCH, LIVE),
            handle.table(BRANCH, ACTIVITY),
            handle.table(BRANCH, SESSIONS),
        )?;
        let tables = Arc::new(TenantTables {
            events,
            activity,
            sessions,
        });
        self.tables
            .lock()
            .insert(project.to_owned(), Arc::clone(&tables));
        Ok(tables)
    }

    fn forget(&self, project: &str) {
        self.tables.lock().remove(project);
    }
}

/// How an OTLP request's body is encoded, which its response repeats.
#[derive(Clone, Copy)]
enum Encoding {
    Protobuf,
    Json,
}

impl Encoding {
    fn of(headers: &HeaderMap) -> Result<Self, ApiError> {
        let content_type = headers
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        if content_type.starts_with("application/x-protobuf")
            || content_type.starts_with("application/protobuf")
        {
            Ok(Self::Protobuf)
        } else if content_type.starts_with("application/json") {
            Ok(Self::Json)
        } else {
            Err(ApiError::new(
                415,
                "Send OTLP as application/x-protobuf or application/json.",
            ))
        }
    }

    /// An empty export response: everything was accepted.
    fn accepted(self) -> Response {
        let (content_type, body) = match self {
            Self::Protobuf => (
                "application/x-protobuf",
                ExportLogsServiceResponse::default().encode_to_vec(),
            ),
            Self::Json => ("application/json", b"{}".to_vec()),
        };
        (
            StatusCode::OK,
            [(CONTENT_TYPE, HeaderValue::from_static(content_type))],
            body,
        )
            .into_response()
    }
}

/// The Project of the key the request carries: as `x-agents-key`, or as a bearer token.
async fn keyed_project(store: &Store, headers: &HeaderMap) -> Result<String, ApiError> {
    let unauthorized = || {
        ApiError::new(
            401,
            "Send a valid ingest key in x-agents-key or Authorization.",
        )
    };
    let key = headers
        .get("x-agents-key")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .or_else(|| {
            headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.trim().strip_prefix("Bearer "))
                .map(str::trim)
        })
        .filter(|key| key.starts_with(KEY_PREFIX))
        .ok_or_else(unauthorized)?;
    let hash = Sha256::digest(key.as_bytes());
    match store.ingest_key(&hash).await.map_err(ApiError::internal)? {
        Some((_, project)) => Ok(project),
        None => Err(unauthorized()),
    }
}

/// `body`, decompressed when `headers` say it is gzip, up to `MAX_EXPORT_BYTES`.
fn decoded(headers: &HeaderMap, body: &Bytes) -> Result<Vec<u8>, ApiError> {
    let gzip = headers
        .get(CONTENT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|encoding| encoding.eq_ignore_ascii_case("gzip"));
    if !gzip {
        return Ok(body.to_vec());
    }
    let mut out = Vec::new();
    GzDecoder::new(&body[..])
        .take(MAX_EXPORT_BYTES + 1)
        .read_to_end(&mut out)
        .map_err(|_| ApiError::new(400, "The body is not valid gzip."))?;
    if out.len() as u64 > MAX_EXPORT_BYTES {
        return Err(ApiError::new(413, "The export is too large."));
    }
    Ok(out)
}

/// `POST /v1/logs`: an OTLP/HTTP logs export, appended to the key's Project as one batch.
pub async fn logs(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let encoding = Encoding::of(&headers)?;
    let project = keyed_project(&state.store, &headers).await?;
    let bytes = decoded(&headers, &body)?;
    let request = match encoding {
        Encoding::Protobuf => ExportLogsServiceRequest::decode(&bytes[..])
            .map_err(|_| ApiError::new(400, "The body is not an OTLP logs export."))?,
        Encoding::Json => serde_json::from_slice(&bytes)
            .map_err(|_| ApiError::new(400, "The body is not an OTLP logs export."))?,
    };
    let received_ns = chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default();
    let batch_seq = state
        .store
        .next_ingest_batch(&project)
        .await
        .map_err(ApiError::internal)?;
    let rows = otlp::rows(&request, batch_seq, received_ns).map_err(ApiError::internal)?;
    if rows.num_rows() == 0 {
        return Ok(encoding.accepted());
    }
    if let Err(error) = append(&state, &project, &rows).await {
        state.tenants.forget(&project);
        let message: String = format!("{error:#}").chars().take(300).collect();
        log!("ingest into {project} failed: {message}");
        return Err(ApiError::new(
            503,
            "The events could not be stored; send them again.",
        ));
    }
    Ok(encoding.accepted())
}

/// `POST /v1/metrics` and `POST /v1/traces`: accepted from a keyed exporter and dropped, so an
/// agent that exports every signal does not log failures; the pages read events only.
pub async fn dropped(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let encoding = Encoding::of(&headers)?;
    keyed_project(&state.store, &headers).await?;
    Ok(encoding.accepted())
}

/// Append `rows` to `project`'s `events`, and their rollups to its summary tables.
async fn append(state: &AppState, project: &str, rows: &arrow_array::RecordBatch) -> Result<()> {
    let tables = state.tenants.tables(&state.config, project).await?;
    let rolled = roll_events(rows)?;
    ingest(&tables.events, std::slice::from_ref(rows))
        .await
        .context("events")?;
    for (table, rows) in [
        (&tables.activity, &rolled.activity),
        (&tables.sessions, &rolled.sessions),
    ] {
        if rows.num_rows() > 0 {
            ingest(table, std::slice::from_ref(rows)).await?;
        }
    }
    Ok(())
}

/// Whether the viewer may connect `project` and manage its keys.
async fn may_manage(
    state: &AppState,
    headers: &HeaderMap,
    project: &str,
) -> Result<bool, ApiError> {
    let caller = state.auth.caller(headers)?;
    let client = state.auth.client(&caller)?;
    Ok(client
        .authorization()
        .check_permissions(PermissionBatchRequest {
            permission: MANAGE.to_owned(),
            resource_ids: vec![project.to_owned()],
        })
        .await
        .is_ok_and(|batch| batch.decisions.first().is_some_and(|d| d.allowed)))
}

/// The tenant `scope` names, or a 404 for the demo, which only the replay writes.
fn tenant(scope: &ProjectScope) -> Result<&str, ApiError> {
    if scope.is_demo {
        Err(ApiError::new(404, "Not Found"))
    } else {
        Ok(&scope.id)
    }
}

/// `GET /api/projects/{project}/connect`: whether the Project takes events, its keys, and where
/// exporters send them. A Project the viewer can neither read nor manage answers 404.
pub async fn status(
    State(state): State<AppState>,
    scope: ProjectScope,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let project = tenant(&scope)?;
    let (manage, ready) = tokio::join!(
        may_manage(&state, &headers, project),
        user_table(&state, &headers, project, LIVE)
    );
    let manage = manage?;
    let ready = ready.is_ok();
    if !manage && !ready {
        return Err(ApiError::new(404, "Not Found"));
    }
    let keys = if manage {
        state
            .store
            .ingest_keys(project)
            .await
            .map_err(ApiError::internal)?
    } else {
        Vec::new()
    };
    Ok(Json(json!({
        "ready": ready,
        "canManage": manage,
        "endpoint": format!("{}/v1/logs", state.config.origin),
        "keys": keys.iter().map(|key| json!({
            "id": key.id,
            "prefix": key.prefix,
            "createdBy": key.created_by,
            "createdAt": key.created_at.timestamp_millis(),
            "lastUsedAt": key.last_used_at.map(|at| at.timestamp_millis()),
        })).collect::<Vec<_>>(),
    })))
}

/// Check that a change comes from the app's own pages and from a viewer who may manage the
/// Project.
async fn admit_change(
    state: &AppState,
    headers: &HeaderMap,
    project: &str,
) -> Result<(), ApiError> {
    if !state.auth.same_origin(headers) {
        return Err(ApiError::new(403, "Changes must come from the app."));
    }
    if !may_manage(state, headers, project).await? {
        return Err(ApiError::new(404, "Not Found"));
    }
    Ok(())
}

/// `POST /api/projects/{project}/connect/setup`: create the Project's tables, as the
/// installation.
pub async fn connect(
    State(state): State<AppState>,
    scope: ProjectScope,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let project = tenant(&scope)?;
    admit_change(&state, &headers, project).await?;
    let client = state
        .tenants
        .installation(&state.config)
        .await
        .map_err(ApiError::internal)?;
    ensure_tenant(client, project).await.map_err(|error| {
        log!("connecting {project} failed: {error:#}");
        ApiError::new(
            502,
            "Agents could not create the Project's tables. Is it installed for this Project?",
        )
    })?;
    state.tenants.forget(project);
    Ok(Json(json!({ "ready": true })))
}

/// `POST /api/projects/{project}/connect/keys`: a new ingest key, whose secret this response
/// alone carries.
pub async fn create_key(
    State(state): State<AppState>,
    scope: ProjectScope,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let project = tenant(&scope)?;
    admit_change(&state, &headers, project).await?;
    let caller = state.auth.caller(&headers)?;
    let mut secret = [0u8; 32];
    rand::rng().fill_bytes(&mut secret);
    let key = format!("{KEY_PREFIX}{}", URL_SAFE_NO_PAD.encode(secret));
    let id = Uuid::new_v4().to_string();
    let prefix = &key[..SHOWN_PREFIX];
    let hash = Sha256::digest(key.as_bytes());
    state
        .store
        .create_ingest_key(&NewIngestKey {
            id: &id,
            project,
            prefix,
            hash: &hash,
            created_by: &caller.user,
        })
        .await
        .map_err(ApiError::internal)?;
    Ok(Json(json!({ "id": id, "prefix": prefix, "key": key })))
}

/// `DELETE /api/projects/{project}/connect/keys/{key}`: revoke a key; exporters using it are
/// refused from then on.
pub async fn revoke_key(
    State(state): State<AppState>,
    scope: ProjectScope,
    headers: HeaderMap,
    Path((_, key)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    let project = tenant(&scope)?;
    admit_change(&state, &headers, project).await?;
    if !state
        .store
        .revoke_ingest_key(project, &key)
        .await
        .map_err(ApiError::internal)?
    {
        return Err(ApiError::new(404, "Not Found"));
    }
    Ok(Json(json!({ "revoked": key })))
}

/// Asks for each tenant table's maintenance every `MAINTAIN_EVERY`, for the Projects with a key,
/// as an Automation would.
pub async fn maintain(tenants: Arc<Tenants>, store: Store, config: Arc<Config>) {
    loop {
        tokio::time::sleep(MAINTAIN_EVERY).await;
        let projects = match store.ingest_projects().await {
            Ok(projects) => projects,
            Err(error) => {
                log!("tenant maintenance: listing projects failed: {error:#}");
                continue;
            }
        };
        for project in projects {
            let asked = async {
                let tables = tenants.tables(&config, &project).await?;
                for table in [&tables.events, &tables.activity, &tables.sessions] {
                    table.maintain(Run::Remote).await?;
                }
                Ok::<_, anyhow::Error>(())
            };
            if let Err(error) = asked.await {
                tenants.forget(&project);
                log!(
                    "tenant maintenance of {project} failed: {:#}",
                    anyhow!(error)
                );
            }
        }
    }
}
