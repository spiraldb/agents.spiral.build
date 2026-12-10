//! `/api/projects/{project}/replayer`: the replay into that Project, its settings and status, and
//! changes to them. One replayer plays into one Project at a time: starting a Project's replay
//! pauses the one that ran, which the status names.
//!
//! Only the app's administrators, members of the Organization that publishes it, may read them;
//! to anyone else the route answers like a missing one, as it does for a Project the administrator
//! can neither read nor manage. Changing them also takes the user's own authority over the
//! Project's live table: it must exist, from Setup, and the user must be able to read `events` and
//! hold `table:write` on the Project, as the platform's permission check reports for that same
//! user. The replayer itself writes as the installation; these checks decide only who may steer it.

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
use crate::ingest::may_manage;
use crate::platform::{BRANCH, LIVE};
use crate::projects::ProjectScope;
use crate::reads::read_table;
use crate::server::{ApiError, AppState};

const PERMISSION: &str = "table:write";
/// The most sessions the app may ask to replay at once, as the database bounds them.
const MAX_ACTIVE_SESSIONS: u32 = 100_000;
/// How long a permission decision serves the same user's later status reads.
const DECISION_TTL: Duration = Duration::from_secs(30);

/// Recent permission decisions by access token and Project.
#[derive(Default)]
pub struct Decisions(Mutex<HashMap<(String, String), (Instant, bool)>>);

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

/// Whether `caller` may change the replay into `project`, from a recent decision unless `fresh`.
async fn can_change(state: &AppState, caller: &Caller, project: &str, fresh: bool) -> bool {
    let decision = (caller.token.clone(), project.to_owned());
    if !fresh
        && let Some((until, allowed)) = state.decisions.0.lock().get(&decision)
        && *until > Instant::now()
    {
        return *allowed;
    }
    let allowed = check(state, caller, project).await;
    let mut decisions = state.decisions.0.lock();
    if decisions.len() > 1000 {
        decisions.clear();
    }
    decisions.insert(decision, (Instant::now() + DECISION_TTL, allowed));
    allowed
}

/// Admit an administrator to `scope`'s replay: the demo's as a demo viewer, another Project's
/// only if they can read or manage it, else 404 like a missing route.
async fn admit(
    state: &AppState,
    scope: &ProjectScope,
    headers: &HeaderMap,
) -> Result<Caller, ApiError> {
    let caller = state.auth.admin(headers).await?;
    if scope.is_demo {
        state.auth.admit_demo(headers).await?;
    } else {
        let (readable, manage) = tokio::join!(
            read_table(state, headers, &scope.id, LIVE),
            may_manage(state, headers, &scope.id)
        );
        if readable.is_err() && !manage? {
            return Err(ApiError::new(404, "Not Found"));
        }
    }
    Ok(caller)
}

async fn check(state: &AppState, caller: &Caller, project: &str) -> bool {
    // Only a connected Project's tables take the replay's events; the demo is the replayer's own.
    if !state.store.is_tenant(project).await.unwrap_or(false) {
        return false;
    }
    let Ok(client) = state.auth.client(caller) else {
        return false;
    };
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
            resource_ids: vec![project.to_owned()],
        })
        .await
    {
        Ok(batch) => batch.decisions.first().is_some_and(|d| d.allowed),
        Err(_) => false,
    }
}

async fn describe(state: &AppState, caller: &Caller, project: &str) -> Result<Value, ApiError> {
    let settings = state
        .store
        .settings(project)
        .await
        .map_err(ApiError::internal)?;
    let status = state
        .store
        .status(project, &state.config.platform.project)
        .await
        .map_err(ApiError::internal)?;
    let running = state.store.running().await.map_err(ApiError::internal)?;
    let elsewhere = running
        .map(|(running, _)| running)
        .filter(|running| running != project);
    let last_round = status.last_round.map(|last| {
        json!({
            "round": last.round,
            "records": last.records,
            "recordedAt": last.recorded_at.timestamp_millis(),
        })
    });
    Ok(json!({
        "running": settings.running,
        "activeSessions": settings.active_sessions,
        "revision": settings.revision,
        "active": status.holder_active,
        "lastRound": last_round,
        // Records the endpoint accepted per second, over the last minute and the last 15 minutes.
        "recordsPerSecond": {
            "lastMinute": status.rows_last_minute as f64 / 60.0,
            "last15Minutes": status.rows_last_15_minutes as f64 / 900.0,
        },
        // The Project the replay plays into instead of this one, if it plays.
        "runningElsewhere": elsewhere,
        "canChange": can_change(state, caller, project, false).await,
    }))
}

pub async fn get_replayer(
    State(state): State<AppState>,
    scope: ProjectScope,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let caller = admit(&state, &scope, &headers).await?;
    Ok(Json(describe(&state, &caller, &scope.id).await?))
}

pub async fn put_replayer(
    State(state): State<AppState>,
    scope: ProjectScope,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let change = Change::parse(&body)?;
    if !state.auth.same_origin(&headers) {
        return Err(ApiError::new(403, "change the replayer from the app"));
    }
    let caller = admit(&state, &scope, &headers).await?;
    let project = &scope.id;
    if !can_change(&state, &caller, project, true).await {
        return Err(ApiError::new(
            404,
            format!("{LIVE} is not writable for you"),
        ));
    }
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
    Ok(Json(describe(&state, &caller, project).await?))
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
