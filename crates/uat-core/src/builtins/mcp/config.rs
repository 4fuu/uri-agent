//! Layered user and project MCP server configuration, with validation.

#[cfg(any(feature = "serve", test))]
use crate::config::{ConfigScope, write_json};
use crate::config::{display_path, validate_environment_name};
use crate::plugin::PluginEnvironment;
use anyhow::{Context, Result, anyhow, bail};
use http::{HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::Digest;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub(crate) const PROJECT_CONFIG: &str = ".agents/mcp.json";
pub(crate) const GLOBAL_CONFIG: &str = "mcp.json";
pub(super) const MCP_SERVER_NAME_MAX_CHARS: usize = 100;

fn validate_server_name(name: &str) -> Result<()> {
    if name.trim().is_empty() {
        bail!("MCP server name cannot be empty");
    }
    if name.chars().count() > MCP_SERVER_NAME_MAX_CHARS {
        bail!(
            "MCP server name cannot exceed {} characters",
            MCP_SERVER_NAME_MAX_CHARS
        );
    }
    Ok(())
}
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct McpServerConfig {
    pub(super) description: String,
    #[serde(default = "enabled_by_default")]
    pub(super) enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) oauth: Option<McpOAuthConfig>,
    #[serde(flatten)]
    pub(super) transport: McpTransportConfig,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct McpOAuthConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) client_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) client_secret: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) scopes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) redirect_uri: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "transport", rename_all = "kebab-case")]
pub(super) enum McpTransportConfig {
    Stdio {
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<PathBuf>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        environment: BTreeMap<String, String>,
    },
    StreamableHttp {
        url: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        headers: BTreeMap<String, String>,
    },
}

