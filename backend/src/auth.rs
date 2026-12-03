//! Browser sign-in through the backend, so the browser never holds a Spiral token.
//!
//! The backend runs the authorization code flow with PKCE on the Application's public client
//! registration. After the callback it checks that the user's token works for this Application's
//! active installation in the user's Organization, then seals the session, the access token and
//! the refresh grant in separate host-only HttpOnly cookies. One sign-in lasts up to seven days.
//!
//! Each API request opens the access cookie and calls Spiral with that same delegated
//! credential, so every read and permission check runs as the user intersected with the
//! installation. When the access token expires, the browser asks `/api/browser/session` to redeem
//! the refresh grant. Cookie-authenticated changes must come from the app's own origin.

use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aes_gcm::aead::{Aead, Payload};
use aes_gcm::{Aes256Gcm, KeyInit, Nonce};
use anyhow::{Result, anyhow};
use axum::Form;
use axum::extract::{Query, State};
use axum::http::header::{CONTENT_TYPE, COOKIE, LOCATION, ORIGIN, SET_COOKIE};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use base64::engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD};
use hkdf::Hkdf;
use parking_lot::Mutex;
use rand::RngCore as _;
use reqwest_middleware::ClientWithMiddleware;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use spiral::Client;
use spiral::resources::applications::InstallationStatus;
use tokio::sync::OnceCell;

use crate::config::Config;
use crate::log;
use crate::platform::bearer_client;
use crate::server::{ApiError, AppState};

const WEEK: i64 = 7 * 24 * 3600;
pub const LOGIN: &str = "at_login";
pub const SESSION: &str = "at_session";
pub const ACCESS: &str = "at_access";
pub const GRANT: &str = "at_grant";
/// `tables:write` lets the permission check report whether the user can write the live table,
/// which decides who may steer the replayer; the backend uses the token only to read and check.
const USER_SCOPES: &str =
    "openid profile email projects:read catalog:read tables:read tables:write";
/// Renew an access token this long before it expires.
const ACCESS_MARGIN: f64 = 30.0;
const HTTP_TIMEOUT: Duration = Duration::from_secs(15);
/// How many signed-in users' clients the backend keeps.
const MAX_CLIENTS: usize = 1000;
/// How long sign-in waits for the Organization's name before going on without it.
const ORGANIZATION_NAME_TIMEOUT: Duration = Duration::from_secs(5);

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
    pub token: String,
    /// When the access token expires, in seconds since the epoch.
    pub expires: i64,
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

/// Store `value` under `key`, or remove `key` when there is no value.
fn set_optional(map: &mut Map<String, Value>, key: &str, value: Option<String>) {
    match value {
        Some(value) => map.insert(key.to_owned(), json!(value)),
        None => map.remove(key),
    };
}

fn int_of(value: &Map<String, Value>, key: &str) -> i64 {
    value.get(key).and_then(Value::as_f64).unwrap_or(0.0) as i64
}

/// Who a token signs in, as `verify` finds them.
struct Account {
    /// The user's `sub`, which binds the session to one user.
    user: String,
    /// The Organization the installation belongs to, which binds the session to it.
    organization: String,
    /// What the account menu calls the user: their name, else their email, if userinfo has one.
    user_name: Option<String>,
}

/// The name to show for a userinfo response: the `name` claim, else `email`, ignoring blanks.
fn display_name(userinfo: &Map<String, Value>) -> Option<String> {
    ["name", "email"].into_iter().find_map(|claim| {
        userinfo
            .get(claim)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    })
}

/// Sign-in, sessions and the clients signed-in users read through.
pub struct Auth {
    config: Config,
    sealer: Sealer,
    callback: String,
    http: ClientWithMiddleware,
    metadata: OnceCell<Map<String, Value>>,
    clients: Mutex<HashMap<String, (i64, Client)>>,
}

