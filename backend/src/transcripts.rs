//! Full transcripts: Claude Code's own session files, uploaded a turn at a time, with their
//! images stored as Spiral blobs.
//!
//! Claude Code's OpenTelemetry export leaves out tool output and carries no images; its local
//! transcript (`~/.claude/projects/<dir>/<session>.jsonl`, one JSON message per line) holds
//! everything. A hook the viewer opts into posts the lines added since its last upload to
//! `/v1/transcripts` with the Project's ingest key (`app/src/data/transcriptHook.ts`). The
//! receiver keeps the user and assistant messages in `transcript`, each image block replaced by a
//! reference to its row in `attachments`, which holds the image's bytes in a `spql.Blob` column
//! packed into the table's own storage.
//!
//! A subagent's lines carry its conversation's `sessionId` and its own `agentId`, so a
//! conversation's transcript is its rows of one `session_id`, the conversation's ID.
//!
//! `transcript` is written with `Table::ingest`, as `events` is. `attachments` is written as a
//! version of its own, with `TableWrite::blob_pack`: a fold packs the inline payloads of ingested
//! rows too, but the SDK documents and tests that path for appends.

use std::collections::HashSet;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow};
use arrow_array::cast::AsArray;
use arrow_array::{
    Array, ArrayRef, BooleanArray, Int64Array, RecordBatch, StringArray, TimestampNanosecondArray,
    UInt32Array,
};
use arrow_cast::cast;
use arrow_schema::{DataType, Field, Schema, SchemaRef, TimeUnit};
use arrow_select::take::take_record_batch;
use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::{Path, State};
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE, X_CONTENT_TYPE_OPTIONS};
use axum::http::{HeaderMap, HeaderValue};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use spiral::expr::{self, Expr};
use spiral::{Blob, Client, ScanOptions, Table};

use crate::arrow_util::{column, i64_values, read_all, strings};
use crate::ingest::{decoded, ingest};
use crate::log;
use crate::platform::main_head;
use crate::projects::ProjectScope;
use crate::reads::{expression, json_columns, named, read_table};
use crate::server::{ApiError, AppState};
use crate::slices::{RECORD_BATCH_BYTES, record_batches};

/// The table of transcript messages.
pub const TRANSCRIPT: &str = "transcript";
/// The table of the images transcripts carry.
pub const ATTACHMENTS: &str = "attachments";
/// A session's messages sit together, in the order they were written.
pub const TRANSCRIPT_ORDERING: [&str; 2] = ["session_id", "timestamp"];
/// A session's images sit together.
pub const ATTACHMENTS_ORDERING: [&str; 2] = ["session_id", "digest"];

/// The most an upload may hold once decompressed. The hook sends at most 8 MiB of lines at a
/// time, so this leaves room for one long line, such as a message with several screenshots,
/// while a request's rows stay well within the 128 MiB a segment takes.
const MAX_UPLOAD_BYTES: u64 = 64 << 20;
/// The most an upload's body may hold as sent; gzip only shrinks JSON lines.
pub const UPLOAD_BODY_BYTES: usize = MAX_UPLOAD_BYTES as usize;
/// The image types the receiver keeps and the app serves: the raster types the Messages API
/// accepts. Other types, SVG among them, could run script on the app's origin.
const IMAGE_TYPES: [&str; 4] = ["image/jpeg", "image/png", "image/gif", "image/webp"];
/// How many times an attachments version is written before the upload fails: two uploads to one
/// Project can race to publish.
const PUBLISH_ATTEMPTS: u32 = 3;
/// How long the browser keeps an image: its address names its digest, so it never changes.
const IMAGE_CACHE: &str = "private, max-age=31536000, immutable";

