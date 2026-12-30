//! HTTP authentication and scoped API tokens.
//!
//! `UAT_HTTP_TOKEN` remains the single administrator credential. API tokens
//! live in the control SQLite database with a scope list, an optional expiry,
//! and a revocation timestamp. Only a token hash is stored; the plaintext is
//! returned once at creation.

use crate::hex_lower;
use axum::extract::{Path, State};
use axum::http::header::{AUTHORIZATION, HeaderValue, WWW_AUTHENTICATE};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::str::FromStr;
use std::sync::Arc;
use tokio_rusqlite::rusqlite::Error as SqliteError;
use tokio_rusqlite::{Connection, OptionalExtension, params};
use uuid::Uuid;

const TOKEN_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS api_tokens (
  id           TEXT PRIMARY KEY,
  name         TEXT NOT NULL,
  token_hash   TEXT NOT NULL UNIQUE,
  scopes_json  TEXT NOT NULL,
  created_at   TEXT NOT NULL,
  expires_at   TEXT,
  last_used_at TEXT,
  revoked_at   TEXT
);
CREATE INDEX IF NOT EXISTS api_tokens_revoked ON api_tokens(revoked_at);
"#;

/// One permission granted to an API token.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Scope {
    #[serde(rename = "sessions:read")]
    SessionsRead,
    #[serde(rename = "sessions:write")]
    SessionsWrite,
    #[serde(rename = "sessions:allocate")]
    SessionsAllocate,
    #[serde(rename = "config:read")]
    ConfigRead,
    #[serde(rename = "config:write")]
    ConfigWrite,
    #[serde(rename = "executors:read")]
    ExecutorsRead,
    #[serde(rename = "allocators:read")]
    AllocatorsRead,
    #[serde(rename = "allocators:write")]
    AllocatorsWrite,
}

impl Scope {
    pub fn as_str(self) -> &'static str {
        match self {
            Scope::SessionsRead => "sessions:read",
            Scope::SessionsWrite => "sessions:write",
            Scope::SessionsAllocate => "sessions:allocate",
            Scope::ConfigRead => "config:read",
            Scope::ConfigWrite => "config:write",
            Scope::ExecutorsRead => "executors:read",
            Scope::AllocatorsRead => "allocators:read",
            Scope::AllocatorsWrite => "allocators:write",
        }
    }
}

impl std::fmt::Display for Scope {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for Scope {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "sessions:read" => Ok(Scope::SessionsRead),
            "sessions:write" => Ok(Scope::SessionsWrite),
            "sessions:allocate" => Ok(Scope::SessionsAllocate),
            "config:read" => Ok(Scope::ConfigRead),
            "config:write" => Ok(Scope::ConfigWrite),
            "executors:read" => Ok(Scope::ExecutorsRead),
            "allocators:read" => Ok(Scope::AllocatorsRead),
            "allocators:write" => Ok(Scope::AllocatorsWrite),
            other => Err(format!("unknown scope: {other}")),
        }
    }
}

/// The authenticated caller for one HTTP request.
#[derive(Clone, Debug)]
pub enum Principal {
    Admin,
    Token(ApiTokenRecord),
    Anonymous,
}

/// Metadata returned for an API token. The plaintext token and its hash are
/// never part of this record.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ApiTokenRecord {
    pub id: String,
    pub name: String,
    pub scopes: Vec<Scope>,
    pub state: String,
    pub created_at: String,
    pub expires_at: Option<String>,
    pub last_used_at: Option<String>,
    pub revoked_at: Option<String>,
}

/// Authentication and authorization failures share the HTTP status and body
/// used by both HTTP routers.
#[derive(Debug)]
pub struct AuthError {
    pub status: StatusCode,
    pub message: String,
}

impl AuthError {
    pub fn unauthorized() -> Self {
        Self {
            status: StatusCode::UNAUTHORIZED,
            message: "missing or invalid bearer token".to_string(),
        }
    }

    pub fn forbidden(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::FORBIDDEN,
            message: message.into(),
        }
    }

    pub fn bad_request(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            message: message.into(),
        }
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            message: message.into(),
        }
    }

    pub fn internal(error: impl std::fmt::Display) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: format!("{error:#}"),
        }
    }
}

