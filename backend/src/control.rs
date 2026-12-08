//! `/api/replayer`: the replayer's settings and status, and changes to them.
//!
//! Viewers with an active Agents installation may read them. Changing them takes the user's own authority over the live
//! table: the user must be able to read `events` and hold `table:write` on its Project,
//! as the platform's permission check reports for that same user. The replayer itself writes as
//! the installation; this check decides only who may steer it.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::HeaderMap;
use parking_lot::Mutex;
use serde_json::{Value, json};
use spiral::api::authorization::PermissionBatchRequest;

use crate::auth::Caller;
use crate::platform::{BRANCH, LIVE};
use crate::projects::ProjectScope;
use crate::server::{ApiError, AppState};

const PERMISSION: &str = "table:write";
/// The most sessions the app may ask to replay at once, as the database bounds them.
const MAX_ACTIVE_SESSIONS: u32 = 100_000;
/// How long a permission decision serves the same user's later status reads.
const DECISION_TTL: Duration = Duration::from_secs(30);

/// Recent permission decisions by access token.
#[derive(Default)]
pub struct Decisions(Mutex<HashMap<String, (Instant, bool)>>);

/// A change of the replayer's settings; absent fields stay as they are.
#[derive(Debug, Default, PartialEq)]
struct Change {
    running: Option<bool>,
    active_sessions: Option<u32>,
}

impl Change {
    /// The change a request body asks for, validated as the app's form bounds it.
    fn parse(body: &[u8]) -> Result<Self, ApiError> {
        let value: Value = serde_json::from_slice(body).map_err(|error| {
            ApiError::unprocessable(
                "body",
                "json_invalid",
                format!("JSON decode error: {error}"),
            )
        })?;
        let Value::Object(fields) = value else {
            return Err(ApiError::unprocessable(
                "body",
                "model_attributes_type",
                "Input should be a valid dictionary or object to extract fields from",
            ));
        };
        let number = |name: &str| -> Result<Option<f64>, ApiError> {
            match fields.get(name) {
                None | Some(Value::Null) => Ok(None),
                Some(Value::Number(n)) => Ok(n.as_f64()),
                Some(Value::String(s)) => s.trim().parse().map(Some).map_err(|_| {
                    ApiError::unprocessable(name, "float_parsing", "Input should be a valid number")
                }),
                Some(_) => Err(ApiError::unprocessable(
                    name,
                    "float_type",
                    "Input should be a valid number",
                )),
            }
        };
        let running = match fields.get("running") {
            None | Some(Value::Null) => None,
            Some(Value::Bool(b)) => Some(*b),
            Some(Value::Number(n)) if n.as_f64() == Some(0.0) => Some(false),
            Some(Value::Number(n)) if n.as_f64() == Some(1.0) => Some(true),
            Some(Value::String(s)) => match s.to_ascii_lowercase().as_str() {
                "true" | "1" | "yes" | "on" | "t" | "y" => Some(true),
                "false" | "0" | "no" | "off" | "f" | "n" => Some(false),
                _ => {
                    return Err(ApiError::unprocessable(
                        "running",
                        "bool_parsing",
                        "Input should be a valid boolean",
                    ));
                }
            },
            Some(_) => {
                return Err(ApiError::unprocessable(
                    "running",
                    "bool_type",
                    "Input should be a valid boolean",
                ));
            }
        };
        let active_sessions = match number("activeSessions")? {
            None => None,
            Some(active) if active.fract() != 0.0 => {
                return Err(ApiError::unprocessable(
                    "activeSessions",
                    "int_from_float",
                    "Input should be a valid integer",
                ));
            }
            Some(active) if (1.0..=f64::from(MAX_ACTIVE_SESSIONS)).contains(&active) => {
                Some(active as u32)
            }
            Some(_) => {
                return Err(ApiError::unprocessable(
                    "activeSessions",
                    "range",
                    "Input should be at least 1 and at most 100000",
                ));
            }
        };
        Ok(Self {
            running,
            active_sessions,
        })
    }
}

/// Whether `caller` may change the replayer, from a recent decision unless `fresh`.
async fn can_change(state: &AppState, caller: &Caller, fresh: bool) -> bool {
    if !fresh
        && let Some((until, allowed)) = state.decisions.0.lock().get(&caller.token)
        && *until > Instant::now()
    {
        return *allowed;
    }
    let allowed = check(state, caller).await;
    let mut decisions = state.decisions.0.lock();
    if decisions.len() > 1000 {
        decisions.clear();
    }
    decisions.insert(
        caller.token.clone(),
        (Instant::now() + DECISION_TTL, allowed),
    );
    allowed
}