/// The columns of `transcript`, in order.
pub fn transcript_schema() -> SchemaRef {
    let text = |name: &str| Field::new(name, DataType::Utf8, true);
    Arc::new(Schema::new(vec![
        text("session_id"),
        text("agent_id"),
        text("message_uuid"),
        text("parent_uuid"),
        Field::new(
            "timestamp",
            DataType::Timestamp(TimeUnit::Nanosecond, None),
            true,
        ),
        text("agent"),
        text("role"),
        text("message_id"),
        text("model"),
        Field::new("is_meta", DataType::Boolean, true),
        text("content"),
    ]))
}

/// The columns of `attachments`, in order.
pub fn attachments_schema() -> SchemaRef {
    let text = |name: &str| Field::new(name, DataType::Utf8, true);
    Arc::new(Schema::new(vec![
        text("session_id"),
        text("message_uuid"),
        text("digest"),
        text("media_type"),
        Field::new("size", DataType::Int64, true),
        Blob::field("bytes"),
    ]))
}

/// A user or assistant line of a transcript.
#[derive(Debug, PartialEq)]
struct Message {
    session_id: String,
    agent_id: Option<String>,
    uuid: String,
    parent_uuid: Option<String>,
    timestamp_ns: Option<i64>,
    role: String,
    message_id: Option<String>,
    model: Option<String>,
    is_meta: bool,
    /// The message's content blocks as JSON, images replaced by references.
    content: String,
}

/// An image a message carried, decoded.
#[derive(Debug, PartialEq)]
struct Image {
    session_id: String,
    message_uuid: String,
    /// The SHA-256 digest of `bytes`, in lowercase hexadecimal.
    digest: String,
    media_type: String,
    bytes: Vec<u8>,
}

/// What an upload's lines hold.
#[derive(Debug, Default)]
struct Parsed {
    messages: Vec<Message>,
    /// Each image once, however many messages carry it.
    images: Vec<Image>,
    /// Lines of other kinds, such as Claude Code's bookkeeping.
    skipped: usize,
    /// Lines that are not JSON objects, or messages without a UUID.
    unreadable: usize,
}

/// The messages and images of `lines`, JSON Lines of a transcript of session `session`.
fn parse(lines: &[u8], session: &str) -> Parsed {
    let mut parsed = Parsed::default();
    let mut digests = HashSet::new();
    for line in lines.split(|b| *b == b'\n') {
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let Ok(Value::Object(line)) = serde_json::from_slice::<Value>(line) else {
            parsed.unreadable += 1;
            continue;
        };
        let text = |key: &str| line.get(key).and_then(Value::as_str).map(str::to_owned);
        let role = match line.get("type").and_then(Value::as_str) {
            Some(role @ ("user" | "assistant")) => role.to_owned(),
            _ => {
                parsed.skipped += 1;
                continue;
            }
        };
        let (Some(uuid), Some(message)) = (text("uuid"), line.get("message")) else {
            parsed.unreadable += 1;
            continue;
        };
        let session_id = text("sessionId").unwrap_or_else(|| session.to_owned());
        let mut blocks = match message.get("content") {
            Some(Value::Array(blocks)) => blocks.clone(),
            Some(Value::String(text)) => vec![json!({ "type": "text", "text": text })],
            _ => Vec::new(),
        };
        let mut images = Vec::new();
        outline_images(&mut blocks, &mut images);
        for (digest, media_type, bytes) in images {
            if digests.insert(digest.clone()) {
                parsed.images.push(Image {
                    session_id: session_id.clone(),
                    message_uuid: uuid.clone(),
                    digest,
                    media_type,
                    bytes,
                });
            }
        }
        let message_text = |key: &str| message.get(key).and_then(Value::as_str).map(str::to_owned);
        parsed.messages.push(Message {
            agent_id: text("agentId"),
            parent_uuid: text("parentUuid"),
            timestamp_ns: text("timestamp")
                .and_then(|at| chrono::DateTime::parse_from_rfc3339(&at).ok())
                .and_then(|at| at.timestamp_nanos_opt()),
            role,
            message_id: message_text("id"),
            model: message_text("model"),
            is_meta: line.get("isMeta").and_then(Value::as_bool).unwrap_or(false),
            content: Value::Array(blocks).to_string(),
            session_id,
            uuid,
        });
    }
    parsed
}

