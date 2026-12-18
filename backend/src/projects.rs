//! Projects: the demo, which the replay fills, and the viewer's own Spiral Projects that this
//! app's installation reaches, which agents fill through the OTLP receiver.
//!
//! Every page's API route names its Project (`/api/projects/{project}/...`); the page's own
//! addresses do not, and `/session` lists the Projects it may switch between. Tenant reads use the
//! viewer's credential; a Project they cannot read answers like a missing one. The shared demo
//! reads as the app's installation for viewers with an active Agents installation. Only the demo
//! has the backend's in-memory copies; a tenant's pages read its tables. The load generator
//! replays into the demo or any connected Project (`control`).

use std::collections::HashMap;

use axum::Json;
use axum::extract::{FromRequestParts, Path, State};
use axum::http::HeaderMap;
use axum::http::request::Parts;
use serde_json::{Value, json};

use crate::auth::INSTALLATION_SCOPES;
use crate::log;
use crate::reads::read_head;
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

/// `GET /api/viewer`: what the signed-in viewer may do in the app, as `{isAdmin, access}`.
/// `isAdmin` is whether they administer the app (the publisher's members). `access` describes
/// which of the Organization's Projects the installation reaches and the scopes it lacks, and
/// links to the installation in Spiral Studio when Spiral supplies a URL. `/session` lists the
/// Projects themselves.
pub async fn viewer(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let caller = state.auth.caller(&headers)?;
    let client = state.auth.client(&caller)?;
    let installations = client.installations();
    let (installation, configuration_url, admin) = tokio::join!(
        installations.for_user(),
        configuration_url(&state, &caller.organization),
        state.auth.admin(&headers),
    );
    let installation = installation.map_err(ApiError::internal)?;
    let info = installation
        .as_ref()
        .map(|installation| installation.info());
    let missing = info
        .map(|info| missing_scopes(&info.approved_scopes))
        .unwrap_or_default();
    Ok(Json(json!({
        "isAdmin": admin.is_ok(),
        "access": {
            "allProjects": info.and_then(|info| info.approved_all_projects).unwrap_or(false),
            "configurationUrl": configuration_url,
            "missingScopes": missing,
        },
    })))
}

/// `GET /api/projects/{project}/summary`: `{lastExportAt}`, when the Project's keys last delivered
/// an export, in milliseconds, or null. One PostgreSQL read tells the pages whether a Project has
/// had events without scanning it; the viewer must be able to read the Project first.
pub async fn summary(
    State(state): State<AppState>,
    scope: ProjectScope,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    read_head(&state, &headers, &scope.id).await?;
    let last_exports = state
        .store
        .last_exports(std::slice::from_ref(&scope.id))
        .await
        .map_err(ApiError::internal)?;
    Ok(Json(json!({
        "lastExportAt": last_exports.get(&scope.id).map(|at| at.timestamp_millis()),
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
