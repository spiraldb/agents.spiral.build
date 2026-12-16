//! Projects: the demo, which the replay fills, and the viewer's own Spiral Projects that this
//! app's installation reaches, which agents fill through the OTLP receiver.
//!
//! Every page's route names its Project (`/api/projects/{project}/...`). Tenant reads use the
//! viewer's credential; a Project they cannot read answers like a missing one. The shared demo
//! reads as the app's installation for viewers with an active Agents installation. Only the demo
//! has the backend's in-memory copies; a tenant's pages read its tables. The load generator
//! replays into the demo or any connected Project (`control`).

use std::collections::HashMap;
use std::iter::once;

use axum::Json;
use axum::extract::{FromRequestParts, Path, State};
use axum::http::HeaderMap;
use axum::http::request::Parts;
use futures::TryStreamExt as _;
use serde_json::{Value, json};

use crate::auth::INSTALLATION_SCOPES;
use crate::log;
use crate::server::{ApiError, AppState};

/// The Project a request names in its path, and whether it is the demo.
pub struct ProjectScope {
    pub id: String,
    pub is_demo: bool,
}

impl FromRequestParts<AppState> for ProjectScope {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        let not_found = || ApiError::new(404, "Not Found");
        let Path(params) = Path::<HashMap<String, String>>::from_request_parts(parts, state)
            .await
            .map_err(|_| not_found())?;
        let id = params
            .get("project")
            .filter(|id| is_project_id(id))
            .cloned()
            .ok_or_else(not_found)?;
        let is_demo = id == state.config.platform.project;
        Ok(Self { id, is_demo })
    }
}

/// Whether `id` can name a Spiral Project: lowercase letters, digits and dashes.
fn is_project_id(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn missing_scopes(approved: &[String]) -> Vec<&'static str> {
    INSTALLATION_SCOPES
        .split_whitespace()
        .filter(|scope| !approved.iter().any(|granted| granted == scope))
        .collect()
}

/// `GET /api/projects`: the viewer's Projects that this app's installation in their Organization
/// reaches, then the demo, as `{projects: [{id, isDemo, lastExportAt}], demo, access}`.
/// `lastExportAt` is when the Project's keys last delivered an export, in milliseconds, or null:
/// one PostgreSQL read tells the pages whether a Project has had events without scanning it.
/// `access` describes Project access and lists the scopes that the installation lacks.
/// It links to the installation in Spiral Studio when Spiral supplies a URL.
pub async fn list(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let caller = state.auth.caller(&headers)?;
    let client = state.auth.client(&caller)?;
    let demo = state.config.platform.project.clone();
    let installations = client.installations();
    let (installation, configuration_url) = tokio::join!(
        installations.for_user(),
        configuration_url(&state, &caller.organization)
    );
    let installation = installation.map_err(ApiError::internal)?;
    let info = installation
        .as_ref()
        .map(|installation| installation.info());
    let missing = info
        .map(|info| missing_scopes(&info.approved_scopes))
        .unwrap_or_default();
    let mut ids: Vec<String> = match &installation {
        Some(installation) => installation
            .projects()
            .stream()
            .map_ok(|project| project.id().to_string())
            .try_collect()
            .await
            .map_err(ApiError::internal)?,
        None => Vec::new(),
    };
    ids.retain(|id| *id != demo);
    ids.sort();
    let listed: Vec<String> = ids.iter().cloned().chain(once(demo.clone())).collect();
    let last_exports = state
        .store
        .last_exports(&listed)
        .await
        .map_err(ApiError::internal)?;
    let projects: Vec<Value> = listed
        .iter()
        .map(|id| {
            json!({
                "id": id,
                "isDemo": *id == demo,
                "lastExportAt": last_exports.get(id).map(|at| at.timestamp_millis()),
            })
        })
        .collect();
    Ok(Json(json!({
        "projects": projects,
        "demo": demo,
        "access": {
            "allProjects": info.and_then(|info| info.approved_all_projects).unwrap_or(false),
            "configurationUrl": configuration_url,
            "missingScopes": missing,
        },
    })))
}

/// The Spiral page where `organization` chooses which Projects the app reaches, if Spiral names
/// one. The pages work without it, so a failed read only goes to the log.
async fn configuration_url(state: &AppState, organization: &str) -> Option<String> {
    let read = async {
        let installation = state
            .tenants
            .installation(&state.config, organization)
            .await?;
        anyhow::Ok(installation.get().await?.configuration_url)
    };
    read.await.unwrap_or_else(|error| {
        log!("reading the installation of {organization} failed: {error:#}");
        None
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_lists_only_the_scopes_an_older_installation_lacks() {
        let approved = [
            "projects:read",
            "catalog:read",
            "tables:read",
            "tables:write",
        ]
        .map(str::to_owned);
        assert_eq!(
            missing_scopes(&approved),
            ["catalog:write", "compute:read", "compute:run"]
        );
    }

    #[test]
    fn project_ids_are_slugs() {
        assert!(is_project_id("agent-traces-recovery-545686"));
        assert!(!is_project_id(""));
        assert!(!is_project_id("../etc"));
        assert!(!is_project_id("Agent Traces"));
    }
}
