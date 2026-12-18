//! Who a request comes from: the bearer token the app's Worker attaches.
//!
//! The Worker (`worker/`) holds the browser's session, refreshes its tokens, checks that changes
//! come from the app's own page, and forwards each API request with a Spiral access token: the
//! signed-in user's, or, for the demo Project, one narrowed to that Project alone. The backend
//! holds no session and sets no cookie. Reads go to Spiral with the forwarded token, so Spiral
//! decides what it reaches. Anything the backend does as the app's installation on a caller's
//! behalf first checks, with Spiral, which Organization the token's user belongs to and that
//! Agents is installed there: the token's own claims are not trusted for that.

use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::http::HeaderMap;
use axum::http::header::AUTHORIZATION;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use parking_lot::Mutex;
use serde::Deserialize;
use spiral::Client;
use spiral::resources::applications::InstallationStatus;
use tokio::sync::OnceCell;

use crate::config::Config;
use crate::log;
use crate::platform::{bearer_client, installation_organization};
use crate::server::ApiError;

/// The scopes the app's installation needs in an Organization: reading Projects and their
/// catalogs, writing the tables agents export to, and running their indexes.
pub const INSTALLATION_SCOPES: &str = "projects:read catalog:read catalog:write tables:read \
    tables:write compute:read compute:run";

/// The most clients and verified callers kept at once; past it the oldest go.
const MAX_ENTRIES: usize = 1000;
/// How long a verified Organization is trusted before Spiral is asked again, in seconds, so a
/// user removed from an Organization or an uninstalled app stops working within a minute.
const VERIFIED_SECONDS: i64 = 60;

fn now_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or_default()
}

/// A signed-in user, verified with Spiral, and their access token, for one request.
#[derive(Clone)]
pub struct Caller {
    /// The token's subject, for labels such as who made a key. Spiral has accepted the token.
    pub user: String,
    /// The Organization where the user's token reaches this app's active installation.
    pub organization: String,
    pub token: String,
    /// When the access token expires, in seconds since the epoch.
    pub expires: i64,
}

/// What the backend reads from a token without verifying it: Spiral verifies the token on use.
#[derive(Deserialize, Default)]
struct Claims {
    #[serde(default)]
    sub: Option<String>,
    #[serde(default)]
    exp: Option<i64>,
}

/// The request's bearer token and its unverified claims, or 401.
fn bearer(headers: &HeaderMap) -> Result<(String, Claims), ApiError> {
    let unauthorized = || ApiError::new(401, "sign in with Spiral");
    let token = headers
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .filter(|token| !token.is_empty())
        .ok_or_else(unauthorized)?;
    let claims = token
        .split('.')
        .nth(1)
        .and_then(|payload| URL_SAFE_NO_PAD.decode(payload).ok())
        .and_then(|payload| serde_json::from_slice::<Claims>(&payload).ok())
        .unwrap_or_default();
    if claims.exp.is_some_and(|exp| exp <= now_seconds()) {
        return Err(ApiError::new(401, "renew the session"));
    }
    Ok((token.to_owned(), claims))
}

/// Keeps at most `MAX_ENTRIES` entries that have not expired.
fn prune<T>(entries: &mut HashMap<String, (i64, T)>, now: i64) {
    entries.retain(|_, (until, _)| *until > now);
    if entries.len() >= MAX_ENTRIES {
        entries.clear();
    }
}

/// The clients requests read through, and who their tokens sign in.
pub struct Auth {
    config: Config,
    clients: Mutex<HashMap<String, (i64, Client)>>,
    verified: Mutex<HashMap<String, (i64, Caller)>>,
    /// The Organization of the app's own installation, which publishes the app and its demo.
    publisher: OnceCell<String>,
}

impl Auth {
    pub fn new(config: &Config) -> Self {
        Self {
            config: config.clone(),
            clients: Mutex::new(HashMap::new()),
            verified: Mutex::new(HashMap::new()),
            publisher: OnceCell::new(),
        }
    }

