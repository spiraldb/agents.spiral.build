//! Agents' OpenTelemetry export into a tenant Project, and the page that connects them.
//!
//! A Project's owner connects it on the Setup page: the backend creates the Project's `events`
//! as its installation and issues ingest keys. An agent's OTLP exporter sends log records to
//! `/v1/logs` with a key; the key alone names the Project, and lets the bearer only append to it.
//! Spiral credentials expire within a quarter of an hour, and some agents can only send a fixed
//! header, so the key is the app's own: random, shown once, kept as a hash and revocable. The
//! replay is such an exporter too, with a key of its own for the demo (see `role`).
//!
//! Every agent exports on its own schedule, a few seconds apart, so a Project with many agents
//! gets many small exports. Each one waits briefly for others to the same Project, and they are
//! stored together as one batch of `events`, one segment, which the writer's next fold appends:
//! one write per Project every half second rather than one per export. An export is answered
//! once its batch is durable. The writers ask for folds as they ingest; an installation cannot
//! create Automations, so the backend asks for each tenant table's maintenance itself.

use std::collections::HashMap;
use std::io::Read as _;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use arrow_array::RecordBatch;
use arrow_select::concat::concat_batches;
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
use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use parking_lot::Mutex;
use prost::Message as _;
use rand::RngCore as _;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use spiral::api::authorization::PermissionBatchRequest;
use spiral::api::catalog::CatalogError;
use spiral::scandal::api::Segment;
use spiral::{Application, Installation, Run, Table};
use tokio::sync::{Mutex as AsyncMutex, OnceCell, mpsc, oneshot};
use uuid::Uuid;

use crate::arrow_util::batch_bytes;
use crate::config::Config;
use crate::db::{NewIngestKey, Store, Tenant};
use crate::events;
use crate::log;
use crate::otlp;
use crate::platform::{BRANCH, LIVE, application, installation_in};
use crate::projects::ProjectScope;
use crate::reads::read_table;
use crate::server::{ApiError, AppState};
use crate::setup::{add_missing_columns, ensure_tenant};
use crate::slices::{RECORD_BATCH_BYTES, record_batches};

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
/// How long a lookup of an Organization's installation holds once a write through it failed, or
/// when it found none. A lookup lists every installation, so failing writes repeat it at most
/// this often.
const LOOK_UP_AGAIN_AFTER: Duration = Duration::from_secs(5 * 60);
/// How long the first export of a batch waits for others to the same Project.
const GATHER_FOR: Duration = Duration::from_millis(500);
/// The most a batch gathers before it is written, within the 128 MiB a segment takes; the byte
/// count overstates the IPC body.
const GATHER_BYTES: usize = 64 << 20;
/// How many exports may wait for one Project's writer; beyond them an export is refused with a
/// 503, which exporters retry.
const WAITING_EXPORTS: usize = 4096;
/// How many times a batch's write is tried before its exports are refused: an exporter gives up
/// on a request after about ten seconds and sends it again.
const WRITE_ATTEMPTS: u32 = 3;
/// How long a key's lookup serves the requests that carry it: a revoked key stops working on
/// every backend within this, and its `last_used_at` is this coarse.
const KEY_TTL: Duration = Duration::from_secs(10);
/// The most key lookups kept. A lookup past it first drops those older than `KEY_TTL`, and is not
/// kept while the cache is still full, so keys that name no Project cannot grow it.
const KEPT_KEY_LOOKUPS: usize = 4096;

/// The Application, its installation in each tenant's Organization, each tenant Project's open
/// `events` and the writer that batches its exports, and recent key lookups.
#[derive(Default)]
pub struct Tenants {
    application: OnceCell<Application>,
    installations: Mutex<HashMap<String, Arc<AsyncMutex<Option<Lookup>>>>>,
    tables: Mutex<HashMap<String, Table>>,
    writers: Mutex<HashMap<String, mpsc::Sender<Export>>>,
    keys: Mutex<HashMap<[u8; 32], KeyLookup>>,
}

/// A lookup of a key by its hash, started at `at`: the Project it names, if any, once the first
/// request to miss it has asked the database. The requests that miss it meanwhile wait for that
/// answer, so a key's lookup takes one connection however many exports carry it.
struct KeyLookup {
    at: Instant,
    tenant: Arc<OnceCell<Option<Tenant>>>,
}

