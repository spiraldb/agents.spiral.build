//! Browser sign-in through the backend, so the browser never holds a Spiral token.
//!
//! It serves the session routes `@spiraldb/appkit` expects: `POST /oauth/cookie/login` (the form
//! fields `returnTo` and `prompt`), `GET /oauth/cookie/callback`, `POST /oauth/cookie/logout` and
//! `GET /session`. The backend runs the authorization code flow with PKCE on the Application's
//! public client registration. After the callback it checks that the user's token works for this
//! Application's active installation in the user's Organization, then seals the session, the
//! access token and the refresh grant in separate host-only HttpOnly cookies. One sign-in lasts
//! up to seven days.
//!
//! Tenant reads and permission checks use the user's delegated credential. The shared demo
//! reads as the app's installation, after checking the viewer's own installation is active.
//! Any request renews a due access token from the refresh grant as it is served (`renew`), so
//! the page renews nothing itself. Cookie-authenticated changes must come from the app's own
//! origin.

use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aes_gcm::aead::{Aead, Payload};
use aes_gcm::{Aes256Gcm, KeyInit, Nonce};
use anyhow::{Result, anyhow};
use axum::extract::Request;
use axum::extract::{Query, State};
use axum::http::header::{CONTENT_TYPE, COOKIE, LOCATION, ORIGIN, SET_COOKIE};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::{Form, Json};
use base64::Engine as _;
use base64::engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD};
use futures::TryStreamExt as _;
use hkdf::Hkdf;
use parking_lot::Mutex;
use rand::RngCore as _;
use reqwest_middleware::ClientWithMiddleware;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use spiral::Client;
use spiral::resources::applications::InstallationStatus;
use spiral::resources::organization::OrganizationDetails;
use std::sync::Arc;

use tokio::sync::OnceCell;

use crate::config::Config;
use crate::log;
use crate::platform::{
    bearer_client, embedded_installation_client, installation_client, installation_organization,
};
use crate::server::{ApiError, AppState};

const WEEK: i64 = 7 * 24 * 3600;
pub const LOGIN: &str = "at_login";
pub const SESSION: &str = "at_session";
pub const ACCESS: &str = "at_access";
pub const GRANT: &str = "at_grant";
/// Spiral uses the sign-in request to propose the installation grant. The installation
/// publishes the events table and runs fold and maintenance Tasks. The backend uses the
/// user token only for reads and permission checks.
pub const INSTALLATION_SCOPES: &str = "projects:read catalog:read catalog:write tables:read \
                                       tables:write compute:read compute:run";
/// Renew an access token this long before it expires.
const ACCESS_MARGIN: f64 = 30.0;
const HTTP_TIMEOUT: Duration = Duration::from_secs(15);
/// How many signed-in users' clients the backend keeps.
const MAX_CLIENTS: usize = 1000;
/// Recheck a demo viewer's active installation at least once a minute.
const DEMO_ACCESS_SECONDS: i64 = 60;

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or_default()
}

fn now_seconds() -> i64 {
    now() as i64
}

fn random_token(bytes: usize) -> String {
    let mut buffer = vec![0u8; bytes];
    rand::rng().fill_bytes(&mut buffer);
    URL_SAFE_NO_PAD.encode(buffer)
}

/// Encrypts and authenticates cookie values; each cookie's name is bound into its seal.
pub struct Sealer {
    cipher: Aes256Gcm,
}

impl Sealer {
    pub fn new(key: &[u8]) -> Self {
        let mut derived = [0u8; 32];
        Hkdf::<Sha256>::new(None, key)
            .expand(b"agent-traces cookies", &mut derived)
            .expect("32 bytes is a valid HKDF-SHA256 length");
        Self {
            cipher: Aes256Gcm::new(&derived.into()),
        }
    }

    pub fn seal(&self, name: &str, value: &Map<String, Value>, expires: i64) -> String {
        let mut body = value.clone();
        body.insert("exp".to_owned(), json!(expires));
        let plaintext = serde_json::to_vec(&body).expect("JSON objects serialize");
        let mut nonce = [0u8; 12];
        rand::rng().fill_bytes(&mut nonce);
        let sealed = self
            .cipher
            .encrypt(
                Nonce::from_slice(&nonce),
                Payload {
                    msg: &plaintext,
                    aad: name.as_bytes(),
                },
            )
            .expect("AES-GCM encrypts any cookie");
        URL_SAFE_NO_PAD.encode([nonce.as_slice(), &sealed].concat())
    }

    /// The value of a cookie this backend sealed under `name`, unless it is unreadable or expired.
    pub fn open(&self, name: &str, sealed: Option<&str>) -> Option<Map<String, Value>> {
        let sealed = sealed.filter(|s| !s.is_empty())?;
        let padded = format!("{sealed}{}", "=".repeat((4 - sealed.len() % 4) % 4));
        let raw = URL_SAFE.decode(padded).ok()?;
        if raw.len() < 12 {
            return None;
        }
        let plaintext = self
            .cipher
            .decrypt(
                Nonce::from_slice(&raw[..12]),
                Payload {
                    msg: &raw[12..],
                    aad: name.as_bytes(),
                },
            )
            .ok()?;
        let value: Map<String, Value> = serde_json::from_slice(&plaintext).ok()?;
        let expires = value.get("exp").and_then(Value::as_f64).unwrap_or(0.0);
        (expires > now()).then_some(value)
    }
}

/// A signed-in user and their delegated access token, for one request.
pub struct Caller {
    pub user: String,
    /// The Organization the user signed in to.
    pub organization: String,
    pub token: String,
    /// When the access token expires, in seconds since the epoch.
    pub expires: i64,
}

/// Who a token signs in, and what the account menu shows of them: the claims `name`, `email`
/// and `picture`, and the Organization's `organizationName` and `organizationAvatarUrl`, each
/// present only when Spiral has it.
struct SignedIn {
    user: String,
    organization: String,
    profile: Map<String, Value>,
}

/// The cookies a request carries, by name.
pub fn cookies(headers: &HeaderMap) -> HashMap<String, String> {
    let mut found = HashMap::new();
    for header in headers.get_all(COOKIE) {
        let Ok(header) = header.to_str() else {
            continue;
        };
        for pair in header.split(';') {
            if let Some((name, value)) = pair.trim().split_once('=') {
                found
                    .entry(name.trim().to_owned())
                    .or_insert_with(|| value.trim().trim_matches('"').to_owned());
            }
        }
    }
    found
}

fn text_of(value: &Map<String, Value>, key: &str) -> Option<String> {
    value.get(key).and_then(Value::as_str).map(str::to_owned)
}

fn int_of(value: &Map<String, Value>, key: &str) -> i64 {
    value.get(key).and_then(Value::as_f64).unwrap_or(0.0) as i64
}

/// Sign-in, sessions and the clients signed-in users read through.
pub struct Auth {
    config: Config,
    sealer: Sealer,
    callback: String,
    http: ClientWithMiddleware,
    metadata: OnceCell<Map<String, Value>>,
    clients: Mutex<HashMap<String, (i64, Client)>>,
    demo_client: OnceCell<Client>,
    demo_viewers: Mutex<HashMap<String, i64>>,
    /// The Organization of the app's own installation, which publishes the demo: Spiral's.
    publisher: OnceCell<String>,
    /// Each refresh grant's redemption, by the grant's hash, kept for `RENEWAL_REUSE` seconds.
    renewals: Mutex<HashMap<String, RenewalSlot>>,
}