    /// A Spiral client with `token`, and nothing else. Clients are kept for the token's
    /// lifetime, so one session's reads share one ScanDAL capability.
    fn token_client(&self, token: &str, expires: i64) -> Result<Client, ApiError> {
        let mut clients = self.clients.lock();
        if let Some((_, client)) = clients.get(token) {
            return Ok(client.clone());
        }
        prune(&mut clients, now_seconds());
        let client = bearer_client(&self.config.platform, token).map_err(ApiError::internal)?;
        clients.insert(token.to_owned(), (expires, client.clone()));
        Ok(client)
    }

    /// A client with the request's token, for reads Spiral authorizes: a user's own Projects or
    /// the demo through its narrowed token. Nothing about the caller is checked here.
    pub fn read_client(&self, headers: &HeaderMap) -> Result<Client, ApiError> {
        let (token, claims) = bearer(headers)?;
        let expires = claims
            .exp
            .unwrap_or_else(|| now_seconds() + VERIFIED_SECONDS);
        self.token_client(&token, expires)
    }

    /// The signed-in user of a request, once Spiral confirms their token reaches this app's
    /// active installation in their Organization; else 401 or 403.
    pub async fn caller(&self, headers: &HeaderMap) -> Result<Caller, ApiError> {
        let (token, claims) = bearer(headers)?;
        let now = now_seconds();
        if let Some((_, caller)) = self
            .verified
            .lock()
            .get(&token)
            .filter(|(until, _)| *until > now)
        {
            return Ok(caller.clone());
        }
        let expires = claims.exp.unwrap_or(now + VERIFIED_SECONDS);
        let organization = self.active_installation(&token, expires).await?;
        let caller = Caller {
            user: claims.sub.unwrap_or_default(),
            organization,
            token: token.clone(),
            expires,
        };
        let mut verified = self.verified.lock();
        prune(&mut verified, now);
        verified.insert(
            token,
            ((now + VERIFIED_SECONDS).min(expires), caller.clone()),
        );
        Ok(caller)
    }

    /// A Spiral client with the caller's credential, and nothing else.
    pub fn client(&self, caller: &Caller) -> Result<Client, ApiError> {
        self.token_client(&caller.token, caller.expires)
    }

    /// The Organization of this Application's active installation for a delegated user token.
    async fn active_installation(&self, token: &str, expires: i64) -> Result<String, ApiError> {
        let client = self.token_client(token, expires)?;
        let installation = client
            .installations()
            .for_user()
            .await
            .map_err(|_| ApiError::new(401, "the token was not accepted"))?;
        let info = installation.as_ref().map(|found| found.info());
        let Some(info) = info.filter(|info| {
            info.application_id == self.config.platform.client_id
                && info.status == InstallationStatus::Active
        }) else {
            return Err(ApiError::new(
                403,
                "Agents is not installed for your Organization",
            ));
        };
        Ok(info.organization_id.clone())
    }

    /// Whether `organization` publishes the app and its demo. Its members administer the app,
    /// such as the demo's load generator.
    async fn is_publisher(&self, organization: &str) -> bool {
        let publisher = self
            .publisher
            .get_or_try_init(|| installation_organization(&self.config.platform))
            .await;
        match publisher {
            Ok(publisher) => publisher == organization,
            Err(error) => {
                log!("reading the app's own Organization failed: {error:#}");
                false
            }
        }
    }

