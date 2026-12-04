//! Spiral: the clients the backend acts through, the tables it names, and the Automations that
//! fold and maintain the live table.

use std::collections::BTreeMap;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use arrow_array::Array as _;
use arrow_array::cast::AsArray;
use arrow_array::types::Int64Type;
use futures::TryStreamExt as _;
use serde_json::{Value, json};
use spiral::emit::{Emit, SortKey, TopK};
use spiral::resources::applications::InstallationStatus;
use spiral::resources::task::{
    RunTriggerRequest, TaskSpecId, TaskTrigger, TriggerAction, TriggerDefinition,
    TriggerPageRequest, TriggerSource, TriggerSourceInterval,
};
use spiral::scandal::ScandalConfig;
use spiral::{
    Application, ApplicationInstallation, BranchHead, Client, ClientBuilder, Installation,
    ScanOptions, Table, VectorIndex,
};
use uuid::Uuid;

use crate::arrow_util::{column, read_all, row_ids};
use crate::config::Platform;
use crate::log;

/// The sessions the replay plays, which `build_pool.py` picks from SWE-chat's recorded events.
pub const POOL: &str = "replay_pool";
/// The table the replayer ingests into.
pub const LIVE: &str = "events";
/// Per batch, second and kind of event, the events and tokens of `LIVE` (see `rollup`).
pub const ACTIVITY: &str = "activity_by_second";
/// Per batch and session, what `LIVE` holds of each session (see `rollup`).
pub const SESSIONS: &str = "session_updates";
/// Per user prompt of `LIVE`, its embedding (see `vectors`).
pub const PROMPT_VECTORS: &str = "prompt_embeddings";
/// Per session of `LIVE`, the embedding of what it is about, from its first prompt on.
pub const SESSION_VECTORS: &str = "session_embeddings";
/// The Vector Indexes over the `embedding` of `PROMPT_VECTORS` and of `SESSION_VECTORS`.
pub const PROMPT_VECTOR_INDEX: &str = "prompt_vector_index";
pub const SESSION_VECTOR_INDEX: &str = "session_vector_index";
/// The pool's embeddings, which `embed_pool.py` made once; the roller attaches them to the replay.
pub const POOL_PROMPT_EMBEDDINGS: &str = "replay_pool_prompt_embeddings";
pub const POOL_SESSION_EMBEDDINGS: &str = "replay_pool_session_embeddings";
/// Folds append only to `main`.
pub const BRANCH: &str = "main";

pub const FOLD: (&str, u32) = ("spiral.table.fold", 1);
pub const MAINTENANCE: (&str, u32) = ("spiral.table.maintenance", 2);
pub const VECTOR_INDEX_REFRESH: (&str, u32) = ("spiral.vector_index.refresh", 2);
/// The shortest interval an Automation takes.
pub const MIN_INTERVAL_SECONDS: u32 = 60;
/// The column a scan names for each row's stable row ID. Folds append rows in batch order, with
/// row IDs above every row already in the table.
const ROW_ID: &str = "_row_id";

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
/// and writes storage through SPFS itself. The replayer moves every row it ingests twice, reading
/// and writing; here neither passes through the ScanDAL server.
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

/// An Automation that refreshes `index`, over `source`, from the latest version of `main` every
/// `every` seconds, adding the rows that came since its last build; its trigger ID.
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

/// Fold `table` until a fold finds nothing to append; return the versions published.
///
/// Nothing else may ingest into the table meanwhile, or this need not end. A fold the
/// Automation already runs or holds makes a request wait its turn, and one the overlap policy
/// skips is asked again.
pub async fn drain(client: &Client, project: &str, table: &str) -> Result<usize> {
    let trigger_id = *automations(client, project)
        .await?
        .get(&fold_name(table))
        .ok_or_else(|| {
            anyhow!(
                "{project} has no Automation '{}'; run `agent-traces setup`",
                fold_name(table)
            )
        })?;
    let handle = client.project(project)?;
    let mut published = 0;
    loop {
        let invocation = client
            .tasks()
            .run_trigger(
                project.to_owned(),
                trigger_id,
                RunTriggerRequest {
                    request_id: Uuid::new_v4(),
                },
            )
            .await?;
        let Some(task_id) = invocation.task_id else {
            tokio::time::sleep(Duration::from_secs(2)).await;
            continue;
        };
        let versions = handle.task(task_id).wait().await?.versions.len();
        if versions == 0 {
            return Ok(published);
        }
        published += versions;
        log!("  folded {table}: {versions} version(s)");
    }
}