impl IntoResponse for AuthError {
    fn into_response(self) -> Response {
        let status = self.status;
        let mut response = (status, self.message).into_response();
        if status == StatusCode::UNAUTHORIZED {
            response
                .headers_mut()
                .insert(WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        }
        response
    }
}

/// SQLite-backed token storage. It shares the control-plane database
/// connection, so token writes serialize with sessions and allocator state.
#[derive(Clone)]
struct TokenStore {
    connection: Connection,
}

impl TokenStore {
    async fn open(connection: Connection) -> anyhow::Result<Self> {
        connection
            .call(|db| {
                db.execute_batch(TOKEN_SCHEMA)?;
                Ok::<_, SqliteError>(())
            })
            .await?;
        Ok(Self { connection })
    }

    async fn create(
        &self,
        name: String,
        scopes: Vec<Scope>,
        expires_at: Option<DateTime<Utc>>,
        now: DateTime<Utc>,
    ) -> anyhow::Result<(ApiTokenRecord, String)> {
        let id = Uuid::now_v7().simple().to_string();
        let token = format!("uat_{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let token_hash = hash_token(&token);
        let scopes_json = serde_json::to_string(&scopes)?;
        let created_at = now.to_rfc3339();
        let expires_at = expires_at.map(|value| value.to_rfc3339());
        let record = ApiTokenRecord {
            id: id.clone(),
            name: name.clone(),
            scopes,
            state: "active".to_string(),
            created_at: created_at.clone(),
            expires_at: expires_at.clone(),
            last_used_at: None,
            revoked_at: None,
        };
        self.connection
            .call(move |db| {
                db.execute(
                    "INSERT INTO api_tokens
                     (id, name, token_hash, scopes_json, created_at, expires_at,
                      last_used_at, revoked_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, NULL)",
                    params![id, name, token_hash, scopes_json, created_at, expires_at],
                )?;
                Ok::<_, SqliteError>(())
            })
            .await?;
        Ok((record, token))
    }

    async fn list(&self, now: DateTime<Utc>) -> anyhow::Result<Vec<ApiTokenRecord>> {
        Ok(self
            .connection
            .call(move |db| {
                let mut statement = db.prepare(
                    "SELECT id, name, scopes_json, created_at, expires_at, last_used_at, revoked_at
                     FROM api_tokens ORDER BY created_at DESC, id",
                )?;
                let mut rows = statement.query([])?;
                let mut tokens = Vec::new();
                while let Some(row) = rows.next()? {
                    tokens.push(record_from_row(row, now)?);
                }
                Ok::<_, SqliteError>(tokens)
            })
            .await?)
    }

    async fn authenticate(
        &self,
        token: &str,
        now: DateTime<Utc>,
    ) -> anyhow::Result<Option<ApiTokenRecord>> {
        let token_hash = hash_token(token);
        Ok(self
            .connection
            .call(move |db| {
                let record = db
                    .query_row(
                        "SELECT id, name, scopes_json, created_at, expires_at,
                                last_used_at, revoked_at
                         FROM api_tokens WHERE token_hash = ?1",
                        params![token_hash],
                        |row| record_from_row(row, now),
                    )
                    .optional()?;
                let Some(mut record) = record else {
                    return Ok::<_, SqliteError>(None);
                };
                if record.state != "active" {
                    return Ok(None);
                }
                let should_touch = record
                    .last_used_at
                    .as_deref()
                    .and_then(parse_time)
                    .is_none_or(|last| now.signed_duration_since(last) >= Duration::minutes(1));
                if should_touch {
                    let last_used_at = now.to_rfc3339();
                    db.execute(
                        "UPDATE api_tokens SET last_used_at = ?2 WHERE id = ?1",
                        params![record.id.as_str(), last_used_at.as_str()],
                    )?;
                    record.last_used_at = Some(last_used_at);
                }
                Ok(Some(record))
            })
            .await?)
    }

    async fn revoke(&self, id: &str, now: DateTime<Utc>) -> anyhow::Result<Option<ApiTokenRecord>> {
        let id = id.to_string();
        let revoked_at = now.to_rfc3339();
        Ok(self
            .connection
            .call(move |db| {
                let updated = db.execute(
                    "UPDATE api_tokens
                     SET revoked_at = COALESCE(revoked_at, ?2)
                     WHERE id = ?1",
                    params![id.as_str(), revoked_at.as_str()],
                )?;
                if updated == 0 {
                    return Ok::<_, SqliteError>(None);
                }
                db.query_row(
                    "SELECT id, name, scopes_json, created_at, expires_at,
                            last_used_at, revoked_at
                     FROM api_tokens WHERE id = ?1",
                    params![id.as_str()],
                    |row| record_from_row(row, now),
                )
                .optional()
            })
            .await?)
    }
}

/// Authentication state shared by the REST routers.
pub struct Auth {
    admin_hash: Option<[u8; 32]>,
    tokens: TokenStore,
}

impl Auth {
    pub async fn new(connection: Connection, admin_token: Option<String>) -> anyhow::Result<Self> {
        let tokens = TokenStore::open(connection).await?;
        let admin_hash = admin_token.map(|token| digest(token.as_bytes()));
        Ok(Self { admin_hash, tokens })
    }