/// A refresh grant's redemption: the issued tokens and the user's profile, or why it failed.
type Renewal = Result<(Map<String, Value>, String, Map<String, Value>), (u16, String)>;

/// A grant's redemption once it has run, with when it ran.
type RenewalSlot = Arc<tokio::sync::Mutex<Option<(f64, Renewal)>>>;

/// How long a grant's redemption serves the requests that still carry the grant. The page's
/// parallel requests all arrive with it when the access token is due, and Spiral revokes the
/// whole sign-in when a public client redeems a spent refresh token, so only the first redeems it.
const RENEWAL_REUSE: f64 = 60.0;

impl Auth {
    pub fn new(config: &Config) -> Result<Self> {
        Ok(Self {
            sealer: Sealer::new(&config.cookie_key),
            callback: format!("{}/oauth/cookie/callback", config.origin),
            http: spiral::http::default_http_client()?,
            metadata: OnceCell::new(),
            clients: Mutex::new(HashMap::new()),
            demo_client: OnceCell::new(),
            demo_viewers: Mutex::new(HashMap::new()),
            publisher: OnceCell::new(),
            renewals: Mutex::new(HashMap::new()),
            config: config.clone(),
        })
    }

    pub fn same_origin(&self, headers: &HeaderMap) -> bool {
        headers.get(ORIGIN).and_then(|o| o.to_str().ok()) == Some(self.config.origin.as_str())
    }

    async fn metadata(&self) -> Result<&Map<String, Value>, ApiError> {
        self.metadata
            .get_or_try_init(|| async {
                let base = self.config.platform.auth_url.trim_end_matches('/');
                let response = self
                    .http
                    .get(format!("{base}/.well-known/oauth-authorization-server"))
                    .timeout(HTTP_TIMEOUT)
                    .send()
                    .await
                    .map_err(ApiError::internal)?;
                if !response.status().is_success() {
                    return Err(ApiError::internal(anyhow!(
                        "the auth server's metadata returned {}",
                        response.status()
                    )));
                }
                let metadata: Map<String, Value> =
                    response.json().await.map_err(ApiError::internal)?;
                if metadata.get("issuer").and_then(Value::as_str)
                    != Some(self.config.platform.auth_url.as_str())
                {
                    return Err(ApiError::internal(anyhow!(
                        "the auth server's issuer differs from AGENT_TRACES_PLATFORM_AUTH_URL"
                    )));
                }
                Ok(metadata)
            })
            .await
    }

    async fn endpoint(&self, name: &str) -> Result<Option<String>, ApiError> {
        Ok(self
            .metadata()
            .await?
            .get(name)
            .and_then(Value::as_str)
            .map(str::to_owned))
    }

    fn resources(&self) -> Vec<String> {
        let mut resources = vec![self.config.resource.clone()];
        if !resources.contains(&self.config.scandal_audience) {
            resources.push(self.config.scandal_audience.clone());
        }
        resources
    }

    fn cookie(&self, headers: &mut HeaderMap, name: &str, value: &str, max_age: i64, lax: bool) {
        let mut cookie = format!(
            "{name}={value}; HttpOnly; Max-Age={}; Path=/; SameSite={}",
            max_age.max(0),
            if lax { "lax" } else { "strict" }
        );
        if self.config.secure_cookies() {
            cookie.push_str("; Secure");
        }
        headers.append(
            SET_COOKIE,
            HeaderValue::from_str(&cookie).expect("cookie header"),
        );
    }

    fn clear(&self, headers: &mut HeaderMap, names: &[&str]) {
        for name in names {
            let mut cookie = format!(
                "{name}=\"\"; expires=Thu, 01 Jan 1970 00:00:00 GMT; HttpOnly; Max-Age=0; Path=/; SameSite=lax"
            );
            if self.config.secure_cookies() {
                cookie.push_str("; Secure");
            }
            headers.append(
                SET_COOKIE,
                HeaderValue::from_str(&cookie).expect("cookie header"),
            );
        }
    }

    /// Exchange `form` at the token endpoint for an issued bearer token.
    async fn tokens(&self, form: &[(&str, &str)]) -> Result<Map<String, Value>, ApiError> {
        let endpoint = self.endpoint("token_endpoint").await?.ok_or_else(|| {
            ApiError::internal(anyhow!("the auth server names no token endpoint"))
        })?;
        let resources = self.resources();
        let mut fields: Vec<(&str, &str)> = form.to_vec();
        fields.push(("client_id", &self.config.platform.client_id));
        fields.extend(resources.iter().map(|r| ("resource", r.as_str())));
        let response = self
            .http
            .post(endpoint)
            .form(&fields)
            .timeout(HTTP_TIMEOUT)
            .send()
            .await
            .map_err(ApiError::internal)?;
        match response.status() {
            StatusCode::OK => {}
            // The grant or the code was refused.
            StatusCode::BAD_REQUEST | StatusCode::UNAUTHORIZED => {
                return Err(ApiError::new(401, "Spiral did not issue a token"));
            }
            _ => return Err(ApiError::new(503, "Spiral is unavailable; try again")),
        }
        let issued: Map<String, Value> = response
            .json()
            .await
            .map_err(|_| ApiError::new(401, "Spiral issued an unexpected token"))?;
        let bearer = issued
            .get("token_type")
            .and_then(Value::as_str)
            .is_some_and(|t| t.eq_ignore_ascii_case("bearer"));
        let token = issued
            .get("access_token")
            .and_then(Value::as_str)
            .is_some_and(|t| !t.is_empty());
        if !bearer || !token {
            return Err(ApiError::new(401, "Spiral issued an unexpected token"));
        }
        Ok(issued)
    }