/// An accepted export's rows, waiting for the batch that stores them; `stored` says whether it
/// did.
struct Export {
    rows: RecordBatch,
    stored: oneshot::Sender<bool>,
}

/// The last lookup of an Organization's installation: what it found, and when.
struct Lookup {
    at: Instant,
    found: Result<Installation, String>,
    /// Whether a write through the installation failed since.
    suspect: bool,
}

impl Lookup {
    /// Whether to use this lookup instead of looking again.
    fn holds(&self) -> bool {
        let trusted = self.found.is_ok() && !self.suspect;
        trusted || self.at.elapsed() < LOOK_UP_AGAIN_AFTER
    }
}

impl Tenants {
    /// The Application's installation in `organization`, authenticated as it. One lookup runs at
    /// a time per Organization, and its result is kept (see `Lookup::holds`).
    pub async fn installation(&self, config: &Config, organization: &str) -> Result<Installation> {
        self.lookup_installation(config, organization, false).await
    }

    /// An explicit setup request needs the current grant, even after a failed lookup.
    async fn lookup_installation(
        &self,
        config: &Config,
        organization: &str,
        refresh: bool,
    ) -> Result<Installation> {
        let slot = Arc::clone(
            self.installations
                .lock()
                .entry(organization.to_owned())
                .or_default(),
        );
        let mut lookup = slot.lock().await;
        if !refresh && let Some(kept) = lookup.as_ref().filter(|kept| kept.holds()) {
            return kept.found.clone().map_err(|error| anyhow!(error));
        }
        let found = async {
            let application = self
                .application
                .get_or_try_init(|| async { application(&config.platform) })
                .await?;
            installation_in(application, organization).await
        }
        .await
        .map_err(|error| format!("{error:#}"));
        *lookup = Some(Lookup {
            at: Instant::now(),
            found: found.clone(),
            suspect: false,
        });
        found.map_err(|error| anyhow!(error))
    }

    /// `tenant`'s open `events`. A table created before columns `events::schema` gained since gets
    /// them here, before the first write that carries them.
    async fn events(&self, config: &Config, tenant: &Tenant) -> Result<Table> {
        if let Some(table) = self.tables.lock().get(&tenant.project) {
            return Ok(table.clone());
        }
        let project = self
            .installation(config, &tenant.organization)
            .await?
            .project(&tenant.project)?;
        add_missing_columns(project.client(), &tenant.project, LIVE, &events::schema()).await?;
        let table = project.table(BRANCH, LIVE).await?;
        self.tables
            .lock()
            .insert(tenant.project.clone(), table.clone());
        Ok(table)
    }

    /// The connected Project of the key the request carries, as `x-agents-key` or as a bearer
    /// token. A lookup serves the same key's requests for `KEY_TTL`.
    async fn keyed(&self, store: &Store, headers: &HeaderMap) -> Result<Tenant, ApiError> {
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
        let hash: [u8; 32] = Sha256::digest(key.as_bytes()).into();
        self.key_lookup(hash)
            .get_or_try_init(|| store.ingest_key(&hash))
            .await
            .map_err(ApiError::internal)?
            .clone()
            .ok_or_else(unauthorized)
    }

    /// The lookup of the key hashed `hash` that serves a request: the kept one while it is fresh,
    /// otherwise a new one, kept if there is room.
    fn key_lookup(&self, hash: [u8; 32]) -> Arc<OnceCell<Option<Tenant>>> {
        let mut keys = self.keys.lock();
        if let Some(lookup) = keys.get(&hash).filter(|l| l.at.elapsed() < KEY_TTL) {
            return Arc::clone(&lookup.tenant);
        }
        let tenant = Arc::new(OnceCell::new());
        if keys.len() >= KEPT_KEY_LOOKUPS {
            keys.retain(|_, lookup| lookup.at.elapsed() < KEY_TTL);
        }
        if keys.len() < KEPT_KEY_LOOKUPS {
            let lookup = KeyLookup {
                at: Instant::now(),
                tenant: Arc::clone(&tenant),
            };
            keys.insert(hash, lookup);
        }
        tenant
    }