    pub fn enabled(&self) -> bool {
        self.admin_hash.is_some()
    }

    pub async fn authenticate(&self, headers: &HeaderMap) -> Result<Principal, AuthError> {
        let Some(admin_hash) = self.admin_hash else {
            return Ok(Principal::Anonymous);
        };
        let Some(token) = bearer(headers) else {
            return Err(AuthError::unauthorized());
        };
        if constant_time_eq(&digest(token.as_bytes()), &admin_hash) {
            return Ok(Principal::Admin);
        }
        if !token.starts_with("uat_") {
            return Err(AuthError::unauthorized());
        }
        match self.tokens.authenticate(token, Utc::now()).await {
            Ok(Some(record)) => Ok(Principal::Token(record)),
            Ok(None) => Err(AuthError::unauthorized()),
            Err(error) => Err(AuthError::internal(error)),
        }
    }

    pub async fn require(&self, headers: &HeaderMap, scope: Scope) -> Result<Principal, AuthError> {
        let principal = self.authenticate(headers).await?;
        check_principal(&principal, scope)?;
        Ok(principal)
    }

    pub fn require_principal(&self, principal: &Principal, scope: Scope) -> Result<(), AuthError> {
        check_principal(principal, scope)
    }

    pub async fn require_config(
        &self,
        headers: &HeaderMap,
        scope: Scope,
    ) -> Result<Principal, AuthError> {
        let principal = self.authenticate(headers).await?;
        if matches!(principal, Principal::Anonymous) {
            return Err(AuthError::forbidden(
                "the configuration API requires an authenticated token",
            ));
        }
        check_principal(&principal, scope)?;
        Ok(principal)
    }

    pub async fn require_admin(&self, headers: &HeaderMap) -> Result<Principal, AuthError> {
        match self.authenticate(headers).await? {
            Principal::Admin => Ok(Principal::Admin),
            Principal::Anonymous => Err(AuthError::forbidden(
                "token management requires UAT_HTTP_TOKEN",
            )),
            Principal::Token(_) => Err(AuthError::forbidden("admin token required")),
        }
    }

    pub async fn require_any(&self, headers: &HeaderMap) -> Result<Principal, AuthError> {
        self.authenticate(headers).await
    }

    pub async fn create_token(
        &self,
        name: &str,
        scopes: Vec<String>,
        expires_at: Option<&str>,
    ) -> Result<(ApiTokenRecord, String), AuthError> {
        let name = name.trim();
        if name.is_empty() || name.chars().count() > 64 {
            return Err(AuthError::bad_request(
                "token name must be 1 to 64 characters",
            ));
        }
        let scopes = parse_scopes(scopes)?;
        let expires_at = match expires_at {
            Some(value) => {
                let value = DateTime::parse_from_rfc3339(value)
                    .map_err(|_| AuthError::bad_request("expiresAt must be an RFC3339 timestamp"))?
                    .with_timezone(&Utc);
                if value <= Utc::now() {
                    return Err(AuthError::bad_request("expiresAt must be in the future"));
                }
                Some(value)
            }
            None => None,
        };
        self.tokens
            .create(name.to_string(), scopes, expires_at, Utc::now())
            .await
            .map_err(AuthError::internal)
    }