/// The newest `batch_seq` among the rows of the folded table from row ID `from` on, and the newest
/// row ID: a watcher passes the row ID it saw last, so each look reads only the rows appended
/// since.
pub async fn folded_since(head: &BranchHead, from: u64) -> Result<(Option<i64>, Option<u64>)> {
    let table = head.table(LIVE).await?;
    let top = |column: &str| {
        Some(Emit::TopK(TopK {
            k: 1,
            keys: vec![SortKey {
                column: column.to_owned(),
                descending: Some(true),
                nulls_first: None,
            }],
        }))
    };
    let scan = table
        .scan(ScanOptions {
            columns: Some(vec!["batch_seq".to_owned()]),
            row_ids: row_ids(from..u64::MAX),
            row_id_column: Some(ROW_ID.to_owned()),
            emit: top(ROW_ID),
            ..ScanOptions::default()
        })
        .await?;
    let newest = read_all(scan).await?;
    let ids = arrow_cast::cast(column(&newest, ROW_ID)?, &arrow_schema::DataType::Int64)?;
    let ids = ids.as_primitive::<Int64Type>();
    let Some(newest_row) = (!ids.is_empty() && ids.is_valid(0)).then(|| ids.value(0) as u64) else {
        return Ok((None, None));
    };
    let scan = table
        .scan(ScanOptions {
            columns: Some(vec!["batch_seq".to_owned()]),
            row_ids: row_ids(from..newest_row + 1),
            emit: top("batch_seq"),
            ..ScanOptions::default()
        })
        .await?;
    let top = read_all(scan).await?;
    let batches = arrow_cast::cast(column(&top, "batch_seq")?, &arrow_schema::DataType::Int64)?;
    let batches = batches.as_primitive::<Int64Type>();
    let batch = (!batches.is_empty() && batches.is_valid(0)).then(|| batches.value(0));
    Ok((batch, Some(newest_row)))
}

/// The newest `batch_seq` in folded `table` and the row ID of one of its rows, or None when it
/// holds no rows. It reads every row; [`folded_since`] reads only those after a known row.
pub async fn newest_batch(head: &BranchHead, table: &str) -> Result<(Option<i64>, Option<u64>)> {
    let table = head.table(table).await?;
    let scan = table
        .scan(ScanOptions {
            columns: Some(vec!["batch_seq".to_owned()]),
            row_id_column: Some(ROW_ID.to_owned()),
            emit: Some(Emit::TopK(TopK {
                k: 1,
                keys: vec![SortKey {
                    column: "batch_seq".to_owned(),
                    descending: Some(true),
                    nulls_first: None,
                }],
            })),
            ..ScanOptions::default()
        })
        .await?;
    let top = read_all(scan).await?;
    let batches = arrow_cast::cast(column(&top, "batch_seq")?, &arrow_schema::DataType::Int64)?;
    let batches = batches.as_primitive::<Int64Type>();
    if batches.is_empty() || !batches.is_valid(0) {
        return Ok((None, None));
    }
    let ids = arrow_cast::cast(column(&top, ROW_ID)?, &arrow_schema::DataType::Int64)?;
    let ids = ids.as_primitive::<Int64Type>();
    Ok((
        Some(batches.value(0)),
        ids.is_valid(0).then(|| ids.value(0) as u64),
    ))
}

/// Root names of a project's catalog at `head` that name tables.
pub async fn table_names(head: &BranchHead) -> Result<Vec<String>> {
    Ok(head.table_names().await?)
}

/// Whether `head` binds `name` at the project root.
pub async fn has_table(head: &BranchHead, name: &str) -> Result<bool> {
    Ok(table_names(head).await?.iter().any(|table| table == name))
}

/// Every task of `spec` on `table`'s resource, counted by status.
pub async fn task_counts(
    client: &Client,
    project: &str,
    table: &Table,
    spec: &str,
) -> Result<BTreeMap<String, usize>> {
    let request = spiral::resources::task::ListTasksRequest {
        legacy_table_id: None,
        origin: None,
        page_size: Some(1000),
        page_token: None,
        parent_task_id: None,
        query: None,
        resource_id: Some(table.identity().resource_id),
        resource_role: None,
        status: None,
        task_spec_name: Some(spec.to_owned()),
        worker_pool_id: None,
        worker_session_id: None,
    };
    let tasks: Vec<_> = client
        .tasks()
        .list_tasks_list(project.to_owned(), request)
        .stream()
        .try_collect()
        .await?;
    let mut counts = BTreeMap::new();
    for task in tasks {
        let status = serde_json::to_value(&task.status)?
            .as_str()
            .unwrap_or("unknown")
            .to_owned();
        *counts.entry(status).or_insert(0) += 1;
    }
    Ok(counts)
}
