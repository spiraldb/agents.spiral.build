//! The backend's configuration, from `AGENT_TRACES_*` environment variables.

use std::env;
use std::fs;

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use url::Url;

/// Where Spiral is and who the backend acts as there: what every command needs.
#[derive(Clone, Debug)]
pub struct Platform {
    /// The Application's ID, which is also its public OAuth client ID.
    pub client_id: String,
    pub api_url: String,
    /// The OAuth issuer, exactly as its metadata names it.
    pub auth_url: String,
    /// The ScanDAL server that runs the Table operations of users' reads and operator commands.
    pub scandal_url: String,
    /// The SPFS endpoint that signs the replayer's storage requests: it runs its Table operations
    /// in its own ScanDAL, in this process.
    pub spfs_url: Url,
    /// Whether users' and the operator's Table operations also run in this process's ScanDAL
    /// rather than on the ScanDAL server: for a local stack that runs none.
    pub read_in_process: bool,
    pub project: String,
    pub installation_id: Option<String>,
    /// The Application's private JWK, which the replayer signs in with.
    pub app_key: Option<String>,
}

impl Platform {
    pub fn from_env() -> Result<Self> {
        let api_url = required("AGENT_TRACES_PLATFORM_API_URL")?
            .trim_end_matches('/')
            .to_owned();
        let app_key = match optional("AGENT_TRACES_APP_JWK_FILE") {
            Some(file) => Some(
                fs::read_to_string(&file)
                    .with_context(|| format!("read AGENT_TRACES_APP_JWK_FILE {file}"))?,
            ),
            None => optional("AGENT_TRACES_APP_JWK_JSON"),
        };
        let project = required("AGENT_TRACES_PROJECT")?;
        Ok(Self {
            client_id: required("AGENT_TRACES_APP_CLIENT_ID")?,
            api_url,
            auth_url: required("AGENT_TRACES_PLATFORM_AUTH_URL")?,
            scandal_url: required("AGENT_TRACES_SCANDAL_URL")?,
            spfs_url: Url::parse(&required("AGENT_TRACES_SPFS_URL")?)
                .context("AGENT_TRACES_SPFS_URL")?,
            read_in_process: optional("AGENT_TRACES_READ_IN_PROCESS").as_deref() == Some("on"),
            project,
            installation_id: optional("AGENT_TRACES_INSTALLATION_ID"),
            app_key,
        })
    }

    /// The installation and the Application key it signs in with, or why they are missing.
    pub fn installation(&self) -> Result<(&str, &str)> {
        match (&self.installation_id, &self.app_key) {
            (Some(installation), Some(key)) => Ok((installation, key)),
            _ => bail!(
                "acting as the installation needs AGENT_TRACES_INSTALLATION_ID and the Application key \
                 (AGENT_TRACES_APP_JWK_JSON or AGENT_TRACES_APP_JWK_FILE)"
            ),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Migrations {
    Apply,
    Verify,
}

/// Everything `serve` needs: the platform, the browser origin, cookies, the database and where
/// the replayer exports.
#[derive(Clone, Debug)]
pub struct Config {
    pub platform: Platform,
    /// The exact browser origin; sign-in redirects only to `<origin>/oauth/cookie/callback`.
    pub origin: String,
    /// The OAuth audience of user sessions: the API unless the stack grants another.
    pub resource: String,
    pub scandal_audience: String,
    pub cookie_key: Vec<u8>,
    pub database_url: String,
    pub migrations: Migrations,
    pub bind: String,
    pub run_replayer: bool,
    /// Whether the replayer's process also indexes the demo's traces (see `traces`).
    pub run_indexer: bool,
    /// Whether to serve the app's routes; a backend that only replays serves its readiness alone.
    pub serve_app: bool,
    /// Where the replayer's sessions export their OTLP logs, as connected agents do: the app's own
    /// `/v1/logs` unless the stack routes them elsewhere.
    pub otlp_endpoint: String,
}

impl Config {
    pub fn from_env() -> Result<Self> {
        let platform = Platform::from_env()?;
        let cookie_key = STANDARD
            .decode(required("AGENT_TRACES_BROWSER_COOKIE_KEY")?)
            .ok()
            .filter(|key| key.len() == 64)
            .ok_or_else(|| {
                anyhow!(
                    "AGENT_TRACES_BROWSER_COOKIE_KEY must be 64 random bytes in standard base64"
                )
            })?;
        let run_replayer = optional("AGENT_TRACES_REPLAYER").as_deref().unwrap_or("on") == "on";
        let serve_app = optional("AGENT_TRACES_APP").as_deref().unwrap_or("on") == "on";
        // Only a dedicated replayer starts the indexer by default.
        let run_indexer = run_replayer
            && optional("AGENT_TRACES_INDEXER").map_or(!serve_app, |value| value == "on");
        if !run_replayer && !serve_app {
            bail!(
                "AGENT_TRACES_REPLAYER and AGENT_TRACES_APP are both off: the backend would do nothing"
            );
        }
        if run_replayer && platform.installation().is_err() {
            bail!(
                "the replayer needs AGENT_TRACES_INSTALLATION_ID and the Application key \
                 (AGENT_TRACES_APP_JWK_JSON or AGENT_TRACES_APP_JWK_FILE); set AGENT_TRACES_REPLAYER=off to serve only"
            );
        }
        let migrations = match optional("AGENT_TRACES_DATABASE_MIGRATIONS").as_deref() {
            None | Some("verify") => Migrations::Verify,
            Some("apply") => Migrations::Apply,
            Some(_) => bail!("AGENT_TRACES_DATABASE_MIGRATIONS is apply or verify"),
        };
        let origin = origin(&required("AGENT_TRACES_PUBLIC_ORIGIN")?)?;
        Ok(Self {
            otlp_endpoint: optional("AGENT_TRACES_OTLP_ENDPOINT")
                .unwrap_or_else(|| format!("{origin}/v1/logs")),
            origin,
            resource: optional("AGENT_TRACES_PLATFORM_RESOURCE_URL")
                .unwrap_or_else(|| platform.api_url.clone()),
            scandal_audience: optional("AGENT_TRACES_SCANDAL_AUDIENCE")
                .unwrap_or_else(|| platform.scandal_url.clone()),
            cookie_key,
            database_url: required("AGENT_TRACES_DATABASE_URL")?,
            migrations,
            bind: optional("AGENT_TRACES_BIND").unwrap_or_else(|| "127.0.0.1:8081".to_owned()),
            run_replayer,
            run_indexer,
            serve_app,
            platform,
        })
    }

    pub fn secure_cookies(&self) -> bool {
        self.origin.starts_with("https://")
    }
}

fn optional(name: &str) -> Option<String> {
    env::var(name).ok().filter(|value| !value.is_empty())
}

fn required(name: &str) -> Result<String> {
    optional(name).ok_or_else(|| anyhow!("set {name}"))
}

/// `value` as an origin, `scheme://host[:port]` without a path.
fn origin(value: &str) -> Result<String> {
    let url = Url::parse(value).map_err(|_| anyhow!("not an origin: {value}"))?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !matches!(url.path(), "" | "/")
        || url.query().is_some()
        || url.fragment().is_some()
    {
        bail!("not an origin: {value}");
    }
    Ok(url.origin().ascii_serialization())
}