    /// The Organization of this Application's active installation for a delegated user token.
    async fn active_installation(&self, token: &str) -> Result<String, ApiError> {
        let client = Client::builder()
            .api_url(&self.config.platform.api_url)
            .auth_url(&self.config.platform.auth_url)
            .bearer_token(token)
            .build()
            .map_err(ApiError::internal)?;
        let installation =
            client
                .installations()
                .for_user()
                .await
                .map_err(|error| match error {
                    // Spiral could not be reached; the token may still be good.
                    spiral::Error::Http(_) => {
                        ApiError::new(503, "Spiral is unavailable; try again")
                    }
                    _ => ApiError::new(401, "the token was not accepted"),
                })?;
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

    /// The user and Organization a token signs in, once it has this Application's active
    /// installation in that Organization, with what the account menu shows of them.
    async fn verify(&self, token: &str) -> Result<SignedIn, ApiError> {
        let organization = self.active_installation(token).await?;
        let endpoint = self.endpoint("userinfo_endpoint").await?.ok_or_else(|| {
            ApiError::internal(anyhow!("the auth server names no userinfo endpoint"))
        })?;
        let response = self
            .http
            .get(endpoint)
            .bearer_auth(token)
            .timeout(HTTP_TIMEOUT)
            .send()
            .await
            .map_err(ApiError::internal)?;
        let named = || ApiError::new(401, "the token names no user");
        if response.status() != StatusCode::OK {
            return Err(named());
        }
        let userinfo: Map<String, Value> = response.json().await.map_err(|_| named())?;
        let user = match userinfo.get("sub") {
            Some(Value::String(sub)) if !sub.is_empty() => sub.clone(),
            Some(Value::Number(sub)) if sub.as_f64() != Some(0.0) => sub.to_string(),
            _ => return Err(named()),
        };
        let mut profile = Map::new();
        for claim in ["name", "email", "picture"] {
            if let Some(Value::String(value)) = userinfo.get(claim) {
                profile.insert(claim.to_owned(), json!(value));
            }
        }
        if let Some(found) = self.organization_profile(token, &organization).await {
            if let Some(name) = found.name {
                profile.insert("organizationName".to_owned(), json!(name));
            }
            if let Some(avatar) = found.avatar_url {
                profile.insert("organizationAvatarUrl".to_owned(), json!(avatar));
            }
        }
        Ok(SignedIn {
            user,
            organization,
            profile,
        })
    }

    /// The Organization's display name and avatar. The menu falls back to the Organization's
    /// derived default when the read fails, so a failure only logs.
    async fn organization_profile(
        &self,
        token: &str,
        organization: &str,
    ) -> Option<OrganizationDetails> {
        let client = Client::builder()
            .api_url(&self.config.platform.api_url)
            .auth_url(&self.config.platform.auth_url)
            .bearer_token(token)
            .build()
            .map_err(|error| log!("reading the Organization failed: {error}"))
            .ok()?;
        client
            .organization()
            .read_organization(organization.to_owned())
            .await
            .map_err(|error| log!("reading the Organization failed: {error}"))
            .ok()
    }

    /// Seal a token response into the session's cookies.
    fn signed_in(
        &self,
        headers: &mut HeaderMap,
        issued: &Map<String, Value>,
        session: &Map<String, Value>,
    ) {
        let now = now_seconds();
        let session_expiry = int_of(session, "exp");
        let expires_in = issued
            .get("expires_in")
            .and_then(Value::as_f64)
            .map_or(300, |e| e as i64);
        let access_expiry = (now + expires_in).min(session_expiry);
        let marker = session.get("marker").cloned().unwrap_or(Value::Null);
        self.cookie(
            headers,
            SESSION,
            &self.sealer.seal(SESSION, session, session_expiry),
            session_expiry - now,
            false,
        );
        let mut access = Map::new();
        access.insert("token".to_owned(), issued["access_token"].clone());
        access.insert("marker".to_owned(), marker.clone());
        self.cookie(
            headers,
            ACCESS,
            &self.sealer.seal(ACCESS, &access, access_expiry),
            access_expiry - now,
            false,
        );
        if let Some(refresh) = issued.get("refresh_token").filter(|r| truthy(r)) {
            let mut grant = Map::new();
            grant.insert("token".to_owned(), refresh.clone());
            grant.insert("marker".to_owned(), marker);
            self.cookie(
                headers,
                GRANT,
                &self.sealer.seal(GRANT, &grant, session_expiry),
                session_expiry - now,
                false,
            );
        }
    }

    /// Redeem `refresh` once for the session's user, sharing the outcome with every request that
    /// carries the same grant for `RENEWAL_REUSE` seconds. The redemption runs on its own task, so
    /// a request the browser abandons still records it.
    async fn redeem(self: &Arc<Self>, refresh: &str, session: &Map<String, Value>) -> Renewal {
        let key = URL_SAFE_NO_PAD.encode(Sha256::digest(refresh.as_bytes()));
        let slot = {
            let mut renewals = self.renewals.lock();
            let now = now();
            // Forget redemptions past reuse; one in flight or never finished stays.
            renewals.retain(|_, slot| {
                slot.try_lock().map_or(true, |done| {
                    !done
                        .as_ref()
                        .is_some_and(|(at, _)| now - at >= RENEWAL_REUSE)
                })
            });
            Arc::clone(renewals.entry(key).or_default())
        };
        let mut slot = slot.lock_owned().await;
        if let Some((at, renewal)) = slot.as_ref()
            && now() - at < RENEWAL_REUSE
        {
            return renewal.clone();
        }
        let auth = Arc::clone(self);
        let (refresh, session) = (refresh.to_owned(), session.clone());
        tokio::spawn(async move {
            let renewal = auth.redeem_now(&refresh, &session).await;
            *slot = Some((now(), renewal.clone()));
            renewal
        })
        .await
        .unwrap_or_else(|error| Err((500, format!("renewing the session failed: {error}"))))
    }

    async fn redeem_now(&self, refresh: &str, session: &Map<String, Value>) -> Renewal {
        async {
            let issued = self
                .tokens(&[("grant_type", "refresh_token"), ("refresh_token", refresh)])
                .await?;
            let token = issued["access_token"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            let signed_in = self.verify(&token).await?;
            if Some(signed_in.user.as_str()) != session.get("user").and_then(Value::as_str)
                || Some(signed_in.organization.as_str())
                    != session.get("organization").and_then(Value::as_str)
            {
                return Err(ApiError::new(401, "the account changed; sign in again"));
            }
            Ok((issued, token, signed_in.profile))
        }
        .await
        .map_err(|error: ApiError| {
            let detail = error.detail.as_str().unwrap_or_default().to_owned();
            (error.status.as_u16(), detail)
        })
    }

    /// The Projects that a user's token and this app's installation in their Organization both
    /// reach, sorted.
    pub async fn own_projects(&self, token: &str) -> Result<Vec<String>, ApiError> {
        let client = bearer_client(&self.config.platform, token).map_err(ApiError::internal)?;
        let installation = client
            .installations()
            .for_user()
            .await
            .map_err(ApiError::internal)?;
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
        ids.sort();
        Ok(ids)
    }

    /// The Projects a signed-in caller may open, the demo last: what `/session` lists.
    pub async fn openable(&self, caller: &Caller) -> Result<Vec<String>, ApiError> {
        let demo = &self.config.platform.project;
        let mut ids = self.own_projects(&caller.token).await?;
        ids.retain(|id| id != demo);
        ids.push(demo.clone());
        Ok(ids)
    }

    /// The signed-in user of a request, with a current access token, or 401.
    pub fn caller(&self, headers: &HeaderMap) -> Result<Caller, ApiError> {
        let cookies = cookies(headers);
        let session = self
            .sealer
            .open(SESSION, cookies.get(SESSION).map(String::as_str));
        let access = self
            .sealer
            .open(ACCESS, cookies.get(ACCESS).map(String::as_str));
        let (Some(session), Some(access)) = (session, access) else {
            return Err(ApiError::new(401, "sign in with Spiral"));
        };
        if access.get("marker") != session.get("marker") {
            return Err(ApiError::new(401, "sign in with Spiral"));
        }
        let expires = int_of(&access, "exp");
        if expires as f64 - ACCESS_MARGIN < now() {
            return Err(ApiError::new(401, "renew the session"));
        }
        Ok(Caller {
            user: text_of(&session, "user").unwrap_or_default(),
            organization: text_of(&session, "organization").unwrap_or_default(),
            token: text_of(&access, "token").unwrap_or_default(),
            expires,
        })
    }

    /// A Spiral client with the caller's credential, and nothing else. Clients are kept for the
    /// token's lifetime, so a user's reads share one ScanDAL capability.
    pub fn client(&self, caller: &Caller) -> Result<Client, ApiError> {
        let mut clients = self.clients.lock();
        if let Some((_, client)) = clients.get(&caller.token) {
            return Ok(client.clone());
        }
        let now = now_seconds();
        clients.retain(|_, (expires, _)| *expires > now);
        if clients.len() >= MAX_CLIENTS {
            clients.clear();
        }
        let client =
            bearer_client(&self.config.platform, &caller.token).map_err(ApiError::internal)?;
        clients.insert(caller.token.clone(), (caller.expires, client.clone()));
        Ok(client)
    }

    /// Whether `organization`, the one a user signed in to, publishes the app and its demo. Its
    /// members administer the app, such as the demo's load generator.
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
        let caller = self.caller(headers)?;
        if self.is_publisher(&caller.organization).await {
            Ok(caller)
        } else {
            Err(ApiError::new(404, "Not Found"))
        }
    }

    /// Shared demo reads need a signed-in viewer with an active installation in their own
    /// Organization, not personal access to the publisher's demo Project.
    pub async fn admit_demo(&self, headers: &HeaderMap) -> Result<(), ApiError> {
        let caller = self.caller(headers)?;
        self.check_demo_viewer(&caller).await
    }

    async fn check_demo_viewer(&self, caller: &Caller) -> Result<(), ApiError> {
        let now = now_seconds();
        if self
            .demo_viewers
            .lock()
            .get(&caller.token)
            .is_some_and(|until| *until > now)
        {
            return Ok(());
        }
        let organization = self.active_installation(&caller.token).await?;
        if organization != caller.organization {
            return Err(ApiError::new(401, "the account changed; sign in again"));
        }
        let mut viewers = self.demo_viewers.lock();
        viewers.retain(|_, until| *until > now);
        if viewers.len() >= MAX_CLIENTS {
            viewers.clear();
        }
        viewers.insert(
            caller.token.clone(),
            (now + DEMO_ACCESS_SECONDS).min(caller.expires),
        );
        Ok(())
    }

    /// Only the configured demo Project may use server credentials. Tenant reads and all
    /// mutation permission checks continue to use `client` with the caller's own credential.
    pub async fn read_client(
        &self,
        headers: &HeaderMap,
        project: &str,
    ) -> Result<Client, ApiError> {
        let caller = self.caller(headers)?;
        if project != self.config.platform.project {
            return self.client(&caller);
        }
        self.check_demo_viewer(&caller).await?;
        self.demo_client
            .get_or_try_init(|| async {
                let platform = &self.config.platform;
                let client = if platform.read_in_process {
                    embedded_installation_client(platform).await
                } else {
                    installation_client(platform).await
                };
                client.map_err(ApiError::internal)
            })
            .await
            .cloned()
    }
}

/// Whether a JSON value is truthy, as Python's `if value` reads it.
fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::String(s) => !s.is_empty(),
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// `value` percent-encoded as Starlette's redirects quote their target.
fn quote_location(value: &str) -> String {
    const SAFE: &[u8] = b":/%#?=@[]!$&'()*+,;_.-~";
    let mut quoted = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || SAFE.contains(&byte) {
            quoted.push(byte as char);
        } else {
            quoted.push_str(&format!("%{byte:02X}"));
        }
    }
    quoted
}