impl Auth {
    pub fn new(config: &Config) -> Result<Self> {
        Ok(Self {
            sealer: Sealer::new(&config.cookie_key),
            callback: format!("{}/oauth/callback", config.origin),
            http: spiral::http::default_http_client()?,
            metadata: OnceCell::new(),
            clients: Mutex::new(HashMap::new()),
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
        if response.status() != StatusCode::OK {
            return Err(ApiError::new(401, "Spiral did not issue a token"));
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

    /// The user and Organization a token signs in, once it has this Application's active
    /// installation in that Organization.
    async fn verify(&self, token: &str) -> Result<Account, ApiError> {
        let client = Client::builder()
            .api_url(&self.config.platform.api_url)
            .auth_url(&self.config.platform.auth_url)
            .bearer_token(token)
            .build()
            .map_err(ApiError::internal)?;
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
        let organization = info.organization_id.clone();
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
        Ok(Account {
            user,
            organization,
            user_name: display_name(&userinfo),
        })
    }

    /// The Organization's name from Spiral's Organization API, read with the user's token, or
    /// `None` when Spiral does not tell this token. Sign-in goes on without it.
    async fn organization_name(&self, token: &str, organization: &str) -> Option<String> {
        let client = match bearer_client(&self.config.platform, token) {
            Ok(client) => client,
            Err(error) => {
                log!("the Organization's name is not shown: {error:#}");
                return None;
            }
        };
        let read = client
            .organization()
            .read_organization(organization.to_owned());
        match tokio::time::timeout(ORGANIZATION_NAME_TIMEOUT, read).await {
            Ok(Ok(details)) => details.name.filter(|name| !name.trim().is_empty()),
            Ok(Err(error)) => {
                log!("the Organization's name is not shown: {error}");
                None
            }
            Err(_) => {
                log!("the Organization's name is not shown: Spiral did not answer in time");
                None
            }
        }
    }

    /// Seal a token response into the session's cookies; return the session's description.
    fn signed_in(
        &self,
        headers: &mut HeaderMap,
        issued: &Map<String, Value>,
        session: &Map<String, Value>,
    ) -> Value {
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
        describe(session, &self.config.platform.project, access_expiry)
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
}

/// The session as `/api/browser/session` describes it to the page. The IDs bind the session; the
/// names are only for display and are absent when Spiral does not tell the backend them.
fn describe(session: &Map<String, Value>, project: &str, access_expiry: i64) -> Value {
    json!({
        "user": session.get("user"),
        "userName": session.get("user_name"),
        "organization": session.get("organization"),
        "organizationName": session.get("organization_name"),
        "project": project,
        "accessExpiry": access_expiry,
        "sessionExpiry": int_of(session, "exp"),
    })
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

#[derive(Deserialize)]
pub struct LoginForm {
    #[serde(default = "root")]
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
        .append_pair("scope", USER_SCOPES)
        .append_pair("state", &login_state)
        .append_pair("code_challenge", &challenge)
        .append_pair("code_challenge_method", "S256");
    for resource in &resources {
        params.append_pair("resource", resource);
    }
    if form.prompt == "consent" {
        params.append_pair("prompt", "consent");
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
        let account = auth.verify(&token).await?;
        let organization_name = auth.organization_name(&token, &account.organization).await;
        Ok::<_, ApiError>((issued, account, organization_name))
    }
    .await;
    let (issued, account, organization_name) = match signed_in {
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
    session.insert("user".to_owned(), json!(account.user));
    session.insert("organization".to_owned(), json!(account.organization));
    set_optional(&mut session, "user_name", account.user_name);
    set_optional(&mut session, "organization_name", organization_name);
    session.insert("exp".to_owned(), json!(now_seconds() + lifetime));
    let mut headers = HeaderMap::new();
    auth.signed_in(&mut headers, &issued, &session);
    auth.clear(&mut headers, &[LOGIN]);
    let target = text_of(&pending, "return_to").unwrap_or_else(root);
    Ok(redirect(&target, headers))
}

/// The session, renewing its access token from the refresh grant when it is due.
pub async fn session(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let auth = &state.auth;
    let cookies = cookies(&headers);
    let Some(session) = auth
        .sealer
        .open(SESSION, cookies.get(SESSION).map(String::as_str))
    else {
        return Err(ApiError::new(401, "sign in with Spiral"));
    };
    let access = auth
        .sealer
        .open(ACCESS, cookies.get(ACCESS).map(String::as_str));
    if let Some(access) = access.filter(|access| {
        access.get("marker") == session.get("marker")
            && int_of(access, "exp") as f64 - ACCESS_MARGIN > now()
    }) {
        return Ok(axum::Json(describe(
            &session,
            &auth.config.platform.project,
            int_of(&access, "exp"),
        ))
        .into_response());
    }
    let grant = auth
        .sealer
        .open(GRANT, cookies.get(GRANT).map(String::as_str));
    let Some(grant) = grant.filter(|grant| grant.get("marker") == session.get("marker")) else {
        return Err(ApiError::new(401, "sign in with Spiral"));
    };
    let refresh = text_of(&grant, "token").unwrap_or_default();
    let mut issued = auth
        .tokens(&[("grant_type", "refresh_token"), ("refresh_token", &refresh)])
        .await?;
    let token = issued["access_token"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let account = auth.verify(&token).await?;
    if Some(account.user.as_str()) != session.get("user").and_then(Value::as_str)
        || Some(account.organization.as_str())
            != session.get("organization").and_then(Value::as_str)
    {
        return Err(ApiError::new(401, "the account changed; sign in again"));
    }
    // The user may have renamed themselves; the Organization's name stays as sign-in read it.
    let mut session = session;
    set_optional(&mut session, "user_name", account.user_name);
    issued
        .entry("refresh_token")
        .or_insert_with(|| json!(refresh));
    let mut headers = HeaderMap::new();
    let described = auth.signed_in(&mut headers, &issued, &session);
    Ok((headers, axum::Json(described)).into_response())
}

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
    Ok((StatusCode::NO_CONTENT, cleared).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn the_display_name_is_the_name_then_the_email_and_never_blank() {
        let userinfo = |value: Value| value.as_object().unwrap().clone();
        let both = userinfo(json!({"sub": "u", "name": "Ada", "email": "ada@example.com"}));
        assert_eq!(display_name(&both).as_deref(), Some("Ada"));
        let blank = userinfo(json!({"sub": "u", "name": " ", "email": "ada@example.com"}));
        assert_eq!(display_name(&blank).as_deref(), Some("ada@example.com"));
        assert_eq!(display_name(&userinfo(json!({"sub": "u"}))), None);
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