    pub async fn list_tokens(&self) -> Result<Vec<ApiTokenRecord>, AuthError> {
        self.tokens
            .list(Utc::now())
            .await
            .map_err(AuthError::internal)
    }

    pub async fn revoke_token(&self, id: &str) -> Result<Option<ApiTokenRecord>, AuthError> {
        self.tokens
            .revoke(id, Utc::now())
            .await
            .map_err(AuthError::internal)
    }
}

fn check_principal(principal: &Principal, scope: Scope) -> Result<(), AuthError> {
    match principal {
        Principal::Admin | Principal::Anonymous => Ok(()),
        Principal::Token(record) if record.scopes.contains(&scope) => Ok(()),
        Principal::Token(_) => Err(AuthError::forbidden(format!("missing scope {scope}"))),
    }
}

fn parse_scopes(values: Vec<String>) -> Result<Vec<Scope>, AuthError> {
    if values.is_empty() {
        return Err(AuthError::bad_request("scopes cannot be empty"));
    }
    let mut scopes = Vec::with_capacity(values.len());
    for value in values {
        let scope = value.parse::<Scope>().map_err(AuthError::bad_request)?;
        if !scopes.contains(&scope) {
            scopes.push(scope);
        }
    }
    Ok(scopes)
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
        .filter(|value| !value.is_empty())
}

fn digest(value: &[u8]) -> [u8; 32] {
    let digest = Sha256::digest(value);
    let mut output = [0u8; 32];
    output.copy_from_slice(&digest);
    output
}

fn hash_token(token: &str) -> String {
    hex_lower(&digest(token.as_bytes()))
}

fn constant_time_eq(left: &[u8; 32], right: &[u8; 32]) -> bool {
    let mut difference = 0u8;
    for (left, right) in left.iter().zip(right) {
        difference |= left ^ right;
    }
    difference == 0
}

fn parse_time(value: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|value| value.with_timezone(&Utc))
}

fn is_expired(expires_at: Option<&str>, now: DateTime<Utc>) -> bool {
    let Some(value) = expires_at else {
        return false;
    };
    parse_time(value).is_none_or(|value| value <= now)
}

fn record_from_row(
    row: &tokio_rusqlite::rusqlite::Row<'_>,
    now: DateTime<Utc>,
) -> tokio_rusqlite::rusqlite::Result<ApiTokenRecord> {
    let scopes_json: String = row.get(2)?;
    let scopes = serde_json::from_str::<Vec<Scope>>(&scopes_json).map_err(|error| {
        SqliteError::InvalidParameterName(format!("invalid token scopes: {error}"))
    })?;
    let expires_at: Option<String> = row.get(4)?;
    let revoked_at: Option<String> = row.get(6)?;
    let state = if revoked_at.is_some() {
        "revoked"
    } else if is_expired(expires_at.as_deref(), now) {
        "expired"
    } else {
        "active"
    };
    Ok(ApiTokenRecord {
        id: row.get(0)?,
        name: row.get(1)?,
        scopes,
        state: state.to_string(),
        created_at: row.get(3)?,
        expires_at,
        last_used_at: row.get(5)?,
        revoked_at,
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CreateTokenRequest {
    name: String,
    scopes: Vec<String>,
    expires_at: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CreateTokenResponse {
    api_token: ApiTokenRecord,
    token: String,
}

/// Routes for token management and identity introspection.
pub fn router(auth: Arc<Auth>) -> Router {
    Router::new()
        .route("/v1/tokens", get(list_tokens).post(create_token))
        .route("/v1/tokens/{id}", axum::routing::delete(revoke_token))
        .route("/v1/auth/me", get(me))
        .with_state(auth)
}

async fn create_token(
    State(auth): State<Arc<Auth>>,
    headers: HeaderMap,
    Json(request): Json<CreateTokenRequest>,
) -> Result<(StatusCode, Json<CreateTokenResponse>), AuthError> {
    auth.require_admin(&headers).await?;
    let CreateTokenRequest {
        name,
        scopes,
        expires_at,
    } = request;
    let (api_token, token) = auth
        .create_token(&name, scopes, expires_at.as_deref())
        .await?;
    Ok((
        StatusCode::CREATED,
        Json(CreateTokenResponse { api_token, token }),
    ))
}

async fn list_tokens(
    State(auth): State<Arc<Auth>>,
    headers: HeaderMap,
) -> Result<Json<Vec<ApiTokenRecord>>, AuthError> {
    auth.require_admin(&headers).await?;
    Ok(Json(auth.list_tokens().await?))
}

async fn revoke_token(
    State(auth): State<Arc<Auth>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<ApiTokenRecord>, AuthError> {
    auth.require_admin(&headers).await?;
    auth.revoke_token(&id)
        .await?
        .map(Json)
        .ok_or_else(|| AuthError::not_found("unknown token"))
}

async fn me(State(auth): State<Arc<Auth>>, headers: HeaderMap) -> Result<Json<Value>, AuthError> {
    let principal = auth.require_any(&headers).await?;
    Ok(Json(match principal {
        Principal::Admin => json!({"kind": "admin", "scopes": ["*"]}),
        Principal::Token(record) => json!({
            "kind": "token",
            "id": record.id,
            "name": record.name,
            "scopes": record.scopes,
        }),
        Principal::Anonymous => json!({"kind": "anonymous", "scopes": []}),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn auth(admin: Option<&str>) -> Auth {
        let connection = Connection::open_in_memory().await.unwrap();
        Auth::new(connection, admin.map(str::to_string))
            .await
            .unwrap()
    }

    fn bearer_headers(token: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {token}")).unwrap(),
        );
        headers
    }

    #[tokio::test]
    async fn token_lifecycle_and_scope_checks() {
        let auth = auth(Some("admin-token")).await;
        let (record, token) = auth
            .create_token("ci", vec!["sessions:read".to_string()], None)
            .await
            .unwrap();
        assert_eq!(record.name, "ci");
        assert_eq!(record.state, "active");
        assert!(token.starts_with("uat_"));

        let headers = bearer_headers(&token);
        assert!(matches!(
            auth.require(&headers, Scope::SessionsRead).await.unwrap(),
            Principal::Token(_)
        ));
        assert!(auth.require(&headers, Scope::SessionsWrite).await.is_err());
        assert!(
            auth.require(&bearer_headers("admin-token"), Scope::ConfigWrite)
                .await
                .is_ok()
        );

        let listed = auth.list_tokens().await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, record.id);

        auth.revoke_token(&record.id).await.unwrap().unwrap();
        assert!(auth.authenticate(&headers).await.is_err());
        let revoked = auth.list_tokens().await.unwrap();
        assert_eq!(revoked[0].state, "revoked");
    }

    #[tokio::test]
    async fn expired_tokens_are_rejected() {
        let auth = auth(Some("admin-token")).await;
        let now = Utc::now();
        let (record, token) = auth
            .tokens
            .create(
                "short".to_string(),
                vec![Scope::SessionsRead],
                Some(now + Duration::seconds(1)),
                now,
            )
            .await
            .unwrap();
        assert_eq!(record.state, "active");
        assert!(
            auth.tokens
                .authenticate(&token, now + Duration::seconds(2))
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn disabled_auth_allows_anonymous_but_not_config_or_admin() {
        let auth = auth(None).await;
        let headers = HeaderMap::new();
        assert!(matches!(
            auth.require(&headers, Scope::SessionsRead).await.unwrap(),
            Principal::Anonymous
        ));
        assert!(
            auth.require_config(&headers, Scope::ConfigRead)
                .await
                .is_err()
        );
        assert!(auth.require_admin(&headers).await.is_err());
    }

    #[tokio::test]
    async fn unknown_and_wildcard_scopes_are_rejected() {
        let auth = auth(Some("admin-token")).await;
        assert!(
            auth.create_token("bad", vec!["unknown".to_string()], None)
                .await
                .is_err()
        );
        assert!(
            auth.create_token("wildcard", vec!["*".to_string()], None)
                .await
                .is_err()
        );
    }
}