impl McpServerConfig {
    pub(super) fn validate(&self, name: &str) -> Result<()> {
        validate_server_name(name)?;
        if self.description.trim().is_empty() {
            bail!("MCP server {name:?} requires a description");
        }
        if self.oauth.is_some()
            && !matches!(self.transport, McpTransportConfig::StreamableHttp { .. })
        {
            bail!("MCP server {name:?} OAuth requires streamable-http transport");
        }
        if let Some(oauth) = &self.oauth {
            if oauth.client_secret.is_some() && oauth.client_id.is_none() {
                bail!("MCP server {name:?} OAuth clientSecret requires clientId");
            }
            if let Some(client_secret) = &oauth.client_secret
                && !template_references_environment(client_secret)
            {
                bail!(
                    "MCP server {name:?} OAuth clientSecret must reference Agent Environment with ${{NAME}}"
                );
            }
        }
        match &self.transport {
            McpTransportConfig::Stdio {
                command,
                environment,
                ..
            } => {
                if command.trim().is_empty() {
                    bail!("MCP server {name:?} requires a stdio command");
                }
                for (target, source) in environment {
                    validate_environment_name(target).with_context(|| {
                        format!("invalid MCP server {name:?} process environment name")
                    })?;
                    validate_environment_name(source).with_context(|| {
                        format!("invalid MCP server {name:?} Agent Environment reference")
                    })?;
                }
            }
            McpTransportConfig::StreamableHttp { url, headers } => {
                validate_http_url(url)
                    .with_context(|| format!("invalid MCP server {name:?} URL"))?;
                for (header, template) in headers {
                    header.parse::<HeaderName>().with_context(|| {
                        format!("invalid MCP server {name:?} HTTP header {header:?}")
                    })?;
                    if self.oauth.is_some() && header.eq_ignore_ascii_case("authorization") {
                        bail!(
                            "MCP server {name:?} OAuth manages the Authorization header; remove it from headers"
                        );
                    }
                    if sensitive_header(header) && !template_references_environment(template) {
                        bail!(
                            "MCP server {name:?} credential header {header:?} must reference Agent Environment with ${{NAME}}"
                        );
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) fn validate_session(&self, name: &str) -> Result<()> {
        validate_server_name(name)?;
        if self.oauth.is_some()
            && !matches!(self.transport, McpTransportConfig::StreamableHttp { .. })
        {
            bail!("MCP server {name:?} OAuth requires streamable-http transport");
        }
        if let Some(oauth) = &self.oauth
            && oauth.client_secret.is_some()
            && oauth.client_id.is_none()
        {
            bail!("MCP server {name:?} OAuth clientSecret requires clientId");
        }
        match &self.transport {
            McpTransportConfig::Stdio {
                command,
                environment,
                ..
            } => {
                if command.trim().is_empty() {
                    bail!("MCP server {name:?} requires a stdio command");
                }
                for target in environment.keys() {
                    validate_environment_name(target).with_context(|| {
                        format!("invalid MCP server {name:?} process environment name")
                    })?;
                }
            }
            McpTransportConfig::StreamableHttp { url, headers } => {
                validate_http_url(url)
                    .with_context(|| format!("invalid MCP server {name:?} URL"))?;
                for (header, value) in headers {
                    header.parse::<HeaderName>().with_context(|| {
                        format!("invalid MCP server {name:?} HTTP header {header:?}")
                    })?;
                    if self.oauth.is_some() && header.eq_ignore_ascii_case("authorization") {
                        bail!(
                            "MCP server {name:?} OAuth manages the Authorization header; remove it from headers"
                        );
                    }
                    HeaderValue::from_str(value).with_context(|| {
                        format!("invalid MCP server {name:?} HTTP header {header:?}")
                    })?;
                }
            }
        }
        Ok(())
    }
}

fn enabled_by_default() -> bool {
    true
}

#[derive(Clone, Debug)]
pub(super) struct EffectiveServer {
    pub(super) name: String,
    pub(super) raw: Value,
    pub(super) value_mode: McpValueMode,
}

impl EffectiveServer {
    pub(super) fn parse(&self) -> Result<McpServerConfig> {
        let config: McpServerConfig = serde_json::from_value(self.raw.clone())
            .with_context(|| format!("invalid MCP server configuration for {:?}", self.name))?;
        match self.value_mode {
            McpValueMode::EnvironmentReferences => config.validate(&self.name)?,
            McpValueMode::Literal => config.validate_session(&self.name)?,
        }
        Ok(config)
    }
}

#[derive(Clone)]
enum McpConfigSource {
    Layered {
        project: PathBuf,
        global: PathBuf,
        extra: BTreeMap<String, Value>,
    },
    #[cfg(any(feature = "agent", test))]
    Explicit { servers: BTreeMap<String, Value> },
}

#[derive(Clone)]
pub(crate) struct McpConfigStore {
    base_dir: PathBuf,
    source: McpConfigSource,
    #[cfg(unix)]
    pub(super) guard: Option<PathBuf>,
}

impl McpConfigStore {
    pub(crate) fn new(cwd: &Path, config_directory: &Path) -> Self {
        Self {
            base_dir: cwd.to_path_buf(),
            #[cfg(unix)]
            guard: None,
            source: McpConfigSource::Layered {
                project: cwd.join(PROJECT_CONFIG),
                global: config_directory.join(GLOBAL_CONFIG),
                extra: BTreeMap::new(),
            },
        }
    }

    #[cfg(any(feature = "agent", test))]
    pub(super) fn explicit(cwd: &Path, servers: BTreeMap<String, Value>) -> Self {
        Self {
            base_dir: cwd.to_path_buf(),
            #[cfg(unix)]
            guard: None,
            source: McpConfigSource::Explicit { servers },
        }
    }

    pub(super) fn is_explicit(&self) -> bool {
        #[cfg(any(feature = "agent", test))]
        {
            matches!(self.source, McpConfigSource::Explicit { .. })
        }
        #[cfg(not(any(feature = "agent", test)))]
        {
            false
        }
    }

    pub(crate) fn with_extra(mut self, extra: BTreeMap<String, Value>) -> Self {
        match &mut self.source {
            McpConfigSource::Layered { extra: slot, .. } => *slot = extra,
            #[cfg(any(feature = "agent", test))]
            McpConfigSource::Explicit { .. } => {}
        }
        self
    }

    #[cfg(any(feature = "serve", test))]
    fn path(&self, scope: ConfigScope) -> Result<PathBuf> {
        match &self.source {
            McpConfigSource::Layered {
                project, global, ..
            } => Ok(match scope {
                ConfigScope::Global => global.clone(),
                ConfigScope::Project => project.clone(),
            }),
            #[cfg(any(feature = "agent", test))]
            McpConfigSource::Explicit { .. } => {
                bail!("explicit MCP servers do not read or write configuration files")
            }
        }
    }

    pub(super) fn oauth_credentials_path(&self, server: &str) -> Result<PathBuf> {
        let global = match &self.source {
            McpConfigSource::Layered { global, .. } => global,
            #[cfg(any(feature = "agent", test))]
            McpConfigSource::Explicit { .. } => {
                bail!("explicit MCP servers do not use file-backed OAuth credentials")
            }
        };
        let digest = sha2::Sha256::digest(server.as_bytes());
        Ok(global
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("mcp-oauth")
            .join(format!("{}.json", crate::hex_lower(&digest))))
    }

    #[cfg(feature = "serve")]
    pub(crate) async fn document(&self, scope: ConfigScope) -> Result<Value> {
        read_document(&self.path(scope)?).await
    }

    #[cfg(any(feature = "serve", test))]
    pub(crate) async fn set_server(
        &self,
        scope: ConfigScope,
        name: &str,
        config: Value,
    ) -> Result<()> {
        validate_server_name(name)?;
        let parsed: McpServerConfig = serde_json::from_value(config.clone())
            .with_context(|| format!("invalid MCP server configuration for {name:?}"))?;
        parsed.validate(name)?;
        self.write_server(scope, name, Some(config)).await?;
        Ok(())
    }

    #[cfg(feature = "serve")]
    pub(crate) async fn delete_server(&self, scope: ConfigScope, name: &str) -> Result<bool> {
        if name.trim().is_empty() {
            bail!("MCP server name cannot be empty");
        }
        self.write_server(scope, name, None).await
    }

    #[cfg(any(feature = "serve", test))]
    async fn write_server(
        &self,
        scope: ConfigScope,
        name: &str,
        config: Option<Value>,
    ) -> Result<bool> {
        let path = self.path(scope)?;
        let mut document = read_document(&path).await?;
        let object = document.as_object_mut().ok_or_else(|| {
            anyhow!(
                "MCP configuration must be a JSON object: {}",
                display_path(&path)
            )
        })?;
        let servers = object
            .entry("servers")
            .or_insert_with(|| Value::Object(Default::default()));
        let servers = servers.as_object_mut().ok_or_else(|| {
            anyhow!(
                "MCP configuration servers must be an object: {}",
                display_path(&path)
            )
        })?;
        let changed = match config {
            Some(config) => {
                let changed = servers.get(name) != Some(&config);
                servers.insert(name.to_string(), config);
                changed
            }
            None => servers.remove(name).is_some(),
        };
        if changed {
            write_json(&path, &document, false).await?;
        }
        Ok(changed)
    }

    pub(super) fn effective_sync(&self) -> Result<BTreeMap<String, EffectiveServer>> {
        match &self.source {
            McpConfigSource::Layered {
                project,
                global,
                extra,
            } => {
                let global = read_servers_sync(global)?;
                let project = read_servers_sync(project)?;
                let mut servers = layer_servers(global, project);
                servers.extend(literal_servers(extra));
                Ok(servers)
            }
            #[cfg(any(feature = "agent", test))]
            McpConfigSource::Explicit { servers } => Ok(literal_servers(servers)),
        }
    }

    pub(super) async fn effective(&self) -> Result<BTreeMap<String, EffectiveServer>> {
        match &self.source {
            McpConfigSource::Layered {
                project,
                global,
                extra,
            } => {
                let global = read_servers(global).await?;
                let project = read_servers(project).await?;
                let mut servers = layer_servers(global, project);
                servers.extend(literal_servers(extra));
                Ok(servers)
            }
            #[cfg(any(feature = "agent", test))]
            McpConfigSource::Explicit { servers } => Ok(literal_servers(servers)),
        }
    }

    pub(super) async fn resolve(&self, name: &str) -> Result<EffectiveServer> {
        self.effective()
            .await?
            .remove(name)
            .ok_or_else(|| anyhow!("MCP server {name:?} is no longer configured"))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum McpValueMode {
    EnvironmentReferences,
    Literal,
}

#[derive(Clone)]
pub(super) struct McpResolver {
    store: McpConfigStore,
}

impl McpResolver {
    pub(super) fn new(store: McpConfigStore) -> Self {
        Self { store }
    }

    pub(super) async fn resolve(&self, name: &str) -> Result<(McpServerConfig, McpValueMode)> {
        let server = self.store.resolve(name).await?;
        Ok((server.parse()?, server.value_mode))
    }

    pub(super) fn store(&self) -> &McpConfigStore {
        &self.store
    }

    pub(super) fn project_directory(&self) -> PathBuf {
        self.store.base_dir.clone()
    }

    pub(super) fn environment_revision(&self, environment: &PluginEnvironment) -> u64 {
        environment.revision()
    }
}

fn literal_servers(values: &BTreeMap<String, Value>) -> BTreeMap<String, EffectiveServer> {
    values
        .iter()
        .map(|(name, raw)| {
            (
                name.clone(),
                EffectiveServer {
                    name: name.clone(),
                    raw: raw.clone(),
                    value_mode: McpValueMode::Literal,
                },
            )
        })
        .collect()
}

fn layer_servers(
    global: BTreeMap<String, Value>,
    project: BTreeMap<String, Value>,
) -> BTreeMap<String, EffectiveServer> {
    let mut effective = global
        .into_iter()
        .map(|(name, raw)| {
            (
                name.clone(),
                EffectiveServer {
                    name,
                    raw,
                    value_mode: McpValueMode::EnvironmentReferences,
                },
            )
        })
        .collect::<BTreeMap<_, _>>();
    for (name, raw) in project {
        effective.insert(
            name.clone(),
            EffectiveServer {
                name,
                raw,
                value_mode: McpValueMode::EnvironmentReferences,
            },
        );
    }
    effective
}

fn read_servers_sync(path: &Path) -> Result<BTreeMap<String, Value>> {
    if !path.exists() {
        return Ok(BTreeMap::new());
    }
    let bytes = std::fs::read(path)
        .with_context(|| format!("cannot read MCP configuration {}", display_path(path)))?;
    parse_servers(&bytes, path)
}

async fn read_servers(path: &Path) -> Result<BTreeMap<String, Value>> {
    if !path.exists() {
        return Ok(BTreeMap::new());
    }
    let bytes = tokio::fs::read(path)
        .await
        .with_context(|| format!("cannot read MCP configuration {}", display_path(path)))?;
    parse_servers(&bytes, path)
}

#[cfg(any(feature = "serve", test))]
async fn read_document(path: &Path) -> Result<Value> {
    if !path.exists() {
        return Ok(serde_json::json!({"servers": {}}));
    }
    let bytes = tokio::fs::read(path)
        .await
        .with_context(|| format!("cannot read MCP configuration {}", display_path(path)))?;
    let document: Value = serde_json::from_slice(&bytes)
        .with_context(|| format!("cannot parse MCP configuration {}", display_path(path)))?;
    if !document.is_object() {
        bail!(
            "MCP configuration must be a JSON object: {}",
            display_path(path)
        );
    }
    Ok(document)
}

fn parse_servers(bytes: &[u8], path: &Path) -> Result<BTreeMap<String, Value>> {
    let document: Value = serde_json::from_slice(bytes)
        .with_context(|| format!("cannot parse MCP configuration {}", display_path(path)))?;
    let object = document.as_object().ok_or_else(|| {
        anyhow!(
            "MCP configuration must be a JSON object: {}",
            display_path(path)
        )
    })?;
    let Some(servers) = object.get("servers") else {
        return Ok(BTreeMap::new());
    };
    let servers = servers.as_object().ok_or_else(|| {
        anyhow!(
            "MCP configuration servers must be an object: {}",
            display_path(path)
        )
    })?;
    Ok(servers
        .iter()
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect())
}

pub(super) fn validate_http_url(value: &str) -> Result<()> {
    let url = reqwest::Url::parse(value).context("URL is not valid")?;
    if !url.username().is_empty() || url.password().is_some() {
        bail!("MCP URLs cannot contain credentials; use Agent Environment header templates");
    }
    let loopback = url.host_str().is_some_and(|host| {
        host.eq_ignore_ascii_case("localhost")
            || host
                .trim_matches(['[', ']'])
                .parse::<std::net::IpAddr>()
                .is_ok_and(|address| address.is_loopback())
    });
    match url.scheme() {
        "https" => Ok(()),
        "http" if loopback => Ok(()),
        "http" => bail!("remote MCP URLs must use HTTPS"),
        scheme => bail!("unsupported MCP URL scheme {scheme:?}"),
    }
}

fn sensitive_header(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "authorization"
            | "proxy-authorization"
            | "cookie"
            | "set-cookie"
            | "x-api-key"
            | "api-key"
            | "x-auth-token"
    )
}

fn template_references_environment(template: &str) -> bool {
    template
        .find("${")
        .is_some_and(|start| template[start + 2..].find('}').is_some_and(|end| end > 0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn long_server_names_are_rejected_in_both_validation_modes() {
        let long = "a".repeat(MCP_SERVER_NAME_MAX_CHARS + 1);
        let config: McpServerConfig = serde_json::from_value(json!({
            "description": "Test server",
            "transport": "stdio",
            "command": "test-server"
        }))
        .unwrap();
        assert!(
            config
                .validate(&long)
                .unwrap_err()
                .to_string()
                .contains("cannot exceed")
        );
        assert!(
            config
                .validate_session(&long)
                .unwrap_err()
                .to_string()
                .contains("cannot exceed")
        );
        let raw = json!({
            "description": "Test server",
            "transport": "stdio",
            "command": "test-server"
        });
        for value_mode in [McpValueMode::EnvironmentReferences, McpValueMode::Literal] {
            let server = EffectiveServer {
                name: long.clone(),
                raw: raw.clone(),
                value_mode,
            };
            let error = server.parse().unwrap_err();
            assert!(format!("{error:#}").contains("cannot exceed"));
        }
        let boundary = "a".repeat(MCP_SERVER_NAME_MAX_CHARS);
        config.validate(&boundary).unwrap();
        config.validate_session(&boundary).unwrap();
    }

    #[tokio::test]
    async fn long_server_names_are_rejected_when_saving_configuration() {
        let temporary = tempfile::tempdir().unwrap();
        let store = McpConfigStore::new(
            &temporary.path().join("project"),
            &temporary.path().join("config"),
        );
        let long = "a".repeat(MCP_SERVER_NAME_MAX_CHARS + 1);
        let config = json!({
            "description": "Test server",
            "transport": "stdio",
            "command": "test-server"
        });
        for scope in [ConfigScope::Project, ConfigScope::Global] {
            let error = store
                .set_server(scope, &long, config.clone())
                .await
                .unwrap_err();
            assert!(error.to_string().contains("cannot exceed"));
        }
    }

    #[tokio::test]
    async fn explicit_store_ignores_layered_files_and_refuses_file_management() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("project");
        let config = temp.path().join("config");
        std::fs::create_dir_all(project.join(".agents")).unwrap();
        std::fs::create_dir_all(&config).unwrap();
        let entry = |cmd: &str, desc: &str| json!({"description": desc, "transport": "stdio", "command": cmd});
        let global_file = config.join(GLOBAL_CONFIG);
        let project_file = project.join(PROJECT_CONFIG);
        std::fs::write(
            &global_file,
            json!({"servers": {
                "global-only": entry("decoy-g", "Decoy G"), "shared": entry("decoy-gs", "Decoy GS")
            }})
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            &project_file,
            json!({"servers": {
                "project-only": entry("decoy-p", "Decoy P"), "shared": entry("decoy-ps", "Decoy PS")
            }})
            .to_string(),
        )
        .unwrap();

        let layered = McpConfigStore::new(&project, &config);
        assert_eq!(
            layered
                .effective_sync()
                .unwrap()
                .into_keys()
                .collect::<Vec<_>>(),
            ["global-only", "project-only", "shared"]
        );
        let layered_shared = layered
            .effective_sync()
            .unwrap()
            .remove("shared")
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(
            layered_shared.description, "Decoy PS",
            "project decoy overrides global"
        );

        let store = McpConfigStore::explicit(
            &project,
            BTreeMap::from([
                ("shared".into(), entry("explicit-cmd", "Explicit shared")),
                (
                    "only-explicit".into(),
                    entry("explicit-only-cmd", "Explicit only"),
                ),
            ]),
        );
        assert!(store.is_explicit());
        assert_eq!(McpResolver::new(store.clone()).project_directory(), project);
        let expected = vec!["only-explicit".to_string(), "shared".to_string()];
        for names in [
            store
                .effective_sync()
                .unwrap()
                .into_keys()
                .collect::<Vec<_>>(),
            store
                .effective()
                .await
                .unwrap()
                .into_keys()
                .collect::<Vec<_>>(),
        ] {
            assert_eq!(names, expected);
        }
        let shared = store.effective().await.unwrap().remove("shared").unwrap();
        assert_eq!(shared.value_mode, McpValueMode::Literal);
        assert_eq!(shared.parse().unwrap().description, "Explicit shared");
        assert!(store.resolve("global-only").await.is_err());
        assert!(store.resolve("project-only").await.is_err());

        let oauth_dir = config.join("mcp-oauth");
        std::fs::create_dir_all(&oauth_dir).unwrap();
        let sentinel = oauth_dir.join("sentinel.json");
        std::fs::write(&sentinel, b"dummy-oauth-bytes").unwrap();
        let corrupt_g = b"{ broken global";
        let corrupt_p = b"{ broken project";
        std::fs::write(&global_file, corrupt_g).unwrap();
        std::fs::write(&project_file, corrupt_p).unwrap();
        assert!(
            layered.effective_sync().is_err(),
            "layered control sees corruption"
        );
        assert_eq!(
            store
                .effective()
                .await
                .unwrap()
                .into_keys()
                .collect::<Vec<_>>(),
            expected
        );
        assert_eq!(
            store
                .effective_sync()
                .unwrap()
                .into_keys()
                .collect::<Vec<_>>(),
            expected
        );

        assert!(store.oauth_credentials_path("shared").is_err());
        assert!(super::super::oauth::store_for(&store, "shared").is_err());
        assert!(layered.oauth_credentials_path("shared").is_ok());
        for scope in [ConfigScope::Global, ConfigScope::Project] {
            assert!(
                store
                    .set_server(scope, "smuggled", entry("smuggled", "S"))
                    .await
                    .is_err()
            );
            assert!(store.write_server(scope, "smuggled", None).await.is_err());
            #[cfg(feature = "serve")]
            assert!(store.document(scope).await.is_err());
        }
        assert_eq!(std::fs::read(&global_file).unwrap(), corrupt_g);
        assert_eq!(std::fs::read(&project_file).unwrap(), corrupt_p);
        assert_eq!(std::fs::read(&sentinel).unwrap(), b"dummy-oauth-bytes");
        assert_eq!(
            std::fs::read_dir(&config).unwrap().count(),
            2,
            "no files written to config"
        );
    }
}
