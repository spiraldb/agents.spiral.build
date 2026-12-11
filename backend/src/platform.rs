//! Spiral: the clients the backend acts through, the tables it names, and the Automations that
//! fold and maintain the live table.

use std::collections::BTreeMap;

use anyhow::{Context, Result, anyhow, bail};
use futures::TryStreamExt as _;
use serde_json::{Value, json};
use spiral::resources::applications::InstallationStatus;
use spiral::resources::task::{
    TaskSpecId, TaskTrigger, TriggerAction, TriggerDefinition, TriggerPageRequest, TriggerSource,
    TriggerSourceInterval,
};
use spiral::scandal::ScandalConfig;
use spiral::{
    Application, ApplicationInstallation, BranchHead, Client, ClientBuilder, Installation, Table,
    VectorIndex,
};
use uuid::Uuid;

use crate::config::Platform;

/// The sessions the replay plays, which `build_pool.py` picks from SWE-chat's recorded events.
pub const POOL: &str = "replay_pool";
/// The table every connected agent's events go into, the demo's included.
pub const LIVE: &str = "events";
/// Folds append only to `main`.
pub const BRANCH: &str = "main";

pub const FOLD: (&str, u32) = ("spiral.table.fold", 1);
pub const MAINTENANCE: (&str, u32) = ("spiral.table.maintenance", 2);
pub const VECTOR_INDEX_REFRESH: (&str, u32) = ("spiral.vector_index.refresh", 2);
/// The shortest interval an Automation takes.
pub const MIN_INTERVAL_SECONDS: u32 = 60;

pub fn fold_name(table: &str) -> String {
    format!("Fold {table}")
}

pub fn maintenance_name(table: &str) -> String {
    format!("Maintain {table}")
}

pub fn refresh_name(index: &str) -> String {
    format!("Refresh {index}")
}

/// The Application's client acting as its installation, running Table operations on the ScanDAL
/// server. It signs in with the Application's private key and renews both credentials; it never
/// carries a user's token.
pub async fn installation_client(platform: &Platform) -> Result<Client> {
    let builder = Client::builder().scandal_url(&platform.scandal_url);
    as_installation(platform, builder).await
}

/// The installation's client running Table operations in a ScanDAL in this process, which reads
/// and writes storage through SPFS itself, so the replayer's read of the whole pool does not pass
/// through the ScanDAL server.
pub async fn embedded_installation_client(platform: &Platform) -> Result<Client> {
    let builder = Client::builder().embedded_scandal(ScandalConfig {
        spfs_endpoint: Some(platform.spfs_url.clone()),
        provider_roots: true,
        ..ScandalConfig::default()
    });
    as_installation(platform, builder).await
}

async fn as_installation(platform: &Platform, builder: ClientBuilder) -> Result<Client> {
    let (installation_id, key) = platform.installation()?;
    let application = builder
        .api_url(&platform.api_url)
        .auth_url(&platform.auth_url)
        .private_key(&platform.client_id, key)?
        .build()?;
    let installation = application
        .applications()
        .current()
        .installation(installation_id)
        .authenticate()
        .await
        .context("authenticate as the installation")?;
    Ok(installation.project(&platform.project)?.client().clone())
}

/// The Application itself, signed in with its private key, running Table operations on the
/// ScanDAL server once it authenticates as an installation.
pub fn application(platform: &Platform) -> Result<Application> {
    let key = platform.app_key.as_deref().ok_or_else(|| {
        anyhow!(
            "acting as the Application needs its key \
             (AGENT_TRACES_APP_JWK_JSON or AGENT_TRACES_APP_JWK_FILE)"
        )
    })?;
    let client = Client::builder()
        .scandal_url(&platform.scandal_url)
        .api_url(&platform.api_url)
        .auth_url(&platform.auth_url)
        .private_key(&platform.client_id, key)?
        .build()?;
    Ok(client.applications().current())
}

/// The Application's active installation in `organization`, authenticated as it.
pub async fn installation_in(
    application: &Application,
    organization: &str,
) -> Result<Installation> {
    let installations: Vec<ApplicationInstallation> =
        application.installations().stream().try_collect().await?;
    for found in installations {
        let details = found.get().await?;
        if details.installation.organization_id == organization
            && details.installation.status == InstallationStatus::Active
        {
            return found
                .authenticate()
                .await
                .with_context(|| format!("authenticate as the installation in {organization}"));
        }
    }
    bail!("Agents has no active installation in Organization {organization}")
}