    /// The signed-in user of a request who administers the app, or 404 like a missing route.
    pub async fn admin(&self, headers: &HeaderMap) -> Result<Caller, ApiError> {
        let caller = self.caller(headers).await?;
        if self.is_publisher(&caller.organization).await {
            Ok(caller)
        } else {
            Err(ApiError::new(404, "Not Found"))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::http::HeaderValue;
    use axum::routing::get;
    use axum::{Json, Router};
    use serde_json::{Value, json};
    use tokio::net::TcpListener;

    use crate::config::{Migrations, Platform};

    use super::*;

    /// Spiral's `GET /api/apps/user/installation`, answering `installation` and counting calls.
    struct MockPlatform {
        installation: Value,
        calls: usize,
    }

    async fn mock_platform(
        status: &str,
    ) -> (Auth, Arc<Mutex<MockPlatform>>, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let platform = Arc::new(Mutex::new(MockPlatform {
            installation: installation(status, &url),
            calls: 0,
        }));
        let app = Router::new().route(
            "/api/apps/user/installation",
            get({
                let platform = Arc::clone(&platform);
                move || {
                    let platform = Arc::clone(&platform);
                    async move {
                        let mut platform = platform.lock();
                        platform.calls += 1;
                        Json(json!({ "installation": platform.installation }))
                    }
                }
            }),
        );
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let config = Config {
            platform: Platform {
                client_id: "client_agents".to_owned(),
                api_url: url.clone(),
                auth_url: url.clone(),
                scandal_url: url.clone(),
                spfs_url: url.parse().unwrap(),
                read_in_process: false,
                project: "shared-demo".to_owned(),
                installation_id: None,
                app_key: None,
            },
            origin: url.clone(),
            database_url: "postgres://localhost/unused".to_owned(),
            migrations: Migrations::Verify,
            bind: "127.0.0.1:0".to_owned(),
            run_replayer: false,
            run_indexer: false,
            serve_app: true,
            otlp_endpoint: format!("{url}/v1/logs"),
        };
        (Auth::new(&config), platform, task)
    }

    fn installation(status: &str, url: &str) -> Value {
        json!({
            "apiUrl": url,
            "id": "inst_customer",
            "applicationId": "client_agents",
            "organizationId": "org_customer",
            "status": status,
            "requestedScopes": ["tables:read"],
            "approvedScopes": ["tables:read"],
        })
    }

    #[tokio::test]
    async fn the_organization_comes_from_spiral_not_the_token() {
        let (auth, platform, task) = mock_platform("active").await;
        let forged = token(&format!(
            r#"{{"sub":"user_1","exp":{},"org_id":"org_publisher"}}"#,
            now_seconds() + 600
        ));
        let request = headers(&format!("Bearer {forged}"));
        let caller = auth.caller(&request).await.unwrap();
        assert_eq!(
            (caller.user.as_str(), caller.organization.as_str()),
            ("user_1", "org_customer")
        );
        // The answer is kept for a minute, not asked again for every request.
        auth.caller(&request).await.unwrap();
        assert_eq!(platform.lock().calls, 1);
        task.abort();
    }

    #[tokio::test]
    async fn an_inactive_installation_is_refused() {
        let (auth, _, task) = mock_platform("suspended").await;
        let request = headers(&format!("Bearer {}", token(r#"{"sub":"user_1"}"#)));
        assert_eq!(
            auth.caller(&request).await.err().unwrap().status.as_u16(),
            403
        );
        task.abort();
    }

    fn token(claims: &str) -> String {
        format!("e30.{}.signature", URL_SAFE_NO_PAD.encode(claims))
    }

    fn headers(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(AUTHORIZATION, HeaderValue::from_str(value).unwrap());
        headers
    }

    #[test]
    fn a_request_without_a_bearer_token_must_sign_in() {
        assert_eq!(
            bearer(&HeaderMap::new()).err().unwrap().status.as_u16(),
            401
        );
        assert_eq!(
            bearer(&headers("Basic abc")).err().unwrap().status.as_u16(),
            401
        );
        assert_eq!(
            bearer(&headers("Bearer ")).err().unwrap().status.as_u16(),
            401
        );
    }

    #[test]
    fn an_expired_token_asks_for_renewal() {
        let expired = token(&format!(r#"{{"sub":"u","exp":{}}}"#, now_seconds() - 1));
        let error = bearer(&headers(&format!("Bearer {expired}")))
            .err()
            .unwrap();
        assert_eq!(
            (error.status.as_u16(), error.detail.as_str()),
            (401, Some("renew the session"))
        );
    }

    #[test]
    fn claims_label_the_caller_but_an_opaque_token_still_reaches_spiral() {
        let exp = now_seconds() + 600;
        let signed = token(&format!(
            r#"{{"sub":"user_1","exp":{exp},"org_id":"forged"}}"#
        ));
        let (found, claims) = bearer(&headers(&format!("Bearer {signed}"))).unwrap();
        assert_eq!(
            (found, claims.sub.as_deref(), claims.exp),
            (signed, Some("user_1"), Some(exp))
        );
        let (opaque, claims) = bearer(&headers("Bearer opaque")).unwrap();
        assert_eq!(
            (opaque.as_str(), claims.sub, claims.exp),
            ("opaque", None, None)
        );
    }
}