    /// The writer of `tenant`'s exports, started on its first.
    fn writer(&self, state: &AppState, tenant: &Tenant) -> mpsc::Sender<Export> {
        let mut writers = self.writers.lock();
        if let Some(writer) = writers.get(&tenant.project).filter(|w| !w.is_closed()) {
            return writer.clone();
        }
        let (writer, exports) = mpsc::channel(WAITING_EXPORTS);
        tokio::spawn(write_exports(state.clone(), tenant.clone(), exports));
        writers.insert(tenant.project.clone(), writer.clone());
        writer
    }

    /// Open `project`'s table again on its next write.
    fn reopen(&self, project: &str) {
        self.tables.lock().remove(project);
    }

    /// After a failed write: open `tenant`'s table again on its next write, and look up its
    /// Organization's installation again once the lookup is old enough, after the Organization
    /// reinstalled Agents, say.
    fn forget(&self, tenant: &Tenant) {
        self.reopen(&tenant.project);
        let slot = self.installations.lock().get(&tenant.organization).cloned();
        // A lookup in progress is fresh anyway.
        if let Some(slot) = slot
            && let Ok(mut lookup) = slot.try_lock()
            && let Some(kept) = lookup.as_mut()
        {
            kept.suspect = true;
        }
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

/// `POST /v1/logs`: an OTLP/HTTP logs export, answered once the batch that holds it is stored in
/// the key's Project.
pub async fn logs(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let encoding = Encoding::of(&headers)?;
    let tenant = state.tenants.keyed(&state.store, &headers).await?;
    let bytes = decoded(&headers, &body)?;
    let request = match encoding {
        Encoding::Protobuf => ExportLogsServiceRequest::decode(&bytes[..])
            .map_err(|_| ApiError::new(400, "The body is not an OTLP logs export."))?,
        Encoding::Json => serde_json::from_slice(&bytes)
            .map_err(|_| ApiError::new(400, "The body is not an OTLP logs export."))?,
    };
    let received_ns = chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default();
    let rows = otlp::rows(&request, received_ns).map_err(ApiError::internal)?;
    store(&state, &tenant, encoding, rows).await
}

/// `POST /v1/traces`: an OTLP/HTTP traces export. Claude Code's turn spans are stored like a logs
/// export's records, which close each turn's trace (see `otlp::span_rows`); other spans are
/// dropped.
pub async fn spans(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let encoding = Encoding::of(&headers)?;
    let tenant = state.tenants.keyed(&state.store, &headers).await?;
    let bytes = decoded(&headers, &body)?;
    let request = match encoding {
        Encoding::Protobuf => ExportTraceServiceRequest::decode(&bytes[..])
            .map_err(|_| ApiError::new(400, "The body is not an OTLP traces export."))?,
        Encoding::Json => serde_json::from_slice(&bytes)
            .map_err(|_| ApiError::new(400, "The body is not an OTLP traces export."))?,
    };
    let received_ns = chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default();
    let rows = otlp::span_rows(&request, received_ns).map_err(ApiError::internal)?;
    store(&state, &tenant, encoding, rows).await
}

/// Store an export's `rows` in `tenant`'s Project, and answer once the batch that holds them is
/// stored.
async fn store(
    state: &AppState,
    tenant: &Tenant,
    encoding: Encoding,
    rows: RecordBatch,
) -> Result<Response, ApiError> {
    if rows.num_rows() == 0 {
        return Ok(encoding.accepted());
    }
    let (stored, is_stored) = oneshot::channel();
    state
        .tenants
        .writer(state, tenant)
        .try_send(Export { rows, stored })
        .map_err(|_| ApiError::new(503, "Too many exports are waiting; send them again."))?;
    if is_stored.await != Ok(true) {
        return Err(ApiError::new(
            503,
            "The events could not be stored; send them again.",
        ));
    }
    Ok(encoding.accepted())
}

/// `POST /v1/metrics`: accepted from a keyed exporter and dropped, so an agent that exports every
/// signal does not log failures; the pages read events only.
pub async fn dropped(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let encoding = Encoding::of(&headers)?;
    state.tenants.keyed(&state.store, &headers).await?;
    Ok(encoding.accepted())
}

/// Stores `tenant`'s exports as they come: each batch gathers the exports that arrive within
/// `GATHER_FOR` of its first, or `GATHER_BYTES` of them, and the exports that arrive while it is
/// written wait for the next.
async fn write_exports(state: AppState, tenant: Tenant, mut exports: mpsc::Receiver<Export>) {
    while let Some(first) = exports.recv().await {
        let deadline = tokio::time::Instant::now() + GATHER_FOR;
        let mut bytes = batch_bytes(&first.rows);
        let mut batch = vec![first];
        while bytes < GATHER_BYTES {
            match tokio::time::timeout_at(deadline, exports.recv()).await {
                Ok(Some(export)) => {
                    bytes += batch_bytes(&export.rows);
                    batch.push(export);
                }
                _ => break,
            }
        }
        let rows: Vec<RecordBatch> = batch.iter().map(|export| export.rows.clone()).collect();
        let is_stored = match append(&state, &tenant, &rows).await {
            Ok(()) => true,
            Err(error) => {
                state.tenants.forget(&tenant);
                let message: String = format!("{error:#}").chars().take(300).collect();
                log!("ingest into {} failed: {message}", tenant.project);
                false
            }
        };
        for export in batch {
            let _ = export.stored.send(is_stored);
        }
    }
}

/// Append `exports` to `tenant`'s `events` as one batch: one segment.
async fn append(state: &AppState, tenant: &Tenant, exports: &[RecordBatch]) -> Result<()> {
    let table = state.tenants.events(&state.config, tenant).await?;
    let rows = concat_batches(&schema_of(exports)?, exports)?;
    let pieces = record_batches(&rows, RECORD_BATCH_BYTES)?;
    ingest(&table, &pieces).await.context("events")?;
    Ok(())
}

/// The schema `batches` share.
fn schema_of(batches: &[RecordBatch]) -> Result<arrow_schema::SchemaRef> {
    Ok(batches
        .first()
        .ok_or_else(|| anyhow!("an empty batch"))?
        .schema())
}

/// Ingest `pieces` as one segment of `table`'s writer, trying again a few times.
async fn ingest(table: &Table, pieces: &[RecordBatch]) -> Result<Segment> {
    let schema = schema_of(pieces)?;
    let mut attempt = 1;
    loop {
        match table.ingest((Arc::clone(&schema), pieces.to_vec())).await {
            Ok(segment) => return Ok(segment),
            Err(error) if attempt < WRITE_ATTEMPTS => {
                let message: String = error.to_string().chars().take(200).collect();
                log!("ingest failed, retrying ({attempt}/{WRITE_ATTEMPTS}): {message}");
                tokio::time::sleep(Duration::from_millis(250 << attempt)).await;
                attempt += 1;
            }
            Err(error) => return Err(error.into()),
        }
    }
}

/// Whether the viewer may connect `project` and manage its keys.
pub(crate) async fn may_manage(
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

/// The tenant `scope` names, or a 404 for the demo, which only the replayer connects and keys.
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
    let (manage, readable, connected) = tokio::join!(
        may_manage(&state, &headers, project),
        read_table(&state, &headers, project, LIVE),
        state.store.is_tenant(project)
    );
    let manage = manage?;
    let readable = readable.is_ok();
    let ready = readable && connected.map_err(ApiError::internal)?;
    if !manage && !readable {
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
pub(crate) async fn admit_change(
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

/// `POST /api/projects/{project}/connect/setup`: create the Project's tables as the installation
/// in the viewer's Organization, which writes the Project's events from then on.
pub async fn connect(
    State(state): State<AppState>,
    scope: ProjectScope,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let project = tenant(&scope)?;
    admit_change(&state, &headers, project).await?;
    let caller = state.auth.caller(&headers)?;
    let tenant = Tenant {
        project: project.to_owned(),
        organization: caller.organization,
    };
    connect_project(&state, &tenant, &caller.user).await?;
    Ok(Json(json!({ "ready": true })))
}

/// Create `tenant`'s tables as its Organization's installation and record it as connected by
/// `user`. The caller has admitted the change (`admit_change`).
pub(crate) async fn connect_project(
    state: &AppState,
    tenant: &Tenant,
    user: &str,
) -> Result<(), ApiError> {
    let project = &tenant.project;
    let installation = state
        .tenants
        .lookup_installation(&state.config, &tenant.organization, true)
        .await
        .map_err(|error| {
            log!("installation lookup for {project} failed: {error:#}");
            ApiError::new(
                502,
                "Agents cannot open the installation for your Organization.",
            )
        })?;
    ensure_tenant(installation.client(), project)
        .await
        .map_err(|error| {
            log!("connecting {project} failed: {error:#}");
            setup_error(&error)
        })?;
    state
        .store
        .connect_tenant(tenant, user)
        .await
        .map_err(ApiError::internal)?;
    state.tenants.reopen(project);
    Ok(())
}

fn setup_error(error: &anyhow::Error) -> ApiError {
    let sdk = match error.downcast_ref::<spiral::PublishError>() {
        Some(spiral::PublishError::Failed(error)) => Some(error),
        _ => error.downcast_ref::<spiral::Error>(),
    };
    if let Some(spiral::Error::Catalog(call)) = sdk
        && let spiral::CallError::Service(failure) = call.as_ref()
        && let Some(CatalogError::NotFound { .. }) = failure.declared()
    {
        return ApiError::new(
            502,
            "Spiral cannot open the Project catalog. An Organization owner can check Project \
             access in Spiral Studio. Agents needs catalog:write for table setup and \
             compute:read and compute:run for Tasks.",
        );
    }
    ApiError::new(
        502,
        "Spiral did not finish table setup. Support can trace the error with the Project ID and time.",
    )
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
    let key = mint_key(&state.store, project, &caller.user)
        .await
        .map_err(ApiError::internal)?;
    Ok(Json(
        json!({ "id": key.id, "prefix": key.prefix, "key": key.secret }),
    ))
}

/// A new ingest key of `project`: the database keeps the hash of its secret, and only the caller
/// sees the secret itself.
pub struct MintedKey {
    pub id: String,
    pub prefix: String,
    pub secret: String,
}

/// Mints and keeps an ingest key of `project`, made by `created_by`.
pub async fn mint_key(store: &Store, project: &str, created_by: &str) -> Result<MintedKey> {
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    let secret = format!("{KEY_PREFIX}{}", URL_SAFE_NO_PAD.encode(bytes));
    let key = MintedKey {
        id: Uuid::new_v4().to_string(),
        prefix: secret[..SHOWN_PREFIX].to_owned(),
        secret,
    };
    store
        .create_ingest_key(&NewIngestKey {
            id: &key.id,
            project,
            prefix: &key.prefix,
            hash: &Sha256::digest(key.secret.as_bytes()),
            created_by,
        })
        .await?;
    Ok(key)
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
    // Other backends stop taking the key once their lookups of it are `KEY_TTL` old.
    state.tenants.keys.lock().clear();
    Ok(Json(json!({ "revoked": key })))
}

/// Asks for each tenant table's maintenance every `MAINTAIN_EVERY`, for the Projects with a key,
/// as an Automation would. The demo's Automations maintain its table.
pub async fn maintain(tenants: Arc<Tenants>, store: Store, config: Arc<Config>) {
    loop {
        tokio::time::sleep(MAINTAIN_EVERY).await;
        let connected = match store.ingest_projects().await {
            Ok(connected) => connected,
            Err(error) => {
                log!("tenant maintenance: listing projects failed: {error:#}");
                continue;
            }
        };
        for tenant in connected {
            if tenant.project == config.platform.project {
                continue;
            }
            let asked = async {
                let events = tenants.events(&config, &tenant).await?;
                events.maintain(Run::Remote).await?;
                Ok::<_, anyhow::Error>(())
            };
            if let Err(error) = asked.await {
                tenants.forget(&tenant);
                log!(
                    "tenant maintenance of {} failed: {:#}",
                    tenant.project,
                    anyhow!(error)
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_reports_catalog_access_without_exposing_service_details() {
        let missing = || {
            spiral::Error::Catalog(Box::new(spiral::CallError::from(CatalogError::NotFound {
                resource: "private-resource".to_owned(),
            })))
        };
        for error in [
            anyhow!(missing()).context("read main"),
            anyhow!(spiral::PublishError::Failed(missing())),
        ] {
            let detail = setup_error(&error).detail.to_string();
            assert!(detail.contains("Project access"));
            assert!(detail.contains("catalog:write"));
            assert!(!detail.contains("private-resource"));
        }
        let other = setup_error(&anyhow!("network error"));
        assert!(!other.detail.to_string().contains("Project access"));
    }

    #[test]
    fn requests_that_miss_a_key_together_share_its_lookup() {
        let tenants = Tenants::default();
        let first = tenants.key_lookup([1; 32]);
        assert!(Arc::ptr_eq(&first, &tenants.key_lookup([1; 32])));
        assert!(!Arc::ptr_eq(&first, &tenants.key_lookup([2; 32])));
    }
}