/// The Organization of the configured installation.
pub async fn installation_organization(platform: &Platform) -> Result<String> {
    let (installation_id, _) = platform.installation()?;
    let details = application(platform)?
        .installation(installation_id)
        .get()
        .await
        .context("read the installation")?;
    Ok(details.installation.organization_id)
}

/// A client with a fixed bearer token, and nothing else.
pub fn bearer_client(platform: &Platform, token: &str) -> Result<Client> {
    let builder = if platform.read_in_process {
        Client::builder().embedded_scandal(ScandalConfig {
            spfs_endpoint: Some(platform.spfs_url.clone()),
            provider_roots: true,
            ..ScandalConfig::default()
        })
    } else {
        Client::builder().scandal_url(&platform.scandal_url)
    };
    Ok(builder
        .api_url(&platform.api_url)
        .auth_url(&platform.auth_url)
        .bearer_token(token)
        .build()?)
}

/// The head of `main` in `project`.
pub async fn main_head(client: &Client, project: &str) -> Result<BranchHead> {
    Ok(client.project(project)?.branch(BRANCH).await?)
}

/// The project's Automations by name, as trigger IDs.
pub async fn automations(client: &Client, project: &str) -> Result<BTreeMap<String, Uuid>> {
    let mut found = BTreeMap::new();
    let mut page_token = None;
    loop {
        let page = client
            .tasks()
            .list_triggers(
                project.to_owned(),
                TriggerPageRequest {
                    legacy_table_id: None,
                    page_token,
                    resource_id: None,
                },
            )
            .await?;
        for trigger in page.items {
            let TaskTrigger {
                definition,
                trigger_id,
                ..
            } = trigger;
            found.insert(definition.name, trigger_id);
        }
        match page.next_page_token {
            Some(token) if !token.is_empty() => page_token = Some(token),
            _ => return Ok(found),
        }
    }
}

/// An Automation that runs `spec` on `table` on `main` every `every` seconds; its trigger ID.
pub async fn create_automation(
    client: &Client,
    head: &BranchHead,
    name: &str,
    spec: (&str, u32),
    table: &Table,
    every: u32,
) -> Result<Uuid> {
    let input = json!({
        "readTarget": latest_on(head),
        "tableResourceId": table.identity().resource_id.to_string(),
    });
    create_trigger(client, head, name, spec, input, every).await
}

/// An Automation that refreshes `index` over `source` on `main` every `every` seconds with the
/// rows that came since its last build; its trigger ID.
pub async fn create_refresh_automation(
    client: &Client,
    head: &BranchHead,
    name: &str,
    index: &VectorIndex,
    source: &Table,
    every: u32,
) -> Result<Uuid> {
    let index_id = index.resource_id().to_string();
    let input = json!({
        "readTarget": latest_on(head),
        "vectorIndexId": index_id,
        "vectorIndexResourceId": index_id,
        "sourceResourceId": source.identity().resource_id.to_string(),
        "mode": "auto",
    });
    create_trigger(client, head, name, VECTOR_INDEX_REFRESH, input, every).await
}

fn latest_on(head: &BranchHead) -> Value {
    json!({"type": "latestOnBranch", "branchId": head.branch_id().to_string()})
}

async fn create_trigger(
    client: &Client,
    head: &BranchHead,
    name: &str,
    spec: (&str, u32),
    input: Value,
    every: u32,
) -> Result<Uuid> {
    let definition = TriggerDefinition {
        name: name.to_owned(),
        enabled: true,
        source: TriggerSource::Interval(TriggerSourceInterval {
            every_seconds: every,
            start_at_micros: None,
        }),
        action: TriggerAction {
            task_spec_id: TaskSpecId {
                name: spec.0.to_owned(),
                version: spec.1,
            },
            input,
            options: None,
        },
    };
    let project = head.project().id().to_string();
    Ok(client
        .tasks()
        .create_trigger(project, definition)
        .await?
        .trigger_id)
}

pub async fn delete_automation(client: &Client, project: &str, name: &str) -> Result<()> {
    if let Some(trigger_id) = automations(client, project).await?.get(name) {
        client
            .tasks()
            .delete_trigger(project.to_owned(), *trigger_id)
            .await?;
    }
    Ok(())
}

/// Root names of a project's catalog at `head` that name tables.
pub async fn table_names(head: &BranchHead) -> Result<Vec<String>> {
    Ok(head.table_names().await?)
}

/// Whether `head` binds `name` at the project root.
pub async fn has_table(head: &BranchHead, name: &str) -> Result<bool> {
    Ok(table_names(head).await?.iter().any(|table| table == name))
}