/// Only the demo has a replayer; another Project's answers like a missing route.
fn demo_only(scope: &ProjectScope) -> Result<(), ApiError> {
    if scope.is_demo {
        Ok(())
    } else {
        Err(ApiError::new(404, "Not Found"))
    }
}

async fn check(state: &AppState, caller: &Caller) -> bool {
    let Ok(client) = state.auth.client(caller) else {
        return false;
    };
    let project = &state.config.platform.project;
    // Reading the table first: a hidden table stops here, before any Project probe.
    let Ok(handle) = client.project(project) else {
        return false;
    };
    if handle.table(BRANCH, LIVE).await.is_err() {
        return false;
    }
    match client
        .authorization()
        .check_permissions(PermissionBatchRequest {
            permission: PERMISSION.to_owned(),
            resource_ids: vec![project.clone()],
        })
        .await
    {
        Ok(batch) => batch.decisions.first().is_some_and(|d| d.allowed),
        Err(_) => false,
    }
}

async fn describe(state: &AppState, caller: &Caller) -> Result<Value, ApiError> {
    let project = &state.config.platform.project;
    let settings = state
        .store
        .settings(project)
        .await
        .map_err(ApiError::internal)?;
    let status = state
        .store
        .status(project)
        .await
        .map_err(ApiError::internal)?;
    // How far folds had reached when the replay took its last batch.
    let fold = status
        .last_batch
        .as_ref()
        .and_then(|last| last.fold.as_ref())
        .map(|fold| {
            json!({
                "batch": fold.get("batch"),
                "waitingBatches": fold.get("waiting"),
                "lagMs": fold.get("lag_ms"),
                "measuredAt": fold.get("measured_at_ms"),
            })
        });
    let last_batch = status.last_batch.map(|last| {
        json!({
            "batchSeq": last.batch_seq,
            "rows": last.rows,
            "ingestedAt": last.ingested_at.timestamp_millis(),
        })
    });
    Ok(json!({
        "running": settings.running,
        "activeSessions": settings.active_sessions,
        "revision": settings.revision,
        "active": status.holder_active,
        "lastBatch": last_batch,
        // Rows ingested per second, over the last minute and the last 15 minutes.
        "rowsPerSecond": {
            "lastMinute": status.rows_last_minute as f64 / 60.0,
            "last15Minutes": status.rows_last_15_minutes as f64 / 900.0,
        },
        "fold": fold,
        "canChange": can_change(state, caller, false).await,
    }))
}

pub async fn get_replayer(
    State(state): State<AppState>,
    scope: ProjectScope,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    demo_only(&scope)?;
    state.auth.admit_demo(&headers).await?;
    let caller = state.auth.caller(&headers)?;
    Ok(Json(describe(&state, &caller).await?))
}

pub async fn put_replayer(
    State(state): State<AppState>,
    scope: ProjectScope,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    demo_only(&scope)?;
    let change = Change::parse(&body)?;
    if !state.auth.same_origin(&headers) {
        return Err(ApiError::new(403, "change the replayer from the app"));
    }
    let caller = state.auth.caller(&headers)?;
    if !can_change(&state, &caller, true).await {
        return Err(ApiError::new(
            404,
            format!("{LIVE} is not writable for you"),
        ));
    }
    let project = &state.config.platform.project;
    state
        .store
        .update_settings(
            project,
            &caller.user,
            change.running,
            change.active_sessions,
            None,
        )
        .await
        .map_err(ApiError::internal)?;
    Ok(Json(describe(&state, &caller).await?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changes_parse_and_stay_in_bounds() {
        let change = Change::parse(br#"{"running": true, "activeSessions": 500}"#).unwrap();
        assert_eq!(
            change,
            Change {
                running: Some(true),
                active_sessions: Some(500)
            }
        );
        assert!(Change::parse(br#"{"activeSessions": 0}"#).is_err());
        assert!(Change::parse(br#"{"activeSessions": 100001}"#).is_err());
        assert!(Change::parse(br#"{"activeSessions": 2.5}"#).is_err());
        assert!(Change::parse(b"[]").is_err());
        assert_eq!(Change::parse(b"{}").unwrap(), Change::default());
    }
}