fn redirect(location: &str, headers: HeaderMap) -> Response {
    let mut response = (StatusCode::SEE_OTHER, headers).into_response();
    response.headers_mut().insert(
        LOCATION,
        HeaderValue::from_str(&quote_location(location)).expect("a quoted location"),
    );
    response
}

/// appkit's `signIn` form: the page to come back to and what Spiral should ask.
#[derive(Deserialize)]
pub struct LoginForm {
    #[serde(default = "root", rename = "returnTo")]
    return_to: String,
    #[serde(default)]
    prompt: String,
}

fn root() -> String {
    "/".to_owned()
}

pub async fn login(
    State(state): State<AppState>,
    headers: HeaderMap,
    Form(form): Form<LoginForm>,
) -> Result<Response, ApiError> {
    let auth = &state.auth;
    if !auth.same_origin(&headers) {
        return Err(ApiError::new(403, "sign in from the app"));
    }
    let (login_state, verifier) = (random_token(24), random_token(48));
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let target = if form.return_to.starts_with('/') && !form.return_to.starts_with("//") {
        form.return_to.clone()
    } else {
        "/".to_owned()
    };
    let endpoint = auth
        .endpoint("authorization_endpoint")
        .await?
        .ok_or_else(|| {
            ApiError::internal(anyhow!("the auth server names no authorization endpoint"))
        })?;
    let resources = auth.resources();
    let mut params = url::form_urlencoded::Serializer::new(String::new());
    params
        .append_pair("response_type", "code")
        .append_pair("client_id", &auth.config.platform.client_id)
        .append_pair("redirect_uri", &auth.callback)
        .append_pair(
            "scope",
            &format!("openid profile email {INSTALLATION_SCOPES}"),
        )
        .append_pair("state", &login_state)
        .append_pair("code_challenge", &challenge)
        .append_pair("code_challenge_method", "S256");
    for resource in &resources {
        params.append_pair("resource", resource);
    }
    // `select_account` asks Spiral to choose the Organization again: the menu's Switch
    // organization.
    if matches!(form.prompt.as_str(), "consent" | "select_account") {
        params.append_pair("prompt", &form.prompt);
    }
    let query = params.finish();
    let mut cookies = HeaderMap::new();
    let mut pending = Map::new();
    pending.insert("state".to_owned(), json!(login_state));
    pending.insert("verifier".to_owned(), json!(verifier));
    pending.insert("return_to".to_owned(), json!(target));
    auth.cookie(
        &mut cookies,
        LOGIN,
        &auth.sealer.seal(LOGIN, &pending, now_seconds() + 600),
        600,
        true,
    );
    Ok(redirect(&format!("{endpoint}?{query}"), cookies))
}

#[derive(Deserialize)]
pub struct CallbackQuery {
    #[serde(default)]
    code: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    iss: String,
    #[serde(default)]
    error: String,
}

fn failed(status: u16, headers: HeaderMap) -> Response {
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_REQUEST);
    let mut response = (
        status,
        headers,
        "<p>Spiral sign-in could not be completed.</p><a href='/'>Back to Agents</a>",
    )
        .into_response();
    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    response
}