/// Replace each base64 image among `blocks`, and among the content of their tool results, by
/// `{"type": "image", "attachment": <digest>, "media_type": ...}`, and add its digest, type and
/// bytes to `images`. An image of a type the app does not serve keeps only its type.
fn outline_images(blocks: &mut [Value], images: &mut Vec<(String, String, Vec<u8>)>) {
    for block in blocks {
        match block.get("type").and_then(Value::as_str) {
            Some("image") => *block = outlined(block, images),
            Some("tool_result") => {
                if let Some(Value::Array(content)) = block.get_mut("content") {
                    outline_images(content, images);
                }
            }
            _ => {}
        }
    }
}

fn outlined(block: &Value, images: &mut Vec<(String, String, Vec<u8>)>) -> Value {
    let source = block.get("source");
    let field = |key: &str| source.and_then(|s| s.get(key)).and_then(Value::as_str);
    let media_type = field("media_type");
    let bytes = match (field("type"), field("data")) {
        (Some("base64"), Some(data)) => STANDARD.decode(data).ok(),
        _ => None,
    };
    match (media_type, bytes) {
        (Some(media_type), Some(bytes)) if IMAGE_TYPES.contains(&media_type) => {
            let digest = hex(&Sha256::digest(&bytes));
            images.push((digest.clone(), media_type.to_owned(), bytes));
            json!({ "type": "image", "attachment": digest, "media_type": media_type })
        }
        _ => json!({ "type": "image", "media_type": media_type, "omitted": true }),
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// `messages` as `transcript` rows of `agent`'s.
fn transcript_rows(messages: &[Message], agent: &str) -> Result<RecordBatch> {
    let text = |value: fn(&Message) -> Option<&str>| -> ArrayRef {
        Arc::new(messages.iter().map(value).collect::<StringArray>())
    };
    let columns: Vec<ArrayRef> = vec![
        text(|m| Some(&m.session_id)),
        text(|m| m.agent_id.as_deref()),
        text(|m| Some(&m.uuid)),
        text(|m| m.parent_uuid.as_deref()),
        Arc::new(
            messages
                .iter()
                .map(|m| m.timestamp_ns)
                .collect::<TimestampNanosecondArray>(),
        ),
        Arc::new(StringArray::from(vec![agent; messages.len()])),
        text(|m| Some(&m.role)),
        text(|m| m.message_id.as_deref()),
        text(|m| m.model.as_deref()),
        Arc::new(
            messages
                .iter()
                .map(|m| Some(m.is_meta))
                .collect::<BooleanArray>(),
        ),
        text(|m| Some(&m.content)),
    ];
    Ok(RecordBatch::try_new(transcript_schema(), columns)?)
}

/// `images` as `attachments` rows, with `blobs`, their packed payloads in order.
fn attachment_rows(images: &[&Image], blobs: ArrayRef) -> Result<RecordBatch> {
    let text = |value: fn(&Image) -> &str| -> ArrayRef {
        Arc::new(
            images
                .iter()
                .map(|i| Some(value(i)))
                .collect::<StringArray>(),
        )
    };
    let columns: Vec<ArrayRef> = vec![
        text(|i| &i.session_id),
        text(|i| &i.message_uuid),
        text(|i| &i.digest),
        text(|i| &i.media_type),
        Arc::new(
            images
                .iter()
                .map(|i| Some(i.bytes.len() as i64))
                .collect::<Int64Array>(),
        ),
        blobs,
    ];
    Ok(RecordBatch::try_new(attachments_schema(), columns)?)
}

/// The session an upload names in `x-agents-session`: Claude Code's session ID.
fn upload_session(headers: &HeaderMap) -> Result<String, ApiError> {
    headers
        .get("x-agents-session")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|id| {
            (1..=128).contains(&id.len())
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        })
        .map(str::to_owned)
        .ok_or_else(|| ApiError::new(400, "Name the session in x-agents-session."))
}

/// `POST /v1/transcripts`: JSON Lines of a Claude Code transcript, gzip or not, with the key in
/// `x-agents-key` or as a bearer token, the session in `x-agents-session` and the agent in
/// `x-agents-agent`. Lines that are not user or assistant messages are skipped and lines that do
/// not parse are counted, rather than failing the upload. Answered once the messages are stored
/// in the key's Project, with how many of each there were.
pub async fn upload(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let tenant = state.tenants.keyed(&state.store, &headers).await?;
    if tenant.project == state.config.platform.project {
        return Err(ApiError::new(403, "The demo takes no transcripts."));
    }
    let session = upload_session(&headers)?;
    let agent = headers
        .get("x-agents-agent")
        .and_then(|v| v.to_str().ok())
        .filter(|agent| {
            (1..=32).contains(&agent.len())
                && agent.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
        })
        .unwrap_or("claude_code")
        .to_owned();
    let lines = decoded(&headers, &body, MAX_UPLOAD_BYTES)?;
    let parsed = parse(&lines, &session);
    let unavailable = |error: anyhow::Error| {
        let message: String = format!("{error:#}").chars().take(300).collect();
        log!("transcript upload to {} failed: {message}", tenant.project);
        state.tenants.reopen(&tenant.project);
        ApiError::new(503, "The transcript could not be stored; send it again.")
    };
    let transcript = state
        .tenants
        .transcript(&state.config, &tenant)
        .await
        .map_err(unavailable)?;
    let mut stored_images = 0;
    if !parsed.images.is_empty() {
        let installation = state
            .tenants
            .installation(&state.config, &tenant.organization)
            .await
            .map_err(unavailable)?;
        let project = installation
            .project(&tenant.project)
            .map_err(|e| unavailable(e.into()))?;
        stored_images =
            write_attachments(project.client(), &tenant.project, &session, &parsed.images)
                .await
                .map_err(unavailable)?;
    }
    if !parsed.messages.is_empty() {
        let rows = transcript_rows(&parsed.messages, &agent).map_err(ApiError::internal)?;
        let pieces = record_batches(&rows, RECORD_BATCH_BYTES).map_err(ApiError::internal)?;
        ingest(&transcript, &pieces).await.map_err(unavailable)?;
    }
    Ok(Json(json!({
        "messages": parsed.messages.len(),
        "attachments": stored_images,
        "skipped": parsed.skipped,
        "unreadable": parsed.unreadable,
    })))
}

/// Write the `images` of `session` that `attachments` lacks as its next version, and return how
/// many it wrote. The images that an earlier upload stored are found by a scan of the session's
/// digests, so a retried upload stores none twice.
async fn write_attachments(
    client: &Client,
    project: &str,
    session: &str,
    images: &[Image],
) -> Result<usize> {
    let mut attempt = 1;
    loop {
        let head = main_head(client, project).await?;
        let table = head.table(ATTACHMENTS).await?;
        let stored = stored_digests(&table, session).await?;
        let new: Vec<&Image> = images
            .iter()
            .filter(|image| !stored.contains(&image.digest))
            .collect();
        if new.is_empty() {
            return Ok(0);
        }
        let mut writer = table.writer().await?;
        let mut pack = writer.blob_pack();
        for image in &new {
            pack.push(image.bytes.clone(), Some(&image.media_type));
        }
        let blobs = pack.finish().await?;
        writer
            .append((attachments_schema(), vec![attachment_rows(&new, blobs)?]))
            .await?;
        let written = writer.finish().await?;
        let mut commit = head
            .commit()
            .message(format!("Add {} images of session {session}", new.len()));
        commit.update_table(&written)?;
        match commit.publish().await {
            Ok(_) => return Ok(new.len()),
            Err(error) if attempt < PUBLISH_ATTEMPTS => {
                log!("publishing attachments of {project} starts again: {error}");
                attempt += 1;
            }
            Err(error) => return Err(anyhow!(error).context("publish attachments")),
        }
    }
}

/// The digests of the images `table` holds for `session`.
async fn stored_digests(table: &Table, session: &str) -> Result<HashSet<String>> {
    let scan = table
        .scan(ScanOptions {
            columns: Some(vec!["digest".to_owned()]),
            filter: Some(expression(of_session(session))?),
            ..ScanOptions::default()
        })
        .await?;
    let rows = read_all(scan).await?;
    let digests = strings(column(&rows, "digest")?.as_ref())?;
    Ok(digests.iter().flatten().map(str::to_owned).collect())
}

fn of_session(session: &str) -> Expr {
    expr::eq(expr::col("session_id"), expr::lit(session))
}

/// Table `name` as the viewer reads it, or `None` when the Project has none: a Project that
/// never took a transcript, and the demo, have no transcript tables.
async fn read_transcript_table(
    state: &AppState,
    headers: &HeaderMap,
    project: &str,
    name: &str,
) -> Result<Option<Table>, ApiError> {
    match read_table(state, headers, project, name).await {
        Ok(table) => Ok(Some(table)),
        Err(error) if error.status.as_u16() == 404 => Ok(None),
        Err(error) => Err(error),
    }
}

/// `GET /api/projects/{project}/conversations/{id}/transcript`: the conversation's uploaded
/// messages, its subagents' included, in the order they were written, each once, and its images'
/// digests, types and sizes. Both are empty when no transcript was uploaded.
pub async fn transcript(
    State(state): State<AppState>,
    scope: ProjectScope,
    headers: HeaderMap,
    Path((_, conversation_id)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    let (messages, attachments) = tokio::try_join!(
        read_transcript_table(&state, &headers, &scope.id, TRANSCRIPT),
        read_transcript_table(&state, &headers, &scope.id, ATTACHMENTS),
    )?;
    let read = async {
        let messages = match messages {
            Some(table) => json_columns(&read_messages(&table, &conversation_id).await?)?,
            None => json!({}),
        };
        let attachments = match attachments {
            Some(table) => json_columns(&read_attachments(&table, &conversation_id).await?)?,
            None => json!({}),
        };
        anyhow::Ok(json!({ "messages": messages, "attachments": attachments }))
    };
    Ok(Json(read.await.map_err(ApiError::internal)?))
}

/// Session `session`'s messages by time, each UUID once: an upload sent again stores its
/// messages again.
async fn read_messages(table: &Table, session: &str) -> Result<RecordBatch> {
    let scan = table
        .scan(ScanOptions {
            columns: Some(
                [
                    "agent_id",
                    "message_uuid",
                    "parent_uuid",
                    "timestamp",
                    "role",
                    "message_id",
                    "model",
                    "is_meta",
                    "content",
                ]
                .map(str::to_owned)
                .to_vec(),
            ),
            filter: Some(expression(of_session(session))?),
            ..ScanOptions::default()
        })
        .await?;
    in_time_order(&read_all(scan).await?)
}

/// Messages `rows` by time, each UUID once, the first stored.
fn in_time_order(rows: &RecordBatch) -> Result<RecordBatch> {
    let times = i64_values(column(rows, "timestamp")?.as_ref())?;
    let mut order: Vec<usize> = (0..rows.num_rows()).collect();
    order.sort_by_key(|i| (times[*i].unwrap_or(i64::MAX), *i));
    first_of_each(rows, order, "message_uuid")
}

/// Session `session`'s images, each digest once.
async fn read_attachments(table: &Table, session: &str) -> Result<RecordBatch> {
    let scan = table
        .scan(ScanOptions {
            columns: Some(
                ["message_uuid", "digest", "media_type", "size"]
                    .map(str::to_owned)
                    .to_vec(),
            ),
            filter: Some(expression(of_session(session))?),
            ..ScanOptions::default()
        })
        .await?;
    let rows = read_all(scan).await?;
    first_of_each(&rows, (0..rows.num_rows()).collect(), "digest")
}

/// The rows of `order`, in that order, without those whose `key` an earlier one had.
fn first_of_each(rows: &RecordBatch, order: Vec<usize>, key: &str) -> Result<RecordBatch> {
    let keys = strings(column(rows, key)?.as_ref())?;
    let mut seen = HashSet::new();
    let kept: UInt32Array = order
        .into_iter()
        .filter(|i| keys.is_valid(*i) && seen.insert(keys.value(*i)))
        .map(|i| i as u32)
        .collect();
    Ok(take_record_batch(rows, &kept)?)
}

/// `GET /api/projects/{project}/conversations/{id}/attachments/{digest}`: one of the
/// conversation's images, read through the `spql.Blob` it is stored as. Its address names its
/// digest, so the browser keeps it.
pub async fn attachment(
    State(state): State<AppState>,
    scope: ProjectScope,
    headers: HeaderMap,
    Path((_, conversation_id, digest)): Path<(String, String, String)>,
) -> Result<Response, ApiError> {
    let not_found = || ApiError::new(404, "Not Found");
    if digest.len() != 64
        || !digest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(not_found());
    }
    let table = read_transcript_table(&state, &headers, &scope.id, ATTACHMENTS)
        .await?
        .ok_or_else(not_found)?;
    let (media_type, bytes) = read_image(&table, &conversation_id, &digest)
        .await
        .map_err(ApiError::internal)?
        .ok_or_else(not_found)?;
    let content_type = if IMAGE_TYPES.contains(&media_type.as_str()) {
        HeaderValue::from_str(&media_type).map_err(ApiError::internal)?
    } else {
        HeaderValue::from_static("application/octet-stream")
    };
    Ok((
        [
            (CONTENT_TYPE, content_type),
            (CACHE_CONTROL, HeaderValue::from_static(IMAGE_CACHE)),
            (X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff")),
        ],
        Body::from(bytes),
    )
        .into_response())
}

/// The media type and bytes of session `session`'s image `digest`, if it has it. ScanDAL reads
/// the payload (`spql.io.fetch`), wherever the blob's pack keeps it.
async fn read_image(
    table: &Table,
    session: &str,
    digest: &str,
) -> Result<Option<(String, Vec<u8>)>> {
    let payload = expr::call(
        "spql.blob.bytes",
        vec![expr::call("spql.io.fetch", vec![expr::col("bytes")])],
    );
    let scan = table
        .scan(ScanOptions {
            projection: Some(vec![
                named("media_type", expr::col("media_type"))?,
                named("payload", payload)?,
            ]),
            filter: Some(expression(expr::and(
                of_session(session),
                expr::eq(expr::col("digest"), expr::lit(digest)),
            ))?),
            limit: Some(1),
            ..ScanOptions::default()
        })
        .await?;
    let rows = read_all(scan).await?;
    if rows.num_rows() == 0 {
        return Ok(None);
    }
    let media_types = strings(column(&rows, "media_type")?.as_ref())?;
    let payloads = cast(column(&rows, "payload")?, &DataType::Binary).context("cast to binary")?;
    let payloads = payloads.as_binary::<i32>();
    if payloads.is_null(0) {
        return Ok(None);
    }
    Ok(Some((
        media_types.value(0).to_owned(),
        payloads.value(0).to_vec(),
    )))
}

#[cfg(test)]
mod tests {
    use uuid::Uuid;

    use super::*;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\nnot really";

    fn line(value: Value) -> String {
        format!("{value}\n")
    }

    #[test]
    fn images_become_attachments_once_per_upload() {
        let data = STANDARD.encode(PNG);
        let image = json!({"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": data}});
        let body = [
            line(json!({
                "type": "user", "uuid": "u1", "sessionId": "s1", "timestamp": "2026-12-09T10:00:00.000Z",
                "message": {"role": "user", "content": [image.clone(), {"type": "text", "text": "look"}]},
            })),
            line(json!({
                "type": "user", "uuid": "u2", "parentUuid": "a1", "sessionId": "s1", "agentId": "abc",
                "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": [image]}]},
            })),
            line(json!({"type": "last-prompt", "sessionId": "s1"})),
            "{not json\n".to_owned(),
        ]
        .concat();
        let parsed = parse(body.as_bytes(), "s1");
        let digest = hex(&Sha256::digest(PNG));
        assert_eq!((parsed.skipped, parsed.unreadable), (1, 1));
        assert_eq!(parsed.images.len(), 1);
        assert_eq!(parsed.images[0].bytes, PNG);
        assert_eq!(parsed.images[0].message_uuid, "u1");
        let reference = json!({"type": "image", "attachment": digest, "media_type": "image/png"});
        let first: Value = serde_json::from_str(&parsed.messages[0].content).unwrap();
        assert_eq!(first[0], reference);
        assert_eq!(
            parsed.messages[0].timestamp_ns,
            Some(1_796_810_400_000_000_000)
        );
        let second: Value = serde_json::from_str(&parsed.messages[1].content).unwrap();
        assert_eq!(second[0]["content"][0], reference);
        assert_eq!(parsed.messages[1].agent_id.as_deref(), Some("abc"));
    }

    #[test]
    fn unsafe_image_types_keep_only_their_type() {
        let body = line(json!({
            "type": "user", "uuid": "u1",
            "message": {"role": "user", "content": [{"type": "image", "source": {"type": "base64", "media_type": "image/svg+xml", "data": STANDARD.encode("<svg/>")}}]},
        }));
        let parsed = parse(body.as_bytes(), "s1");
        assert!(parsed.images.is_empty());
        assert_eq!(parsed.messages[0].session_id, "s1");
        let content: Value = serde_json::from_str(&parsed.messages[0].content).unwrap();
        assert_eq!(
            content[0],
            json!({"type": "image", "media_type": "image/svg+xml", "omitted": true})
        );
    }

    #[test]
    fn rows_match_their_schemas() {
        let parsed = parse(
            line(json!({"type": "assistant", "uuid": "a1", "message": {"id": "m1", "model": "claude", "content": "hi"}})).as_bytes(),
            "s1",
        );
        assert_eq!(
            transcript_rows(&parsed.messages, "claude_code")
                .unwrap()
                .num_rows(),
            1
        );
        let image = Image {
            session_id: "s1".to_owned(),
            message_uuid: "a1".to_owned(),
            digest: hex(&Sha256::digest(PNG)),
            media_type: "image/png".to_owned(),
            bytes: PNG.to_vec(),
        };
        let blob = Blob::new(
            Uuid::new_v4(),
            Uuid::new_v4(),
            PNG.len() as u64,
            [0; 32],
            "image/png",
        );
        let rows = attachment_rows(&[&image], Blob::array(&[blob]).unwrap()).unwrap();
        assert_eq!(rows.num_rows(), 1);
    }

    #[test]
    fn a_message_sent_again_is_kept_once() {
        let parsed = parse(
            [
                line(json!({"type": "user", "uuid": "u1", "timestamp": "2026-12-09T10:00:01Z", "message": {"content": "b"}})),
                line(json!({"type": "user", "uuid": "u0", "timestamp": "2026-12-09T10:00:00Z", "message": {"content": "a"}})),
                line(json!({"type": "user", "uuid": "u1", "timestamp": "2026-12-09T10:00:01Z", "message": {"content": "b"}})),
            ]
            .concat()
            .as_bytes(),
            "s1",
        );
        let rows =
            in_time_order(&transcript_rows(&parsed.messages, "claude_code").unwrap()).unwrap();
        let uuids = strings(column(&rows, "message_uuid").unwrap().as_ref()).unwrap();
        assert_eq!(uuids.iter().flatten().collect::<Vec<_>>(), ["u0", "u1"]);
    }
}
