use super::config::{McpConfigStore, McpTransportConfig};
use crate::config::{Config, write_json};
use anyhow::{Context, Result, anyhow, bail};
use fs2::FileExt;
use rmcp::transport::auth::{
    AuthError, AuthorizationCallback, AuthorizationManager, AuthorizationRequest,
    AuthorizationSession, CredentialRefreshGuard, CredentialStore, StoredCredentials,
};
use std::path::PathBuf;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const DEFAULT_REDIRECT_URI: &str = "http://127.0.0.1:8765/callback";
const CALLBACK_TIMEOUT: Duration = Duration::from_secs(300);

pub(super) struct FileCredentialStore {
    path: PathBuf,
}

impl FileCredentialStore {
    pub(super) fn new(path: PathBuf) -> Self {
        Self { path }
    }
}

#[async_trait::async_trait]
impl CredentialStore for FileCredentialStore {
    async fn load(&self) -> Result<Option<StoredCredentials>, AuthError> {
        match tokio::fs::read(&self.path).await {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|error| AuthError::CredentialStoreError(error.to_string())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(AuthError::CredentialStoreError(error.to_string())),
        }
    }

    async fn save(&self, credentials: StoredCredentials) -> Result<(), AuthError> {
        write_json(&self.path, &credentials, true)
            .await
            .map_err(|error| AuthError::CredentialStoreError(error.to_string()))
    }

    async fn clear(&self) -> Result<(), AuthError> {
        match tokio::fs::remove_file(&self.path).await {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(AuthError::CredentialStoreError(error.to_string())),
        }
    }

    async fn acquire_refresh_guard(&self) -> Result<Option<CredentialRefreshGuard>, AuthError> {
        let Some(parent) = self.path.parent() else {
            return Ok(None);
        };
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|error| AuthError::CredentialStoreError(error.to_string()))?;
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.path.with_extension("lock"))
            .map_err(|error| AuthError::CredentialStoreError(error.to_string()))?;
        lock.lock_exclusive()
            .map_err(|error| AuthError::CredentialStoreError(error.to_string()))?;
        Ok(Some(CredentialRefreshGuard::new(lock)))
    }
}

pub(super) fn store_for(store: &McpConfigStore, server: &str) -> Result<FileCredentialStore> {
    Ok(FileCredentialStore::new(
        store.oauth_credentials_path(server)?,
    ))
}

pub async fn authorize(config: &Config, server: &str, redirect_uri: Option<String>) -> Result<()> {
    let store = McpConfigStore::new(&config.cwd, config.manager.directory());
    let effective = store.resolve(server).await?;
    let server_config = effective.parse()?;
    if !server_config.enabled {
        bail!("MCP server {server:?} is disabled");
    }
    let McpTransportConfig::StreamableHttp { url, .. } = &server_config.transport else {
        bail!("MCP OAuth requires streamable-http transport");
    };
    let oauth = server_config
        .oauth
        .as_ref()
        .ok_or_else(|| anyhow!("MCP server {server:?} must configure `oauth: {{}}`"))?;
    let redirect_uri = redirect_uri
        .or_else(|| oauth.redirect_uri.clone())
        .unwrap_or_else(|| DEFAULT_REDIRECT_URI.to_string());
    let environment = config.environment.snapshot().await;
    let mut manager = AuthorizationManager::new(url.clone())
        .await
        .context("cannot initialize MCP OAuth discovery")?;
    manager.set_credential_store(store_for(&store, server)?);
    let metadata = manager
        .resolve_metadata()
        .await
        .context("cannot discover MCP OAuth metadata")?;
    manager.set_metadata(metadata.metadata);
    let mut request = AuthorizationRequest::new(redirect_uri.clone()).with_client_name("UAT");
    if let Some(client_id) = expand_optional(oauth.client_id.as_deref(), &environment)? {
        request = request.with_preregistered_client(client_id);
    }
    if let Some(client_secret) = expand_optional(oauth.client_secret.as_deref(), &environment)? {
        request = request.with_client_secret(client_secret);
    }
    if !oauth.scopes.is_empty() {
        request = request.with_scopes(oauth.scopes.clone());
    }
    let session = AuthorizationSession::new(manager, request)
        .await
        .map_err(|(_, error)| anyhow!("cannot start MCP OAuth authorization: {error}"))?;
    eprintln!("OAuth authorization URL: {}", session.auth_url);
    eprintln!("Waiting for OAuth callback at {redirect_uri}");
    let callback = wait_for_callback(&redirect_uri).await?;
    let parsed = AuthorizationCallback::from_redirect_url(&callback)
        .context("invalid MCP OAuth callback")?;
    session
        .auth_manager
        .exchange_code_for_token_with_issuer(
            &parsed.code,
            &parsed.csrf_token,
            parsed.issuer.as_deref(),
        )
        .await
        .context("MCP OAuth token exchange failed")?;
    println!("Authorized MCP server {server}");
    Ok(())
}

fn expand_optional(
    value: Option<&str>,
    environment: &std::collections::BTreeMap<String, String>,
) -> Result<Option<String>> {
    value
        .map(|value| super::runtime::expand_template(value, environment))
        .transpose()
}

async fn wait_for_callback(redirect_uri: &str) -> Result<String> {
    let url = reqwest::Url::parse(redirect_uri).context("invalid OAuth redirect URI")?;
    if url.scheme() != "http"
        || !matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))
    {
        bail!("OAuth redirect URI must use http on loopback");
    }
    let host = url.host_str().unwrap_or("127.0.0.1");
    let port = url
        .port_or_known_default()
        .ok_or_else(|| anyhow!("OAuth redirect URI requires a port"))?;
    let listener = TcpListener::bind((host, port))
        .await
        .with_context(|| format!("cannot bind OAuth callback listener on {host}:{port}"))?;
    let (mut stream, _) = tokio::time::timeout(CALLBACK_TIMEOUT, listener.accept())
        .await
        .context("timed out waiting for OAuth callback")?
        .context("cannot accept OAuth callback")?;
    let mut request = Vec::new();
    let mut buffer = [0_u8; 4096];
    while request.len() < 16_384 {
        let read = stream
            .read(&mut buffer)
            .await
            .context("cannot read OAuth callback")?;
        if read == 0 {
            break;
        }
        request.extend_from_slice(&buffer[..read]);
        if request.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
        }
    }
    let request = String::from_utf8_lossy(&request);
    let target = request
        .split_whitespace()
        .nth(1)
        .ok_or_else(|| anyhow!("OAuth callback request is missing its target"))?;
    let callback = format!("http://{host}:{port}{target}");
    let body = if target.starts_with(url.path()) {
        "MCP authorization received. You can close this window."
    } else {
        "Unexpected callback path."
    };
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    let _ = stream.write_all(response.as_bytes()).await;
    Ok(callback)
}
