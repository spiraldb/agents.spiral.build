//! New Projects from Agents. An Application cannot create a Project itself, so Agents proposes a
//! Spiral Action that creates one with managed Workers; the viewer approves it in Studio, with
//! their own authority, and Studio sends them back to the Connect page, where the backend
//! connects the new Project. The installation reaches it because it reaches every Project of
//! the Organization, which Spiral requires of this step.

use anyhow::anyhow;
use axum::Json;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use serde_json::{Value, json};
use spiral::resources::actions::{
    ActionOutcome, ActionStepOutput, CreateActionRequest, ProposeCreateProjectStep,
    ProposedActionStep, ProposedStepOperation,
};
use uuid::Uuid;

use crate::db::Tenant;
use crate::ingest::{admit_change, connect_project};
use crate::log;
use crate::server::{ApiError, AppState};

/// The step whose output names the new Project.
const CREATE_PROJECT: &str = "create-project";
const SUGGESTED_ID_PREFIX: &str = "agents";
const SUGGESTED_DESCRIPTION: &str = "Coding agents' telemetry, sent by Agents";
const REASON: &str = "Agents writes your coding agents' telemetry to this Project's tables. \
                      Managed Workers keep the tables folded and compact.";

/// `POST /api/new-projects`: propose a new Project as the viewer's Organization's installation,
/// and answer the Studio page where the viewer reviews it, as `{studioUrl}`.
pub async fn propose(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    if !state.auth.same_origin(&headers) {
        return Err(ApiError::new(403, "Changes must come from the app."));
    }
    let caller = state.auth.caller(&headers)?;
    let installation = state
        .tenants
        .installation(&state.config, &caller.organization)
        .await
        .map_err(ApiError::internal)?;
    // Studio returns only to HTTPS pages; on a local stack the viewer comes back by hand.
    let return_uri = state
        .config
        .origin
        .starts_with("https://")
        .then(|| format!("{}/connect", state.config.origin));
    let request = CreateActionRequest {
        steps: vec![ProposedActionStep {
            id: CREATE_PROJECT.to_owned(),
            operation: ProposedStepOperation::CreateProject(ProposeCreateProjectStep {
                suggested_id_prefix: Some(SUGGESTED_ID_PREFIX.to_owned()),
                suggested_description: Some(SUGGESTED_DESCRIPTION.to_owned()),
            }),
        }],
        idempotency_key: Uuid::new_v4().to_string(),
        state: None,
        reason: Some(REASON.to_owned()),
        return_uri,
    };
    let proposed = installation
        .client()
        .actions()
        .create_action_request(request)
        .await
        .map_err(|error| {
            log!("proposing a new Project failed: {error:#}");
            ApiError::new(
                502,
                "Spiral did not take the request for a new Project. Does Agents reach every Project?",
            )
        })?;
    let interaction = proposed.interaction.ok_or_else(|| {
        ApiError::internal(anyhow!("Spiral named no Studio page for the new Project"))
    })?;
    Ok(Json(json!({ "studioUrl": interaction.studio_url })))
}

/// `POST /api/new-projects/{request_id}`: connect the Project the viewer approved, once Spiral
/// created it. Answers `{status}`: `pending` while the Action runs, `rejected` when it was
/// declined, expired or failed, or `ready` with the new `projectId`.
pub async fn finish(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(request_id): Path<Uuid>,
) -> Result<Json<Value>, ApiError> {
    if !state.auth.same_origin(&headers) {
        return Err(ApiError::new(403, "Changes must come from the app."));
    }
    let caller = state.auth.caller(&headers)?;
    let installation = state
        .tenants
        .installation(&state.config, &caller.organization)
        .await
        .map_err(ApiError::internal)?;
    // Another Organization's request, or none, reads as missing.
    let request = installation
        .client()
        .actions()
        .get_action_request(request_id)
        .await
        .map_err(|_| ApiError::new(404, "Not Found"))?;
    let project = match request.outcome {
        None => return Ok(Json(json!({ "status": "pending" }))),
        Some(ActionOutcome::Rejected(_)) => return Ok(Json(json!({ "status": "rejected" }))),
        Some(ActionOutcome::Completed(completed)) => match completed.outputs.get(CREATE_PROJECT) {
            Some(ActionStepOutput::Project(created)) => created.project_id.clone(),
            _ => {
                return Err(ApiError::internal(anyhow!(
                    "Action {request_id} completed without its new Project"
                )));
            }
        },
        Some(outcome) => {
            return Err(ApiError::internal(anyhow!(
                "Action {request_id} has an outcome Agents does not know: {outcome:?}"
            )));
        }
    };
    admit_change(&state, &headers, &project).await?;
    let tenant = Tenant {
        project,
        organization: caller.organization,
    };
    connect_project(&state, &tenant, &caller.user).await?;
    Ok(Json(
        json!({ "status": "ready", "projectId": tenant.project }),
    ))
}