pub async fn callback(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<CallbackQuery>,
) -> Result<Response, ApiError> {
    let auth = &state.auth;
    let cookies = cookies(&headers);
    let pending = auth
        .sealer
        .open(LOGIN, cookies.get(LOGIN).map(String::as_str));
    let mut cleared = HeaderMap::new();
    auth.clear(&mut cleared, &[LOGIN]);
    let Some(pending) = pending.filter(|pending| {
        query.error.is_empty()
            && !query.code.is_empty()
            && pending.get("state").and_then(Value::as_str) == Some(query.state.as_str())
    }) else {
        return Ok(failed(400, cleared));
    };
    if !query.iss.is_empty() {
        let issuer = auth.endpoint("issuer").await?;
        if issuer.as_deref() != Some(query.iss.as_str()) {
            return Ok(failed(400, cleared));
        }
    }
    let verifier = text_of(&pending, "verifier").unwrap_or_default();
    let signed_in = async {
        let issued = auth
            .tokens(&[
                ("grant_type", "authorization_code"),
                ("code", &query.code),
                ("redirect_uri", &auth.callback),
                ("code_verifier", &verifier),
            ])
            .await?;
        let token = issued["access_token"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let signed_in = auth.verify(&token).await?;
        Ok::<_, ApiError>((issued, signed_in))
    }
    .await;
    let (issued, signed_in) = match signed_in {
        Ok(signed_in) => signed_in,
        Err(error) if error.status != StatusCode::INTERNAL_SERVER_ERROR => {
            log!("sign-in failed: {}", error.detail);
            return Ok(failed(error.status.as_u16(), cleared));
        }
        Err(error) => return Err(error),
    };
    let lifetime = if issued.get("refresh_token").is_some_and(truthy) {
        WEEK
    } else {
        issued
            .get("expires_in")
            .and_then(Value::as_f64)
            .map_or(300, |e| e as i64)
    };
    let mut session = Map::new();
    session.insert(
        "marker".to_owned(),
        json!(uuid::Uuid::new_v4().simple().to_string()),
    );
    session.insert("user".to_owned(), json!(signed_in.user));
    session.insert("organization".to_owned(), json!(signed_in.organization));
    session.insert("profile".to_owned(), Value::Object(signed_in.profile));
    session.insert("exp".to_owned(), json!(now_seconds() + lifetime));
    let mut headers = HeaderMap::new();
    auth.signed_in(&mut headers, &issued, &session);
    auth.clear(&mut headers, &[LOGIN]);
    let target = text_of(&pending, "return_to").unwrap_or_else(root);
    Ok(redirect(&target, headers))
}

/// A request's session, after renewing its access token from the refresh grant when it is due.
pub enum Current {
    /// No session cookie.
    Anonymous,
    /// A session Spiral would no longer renew, or for another account; its cookies are cleared.
    Expired(HeaderMap),
    /// The session, a current access token, and any renewed cookies to send back.
    SignedIn {
        session: Map<String, Value>,
        token: String,
        cookies: HeaderMap,
    },
}

/// The request's session, renewed if its access token is due. A refusal from Spiral ends the
/// session; only a failure to reach Spiral is an error.
pub async fn current(auth: &Arc<Auth>, headers: &HeaderMap) -> Result<Current, ApiError> {
    let cookies = cookies(headers);
    let Some(session) = auth
        .sealer
        .open(SESSION, cookies.get(SESSION).map(String::as_str))
    else {
        return Ok(Current::Anonymous);
    };
    let expired = || {
        let mut cleared = HeaderMap::new();
        auth.clear(&mut cleared, &[SESSION, ACCESS, GRANT]);
        Current::Expired(cleared)
    };
    let access = auth
        .sealer
        .open(ACCESS, cookies.get(ACCESS).map(String::as_str));
    if let Some(access) = access.filter(|access| {
        access.get("marker") == session.get("marker")
            && int_of(access, "exp") as f64 - ACCESS_MARGIN > now()
    }) {
        let token = text_of(&access, "token").unwrap_or_default();
        return Ok(Current::SignedIn {
            session,
            token,
            cookies: HeaderMap::new(),
        });
    }
    let grant = auth
        .sealer
        .open(GRANT, cookies.get(GRANT).map(String::as_str));
    let Some(grant) = grant.filter(|grant| grant.get("marker") == session.get("marker")) else {
        return Ok(expired());
    };
    let refresh = text_of(&grant, "token").unwrap_or_default();
    let (mut issued, token, profile) = match auth.redeem(&refresh, &session).await {
        Ok(renewed) => renewed,
        // Spiral refused the grant, or the account or installation changed: the session is over.
        Err((401 | 403, detail)) => {
            log!("renewing a session failed: {detail}");
            return Ok(expired());
        }
        // Spiral could not be reached: keep the session for the next request to try again.
        Err((status, detail)) => return Err(ApiError::new(status, detail)),
    };
    // Renewing picks up a changed name, picture or Organization avatar.
    let mut session = session;
    session.insert("profile".to_owned(), Value::Object(profile));
    issued
        .entry("refresh_token")
        .or_insert_with(|| json!(refresh));
    let mut cookies = HeaderMap::new();
    auth.signed_in(&mut cookies, &issued, &session);
    Ok(Current::SignedIn {
        session,
        token,
        cookies,
    })
}

/// Middleware: renew a due access token while serving the request, so the route sees the new
/// cookies and the response sets them. A session Spiral will not renew is left for `/session`
/// to end; the route answers 401 as before.
pub async fn renew(State(state): State<AppState>, mut request: Request, next: Next) -> Response {
    let renewed = match current(&state.auth, request.headers()).await {
        Ok(Current::SignedIn { cookies, .. }) if !cookies.is_empty() => cookies,
        _ => return next.run(request).await,
    };
    let mut jar = self::cookies(request.headers());
    for set in renewed.get_all(SET_COOKIE) {
        let pair = set
            .to_str()
            .unwrap_or_default()
            .split(';')
            .next()
            .unwrap_or_default();
        if let Some((name, value)) = pair.split_once('=') {
            jar.insert(name.to_owned(), value.to_owned());
        }
    }
    let header = jar
        .iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join("; ");
    request.headers_mut().remove(COOKIE);
    if let Ok(value) = HeaderValue::from_str(&header) {
        request.headers_mut().insert(COOKIE, value);
    }
    let mut response = next.run(request).await;
    for set in renewed.get_all(SET_COOKIE) {
        response.headers_mut().append(SET_COOKIE, set.clone());
    }
    response
}

/// The demo Project, as the Project switcher lists it.
fn demo_project(auth: &Auth) -> Value {
    json!({ "id": auth.config.platform.project, "name": "Sample data", "isDemo": true })
}

/// A signed-in `SessionResponse`: the user and Organization from the session's profile, and the
/// user's own Projects (`own`) then the demo.
fn signed_in_body(auth: &Auth, session: &Map<String, Value>, own: Vec<String>) -> Value {
    let demo = &auth.config.platform.project;
    let mut projects: Vec<Value> = own
        .into_iter()
        .filter(|id| id != demo)
        .map(|id| json!({ "id": id, "isDemo": false }))
        .collect();
    projects.push(demo_project(auth));
    let profile = session
        .get("profile")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let text = |key: &str| profile.get(key).and_then(Value::as_str);
    let mut user = Map::new();
    user.insert("id".to_owned(), json!(text_of(session, "user")));
    for claim in ["name", "email", "picture"] {
        if let Some(value) = text(claim) {
            user.insert(claim.to_owned(), json!(value));
        }
    }
    let mut organization = Map::new();
    organization.insert("id".to_owned(), json!(text_of(session, "organization")));
    if let Some(name) = text("organizationName") {
        organization.insert("name".to_owned(), json!(name));
    }
    if let Some(avatar) = text("organizationAvatarUrl") {
        organization.insert("avatarUrl".to_owned(), json!(avatar));
    }
    json!({
        "status": "signed-in",
        "user": user,
        "organization": organization,
        "installation": { "status": "active" },
        "projects": projects,
    })
}

/// `GET /session`: appkit's `SessionResponse`, always with status 200 unless Spiral cannot be
/// reached. A signed-in session lists the Projects the user and the app's installation both
/// reach, then the demo. Sign-in requires the app's active installation in the user's
/// Organization, and every renewal checks it again, so a session reports it active. Visitors
/// read nothing: the demo needs a signed-in viewer, so it is listed only once signed in.
pub async fn session(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let auth = &state.auth;
    match current(auth, &headers).await? {
        Current::Anonymous => {
            Ok(Json(json!({ "status": "anonymous", "projects": [] })).into_response())
        }
        Current::Expired(cleared) => Ok((
            cleared,
            Json(json!({ "status": "expired", "projects": [] })),
        )
            .into_response()),
        Current::SignedIn {
            session,
            token,
            cookies,
        } => {
            let own = auth.own_projects(&token).await?;
            let body = signed_in_body(auth, &session, own);
            Ok((cookies, Json(body)).into_response())
        }
    }
}

/// `POST /oauth/cookie/logout`, appkit's `signOut` form: revoke the refresh grant, clear the
/// session and return home.
pub async fn logout(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let auth = &state.auth;
    if !auth.same_origin(&headers) {
        return Err(ApiError::new(403, "sign out from the app"));
    }
    let cookies = cookies(&headers);
    let grant = auth
        .sealer
        .open(GRANT, cookies.get(GRANT).map(String::as_str));
    if let Some(grant) = grant
        && let Some(endpoint) = auth.endpoint("revocation_endpoint").await?
    {
        let token = text_of(&grant, "token").unwrap_or_default();
        // The cookies still go; the grant expires with its lifetime.
        let _ = auth
            .http
            .post(endpoint)
            .form(&[
                ("token", token.as_str()),
                ("token_type_hint", "refresh_token"),
                ("client_id", auth.config.platform.client_id.as_str()),
            ])
            .timeout(HTTP_TIMEOUT)
            .send()
            .await;
    }
    let mut cleared = HeaderMap::new();
    auth.clear(&mut cleared, &[SESSION, ACCESS, GRANT]);
    Ok(redirect("/", cleared))
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::Arc;

    use axum::routing::{get, post};
    use axum::{Json, Router};
    use tokio::net::TcpListener;
    use url::Url;

    use crate::config::{Migrations, Platform};
    use crate::embedder::Embedder;
    use crate::rollups;

    use super::*;

    struct MockPlatform {
        installation: Value,
        tokens: Vec<String>,
        /// How the token endpoint answers, and how many refresh grants it has redeemed.
        token_status: StatusCode,
        redemptions: usize,
    }

    struct DemoFixture {
        auth: Arc<Auth>,
        headers: HeaderMap,
        platform: Arc<Mutex<MockPlatform>>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for DemoFixture {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    impl DemoFixture {
        async fn new() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let platform = Arc::new(Mutex::new(MockPlatform {
                installation: json!({
                    "id": "inst_customer",
                    "applicationId": "client_agents",
                    "organizationId": "org_customer",
                    "status": "active",
                    "apiUrl": url,
                    "requestedScopes": ["tables:read"],
                    "approvedScopes": ["tables:read"],
                }),
                tokens: Vec::new(),
                token_status: StatusCode::OK,
                redemptions: 0,
            }));
            let issuer = url.clone();
            let app = Router::new()
                .route(
                    "/.well-known/oauth-authorization-server",
                    get(move || async move {
                        Json(json!({
                            "issuer": issuer,
                            "token_endpoint": format!("{issuer}/token"),
                            "userinfo_endpoint": format!("{issuer}/userinfo"),
                        }))
                    }),
                )
                .route(
                    "/token",
                    post({
                        let platform = Arc::clone(&platform);
                        move || {
                            let platform = Arc::clone(&platform);
                            async move {
                                // Slow enough that parallel renewals overlap.
                                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                                let mut platform = platform.lock();
                                platform.redemptions += 1;
                                let body = json!({
                                    "token_type": "Bearer",
                                    "access_token": "renewed-token",
                                    "refresh_token": "next-grant",
                                    "expires_in": 300,
                                });
                                (platform.token_status, Json(body))
                            }
                        }
                    }),
                )
                .route(
                    "/userinfo",
                    get(|| async { Json(json!({ "sub": "user_customer", "name": "Customer" })) }),
                )
                // The installation reaches one of the viewer's Projects.
                .route(
                    "/api/apps/user/installations/{id}/projects/list",
                    post(|| async { Json(json!({ "projects": [{ "id": "team-project", "organizationId": "org_customer" }] })) }),
                )
                .route(
                    "/api/apps/user/installation",
                    get({
                        let platform = Arc::clone(&platform);
                        move |headers: HeaderMap| {
                            let platform = Arc::clone(&platform);
                            async move {
                                let mut platform = platform.lock();
                                platform
                                    .tokens
                                    .push(headers["authorization"].to_str().unwrap().to_owned());
                                Json(json!({ "installation": platform.installation }))
                            }
                        }
                    }),
                )
                // The viewer has no grants on the publisher's tables or indexes.
                .fallback({
                    let platform = Arc::clone(&platform);
                    move |headers: HeaderMap| {
                        let platform = Arc::clone(&platform);
                        async move {
                            platform
                                .lock()
                                .tokens
                                .push(headers["authorization"].to_str().unwrap().to_owned());
                            StatusCode::NOT_FOUND
                        }
                    }
                });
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
                resource: url.clone(),
                scandal_audience: url.clone(),
                cookie_key: vec![7; 64],
                database_url: "postgres://localhost/unused".to_owned(),
                migrations: Migrations::Verify,
                bind: "127.0.0.1:0".to_owned(),
                run_replayer: false,
                run_indexer: false,
                serve_app: true,
                otlp_endpoint: format!("{url}/v1/logs"),
            };
            let auth = Arc::new(Auth::new(&config).unwrap());
            let mut headers = HeaderMap::new();
            let expires = now_seconds() + 300;
            let session = json!({ "marker": "test", "user": "user_customer", "organization": "org_customer" });
            let access = json!({ "marker": "test", "token": "customer-token" });
            headers.insert(
                COOKIE,
                HeaderValue::from_str(&format!(
                    "{SESSION}={}; {ACCESS}={}",
                    auth.sealer
                        .seal(SESSION, session.as_object().unwrap(), expires),
                    auth.sealer
                        .seal(ACCESS, access.as_object().unwrap(), expires),
                ))
                .unwrap(),
            );
            Self {
                auth,
                headers,
                platform,
                task,
            }
        }

        fn set_demo_client(&self) {
            let client = bearer_client(&self.auth.config.platform, "demo-token").unwrap();
            assert!(self.auth.demo_client.set(client).is_ok());
        }

        fn state(&self) -> AppState {
            AppState {
                config: Arc::new(self.auth.config.clone()),
                auth: Arc::clone(&self.auth),
                store: crate::db::Store::new(&self.auth.config.database_url).unwrap(),
                decisions: Arc::default(),
                tenants: Arc::default(),
                embedder: Arc::new(Embedder::from_env().unwrap()),
            }
        }
    }

    /// A session whose access token is due and whose refresh grant is current.
    fn due(fixture: &DemoFixture) -> HeaderMap {
        let expires = now_seconds() + 300;
        let session =
            json!({ "marker": "test", "user": "user_customer", "organization": "org_customer" });
        let grant = json!({ "marker": "test", "token": "first-grant" });
        let mut headers = HeaderMap::new();
        headers.insert(
            COOKIE,
            HeaderValue::from_str(&format!(
                "{SESSION}={}; {GRANT}={}",
                fixture
                    .auth
                    .sealer
                    .seal(SESSION, session.as_object().unwrap(), expires),
                fixture
                    .auth
                    .sealer
                    .seal(GRANT, grant.as_object().unwrap(), expires),
            ))
            .unwrap(),
        );
        headers
    }

    #[tokio::test]
    async fn parallel_requests_redeem_a_refresh_grant_once() {
        let fixture = DemoFixture::new().await;
        let headers = due(&fixture);
        let renewals = (0..5).map(|_| current(&fixture.auth, &headers));
        for renewed in futures::future::join_all(renewals).await {
            let Current::SignedIn { token, cookies, .. } = renewed.unwrap() else {
                panic!("the session should be renewed");
            };
            assert_eq!(token, "renewed-token");
            assert!(!cookies.is_empty());
        }
        assert_eq!(fixture.platform.lock().redemptions, 1);
    }

    #[tokio::test]
    async fn spiral_being_unavailable_keeps_the_session() {
        let fixture = DemoFixture::new().await;
        fixture.platform.lock().token_status = StatusCode::BAD_GATEWAY;
        let error = session(State(fixture.state()), due(&fixture))
            .await
            .unwrap_err();
        assert_eq!(error.status, StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn a_refused_grant_ends_the_session() {
        let fixture = DemoFixture::new().await;
        fixture.platform.lock().token_status = StatusCode::BAD_REQUEST;
        let response = session(State(fixture.state()), due(&fixture))
            .await
            .unwrap();
        assert_eq!(
            session_body(response).await,
            json!({ "status": "expired", "projects": [] })
        );
    }

    #[tokio::test]
    async fn signing_out_with_a_due_token_is_not_undone_by_a_renewal() {
        let fixture = DemoFixture::new().await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let app = format!("http://{}", listener.local_addr().unwrap());
        let router = crate::server::router(fixture.state());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let mut headers = due(&fixture);
        headers.insert(
            ORIGIN,
            HeaderValue::from_str(&fixture.auth.config.origin).unwrap(),
        );
        let response = fixture
            .auth
            .http
            .post(format!("{app}/oauth/cookie/logout"))
            .headers(headers)
            .send()
            .await
            .unwrap();
        server.abort();
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let set: Vec<_> = response
            .headers()
            .get_all(SET_COOKIE)
            .iter()
            .map(|value| value.to_str().unwrap().to_owned())
            .collect();
        assert_eq!(set.len(), 3);
        assert!(set.iter().all(|cookie| cookie.contains("Max-Age=0")));
        assert_eq!(fixture.platform.lock().redemptions, 0);
    }

    async fn session_body(response: Response) -> Value {
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    #[tokio::test]
    async fn a_visitor_has_an_anonymous_session() {
        let fixture = DemoFixture::new().await;
        let response = session(State(fixture.state()), HeaderMap::new())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            session_body(response).await,
            json!({ "status": "anonymous", "projects": [] })
        );
    }

    #[tokio::test]
    async fn a_signed_in_session_lists_its_projects_then_the_demo() {
        let fixture = DemoFixture::new().await;
        let response = session(State(fixture.state()), fixture.headers.clone())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            session_body(response).await,
            json!({
                "status": "signed-in",
                "user": { "id": "user_customer" },
                "organization": { "id": "org_customer" },
                "installation": { "status": "active" },
                "projects": [
                    { "id": "team-project", "isDemo": false },
                    { "id": "shared-demo", "name": "Sample data", "isDemo": true },
                ],
            })
        );
    }

    #[tokio::test]
    async fn a_session_without_a_token_or_grant_has_expired_and_is_cleared() {
        let fixture = DemoFixture::new().await;
        let session_only =
            json!({ "marker": "test", "user": "user_customer", "organization": "org_customer" });
        let mut headers = HeaderMap::new();
        headers.insert(
            COOKIE,
            HeaderValue::from_str(&format!(
                "{SESSION}={}",
                fixture.auth.sealer.seal(
                    SESSION,
                    session_only.as_object().unwrap(),
                    now_seconds() + 300
                )
            ))
            .unwrap(),
        );
        let response = session(State(fixture.state()), headers).await.unwrap();
        let cleared: Vec<_> = response
            .headers()
            .get_all(SET_COOKIE)
            .iter()
            .map(|value| {
                value
                    .to_str()
                    .unwrap()
                    .split('=')
                    .next()
                    .unwrap()
                    .to_owned()
            })
            .collect();
        assert_eq!(cleared, [SESSION, ACCESS, GRANT]);
        assert_eq!(
            session_body(response).await,
            json!({ "status": "expired", "projects": [] })
        );
    }

    #[tokio::test]
    async fn sign_in_requests_the_scopes_for_setup_and_ingest() {
        let fixture = DemoFixture::new().await;
        let auth = &fixture.auth;
        auth.metadata
            .set(Map::from_iter([(
                "authorization_endpoint".to_owned(),
                json!("https://auth.example/authorize"),
            )]))
            .unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(ORIGIN, auth.config.origin.parse().unwrap());
        let response = login(
            State(fixture.state()),
            headers,
            Form(LoginForm {
                return_to: "/setup".to_owned(),
                prompt: String::new(),
            }),
        )
        .await
        .unwrap();
        let redirect = Url::parse(response.headers()[LOCATION].to_str().unwrap()).unwrap();
        let scopes = redirect
            .query_pairs()
            .find(|(name, _)| name == "scope")
            .unwrap()
            .1;
        assert_eq!(
            scopes.split_whitespace().collect::<HashSet<_>>(),
            HashSet::from([
                "openid",
                "profile",
                "email",
                "projects:read",
                "catalog:read",
                "catalog:write",
                "tables:read",
                "tables:write",
                "compute:read",
                "compute:run",
            ])
        );
    }

    #[tokio::test]
    async fn demo_viewers_cannot_change_the_replayer_or_read_private_projects() {
        let fixture = DemoFixture::new().await;
        fixture.set_demo_client();
        let state = fixture.state();
        let demo = || crate::projects::ProjectScope {
            id: "shared-demo".to_owned(),
            is_demo: true,
        };
        let mut headers = fixture.headers.clone();
        headers.insert(
            ORIGIN,
            HeaderValue::from_str(&fixture.auth.config.origin).unwrap(),
        );
        let denied = crate::control::put_replayer(
            State(state.clone()),
            demo(),
            headers,
            axum::body::Bytes::from_static(br#"{"running": false}"#),
        )
        .await
        .unwrap_err();
        assert_eq!(denied.status, StatusCode::NOT_FOUND);
        let denied =
            crate::reads::read_table(&state, &fixture.headers, "private-project", "events")
                .await
                .err()
                .unwrap();
        assert_eq!(denied.status, StatusCode::NOT_FOUND);
        // The replayer change stops at the admin check; the private read asks the platform, as
        // the viewer.
        assert!(!fixture.platform.lock().tokens.is_empty());
        assert!(
            fixture
                .platform
                .lock()
                .tokens
                .iter()
                .all(|token| token == "Bearer customer-token")
        );
    }

    #[tokio::test]
    async fn only_members_of_the_publisher_administer_the_app() {
        let rollups_off = HashMap::from([("rollups".to_owned(), "off".to_owned())]);
        let fixture = DemoFixture::new().await;
        assert!(fixture.auth.publisher.set("org_spiral".to_owned()).is_ok());
        let denied = fixture.auth.admin(&fixture.headers).await.err().unwrap();
        assert_eq!(denied.status, StatusCode::NOT_FOUND);
        assert!(rollups::allowed(&fixture.auth, &fixture.headers, &rollups_off).await);

        let fixture = DemoFixture::new().await;
        assert!(
            fixture
                .auth
                .publisher
                .set("org_customer".to_owned())
                .is_ok()
        );
        let admin = fixture.auth.admin(&fixture.headers).await.ok();
        assert_eq!(
            admin.map(|caller| caller.organization),
            Some("org_customer".to_owned())
        );
        assert!(!rollups::allowed(&fixture.auth, &fixture.headers, &rollups_off).await);
        assert!(rollups::allowed(&fixture.auth, &fixture.headers, &HashMap::new()).await);
    }

    #[tokio::test]
    async fn only_the_exact_demo_project_uses_server_credentials() {
        let fixture = DemoFixture::new().await;
        fixture.set_demo_client();
        // Admission needs no personal grant on the demo, including for cached responses.
        fixture.auth.admit_demo(&fixture.headers).await.unwrap();
        for project in ["shared-demo", "shared-demo-other", "tenant-project"] {
            let client = fixture
                .auth
                .read_client(&fixture.headers, project)
                .await
                .unwrap();
            client.installations().for_user().await.unwrap();
        }
        // Mutation permission checks still get the user's client even after viewing the demo.
        let caller = fixture.auth.caller(&fixture.headers).unwrap();
        fixture
            .auth
            .client(&caller)
            .unwrap()
            .installations()
            .for_user()
            .await
            .unwrap();
        assert_eq!(
            fixture.platform.lock().tokens,
            [
                "Bearer customer-token", // Active installation check.
                "Bearer demo-token",     // Shared demo read.
                "Bearer customer-token", // Similarly named Project.
                "Bearer customer-token", // Tenant Project.
                "Bearer customer-token", // Permission check.
            ]
        );
    }

    #[tokio::test]
    async fn demo_reads_require_a_session_and_the_correct_active_installation() {
        let fixture = DemoFixture::new().await;
        fixture.set_demo_client();
        let empty = HeaderMap::new();
        assert_eq!(
            fixture.auth.admit_demo(&empty).await.unwrap_err().status,
            StatusCode::UNAUTHORIZED
        );
        for project in ["shared-demo", "tenant-project"] {
            assert_eq!(
                fixture
                    .auth
                    .read_client(&empty, project)
                    .await
                    .err()
                    .unwrap()
                    .status,
                StatusCode::UNAUTHORIZED
            );
        }
        let active = fixture.platform.lock().installation.clone();
        let mut suspended = active.clone();
        suspended["status"] = json!("suspended");
        let mut other_app = active.clone();
        other_app["applicationId"] = json!("client_other");
        let mut other_org = active;
        other_org["organizationId"] = json!("org_other");
        for (installation, status) in [
            (Value::Null, StatusCode::FORBIDDEN),
            (suspended, StatusCode::FORBIDDEN),
            (other_app, StatusCode::FORBIDDEN),
            (other_org, StatusCode::UNAUTHORIZED),
        ] {
            fixture.platform.lock().installation = installation;
            assert_eq!(
                fixture
                    .auth
                    .admit_demo(&fixture.headers)
                    .await
                    .unwrap_err()
                    .status,
                status
            );
            assert_eq!(
                fixture
                    .auth
                    .read_client(&fixture.headers, "shared-demo")
                    .await
                    .err()
                    .unwrap()
                    .status,
                status
            );
        }
        assert!(
            fixture
                .platform
                .lock()
                .tokens
                .iter()
                .all(|token| token == "Bearer customer-token")
        );
    }

    #[tokio::test]
    async fn demo_admission_expires_and_rechecks_revoked_installations() {
        let fixture = DemoFixture::new().await;
        fixture.set_demo_client();
        fixture.auth.admit_demo(&fixture.headers).await.unwrap();
        fixture.auth.admit_demo(&fixture.headers).await.unwrap();
        assert_eq!(fixture.platform.lock().tokens.len(), 1);
        let expires = fixture.auth.demo_viewers.lock()["customer-token"];
        assert!(expires <= now_seconds() + DEMO_ACCESS_SECONDS);
        assert!(expires <= fixture.auth.caller(&fixture.headers).unwrap().expires);
        fixture.platform.lock().installation = Value::Null;
        fixture
            .auth
            .demo_viewers
            .lock()
            .insert("customer-token".to_owned(), now_seconds() - 1);
        assert_eq!(
            fixture
                .auth
                .admit_demo(&fixture.headers)
                .await
                .unwrap_err()
                .status,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            fixture
                .auth
                .read_client(&fixture.headers, "shared-demo")
                .await
                .err()
                .unwrap()
                .status,
            StatusCode::FORBIDDEN
        );
    }

    #[tokio::test]
    async fn demo_reads_fail_closed_without_server_credentials() {
        let fixture = DemoFixture::new().await;
        assert_eq!(
            fixture
                .auth
                .read_client(&fixture.headers, "shared-demo")
                .await
                .err()
                .unwrap()
                .status,
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    #[test]
    fn a_seal_opens_only_under_its_own_name_and_before_it_expires() {
        let sealer = Sealer::new(&[7u8; 64]);
        let mut value = Map::new();
        value.insert("token".to_owned(), json!("t"));
        let sealed = sealer.seal(ACCESS, &value, now_seconds() + 60);
        let opened = sealer.open(ACCESS, Some(&sealed)).unwrap();
        assert_eq!(opened["token"], "t");
        assert!(sealer.open(GRANT, Some(&sealed)).is_none());
        assert!(sealer.open(ACCESS, Some("garbage")).is_none());
        let expired = sealer.seal(ACCESS, &value, now_seconds() - 1);
        assert!(sealer.open(ACCESS, Some(&expired)).is_none());
    }

    #[test]
    fn locations_are_quoted_like_starlette() {
        assert_eq!(quote_location("/sessions/a b"), "/sessions/a%20b");
        assert_eq!(
            quote_location("https://x/y?a=1&b=%2F"),
            "https://x/y?a=1&b=%2F"
        );
    }
}
