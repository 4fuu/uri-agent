//! MCP connection runtime: client transport setup, connection reuse, and
//! structured result delivery.

use super::config::{
    McpConfigStore, McpResolver, McpServerConfig, McpTransportConfig, McpValueMode,
};
use crate::image_processing::{ImageKind, image_note, prepare_image};
use crate::plugin::PluginEnvironment;
use crate::process::ProcessTree;
use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use http::{HeaderName, HeaderValue};
use rmcp::ErrorData as McpError;
use rmcp::handler::client::ClientHandler;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CancelTaskParams, ClientCapabilities, ClientConfig,
    CompleteRequestParams, ElicitRequestParams, ElicitResult, ErrorCode, GetPromptRequestParams,
    GetTaskParams, Implementation, InputResponses, JsonObject, ProgressNotificationParam,
    ProtocolVersion, ReadResourceRequestParams, ReadResourceResponse, Reference, ResourceContents,
    ResourceUpdatedNotificationParam, ServerResult, SubscriptionFilter, TASKS_EXTENSION_ID,
    TaskStatusNotificationParams, UpdateTaskParams,
};
use rmcp::service::{
    NotificationContext, RequestContext, RunningService, RxJsonRpcMessage, TxJsonRpcMessage,
};
use rmcp::transport::async_rw::AsyncRwTransport;
use rmcp::transport::auth::{
    AuthClient, AuthorizationManager, InMemoryCredentialStore, OAuthClientConfig,
};
use rmcp::transport::common::client_side_sse::NeverRetry;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::transport::{StreamableHttpClientTransport, Transport};
use rmcp::{ClientLifecycleMode, ClientServiceExt, Peer, RoleClient};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex as SyncMutex};
use std::time::Duration;
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;

const MCP_CONNECTION_TIMEOUT: Duration = Duration::from_secs(30);
const MCP_CLOSE_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_RESOURCE_LIMIT: usize = 400;
const MAX_RESOURCE_LIMIT: usize = 2_000;

type McpService = RunningService<RoleClient, McpHandler>;
type NotificationQueue = Arc<SyncMutex<Vec<Value>>>;

pub(super) struct McpConnection {
    pub(super) config: McpServerConfig,
    pub(super) environment_revision: u64,
    pub(super) peer: Peer<RoleClient>,
    service: Mutex<Option<McpService>>,
    protocol_version: Option<ProtocolVersion>,
    notifications: NotificationQueue,
    subscriptions: Mutex<HashMap<String, SubscriptionControl>>,
}

struct McpHandler {
    info: ClientConfig,
    notifications: NotificationQueue,
}

impl ClientHandler for McpHandler {
    fn get_info(&self) -> ClientConfig {
        self.info.clone()
    }

    fn create_elicitation(
        &self,
        _request: ElicitRequestParams,
        _context: RequestContext<RoleClient>,
    ) -> impl Future<Output = Result<ElicitResult, McpError>> + Send + '_ {
        std::future::ready(Err(McpError::new(
            ErrorCode::METHOD_NOT_FOUND,
            "standalone elicitation is not available; use an MCP MRTR input_required response so code_exec can handle it",
            None,
        )))
    }

    fn on_progress(
        &self,
        params: ProgressNotificationParam,
        _context: NotificationContext<RoleClient>,
    ) -> impl Future<Output = ()> + Send + '_ {
        push_notification(&self.notifications, "progress", &params);
        std::future::ready(())
    }

    fn on_task_status(
        &self,
        params: TaskStatusNotificationParams,
        _context: NotificationContext<RoleClient>,
    ) -> impl Future<Output = ()> + Send + '_ {
        push_notification(&self.notifications, "task_status", &params);
        std::future::ready(())
    }

    fn on_resource_updated(
        &self,
        params: ResourceUpdatedNotificationParam,
        _context: NotificationContext<RoleClient>,
    ) -> impl Future<Output = ()> + Send + '_ {
        push_notification(&self.notifications, "resource_updated", &params);
        std::future::ready(())
    }
}

fn serialize_call_response(response: CallToolResponse) -> Result<Value> {
    serde_json::to_value(ServerResult::from(response)).context("cannot serialize MCP tool result")
}

fn validate_output_schema(schema: &serde_json::Map<String, Value>, value: &Value) -> Value {
    match jsonschema::validator_for(&Value::Object(schema.clone())) {
        Ok(validator) => {
            let errors = validator
                .iter_errors(value)
                .map(|error| error.to_string())
                .collect::<Vec<_>>();
            json!({
                "status": if errors.is_empty() { "valid" } else { "invalid" },
                "errors": errors,
            })
        }
        Err(error) => json!({
            "status": "invalid_schema",
            "error": error.to_string(),
        }),
    }
}

fn push_notification(queue: &NotificationQueue, kind: &str, params: &impl Serialize) {
    let Ok(value) = serde_json::to_value(params) else {
        return;
    };
    push_notification_value(queue, json!({"kind": kind, "params": value}));
}

fn push_notification_value(queue: &NotificationQueue, value: Value) {
    queue
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push(value);
}

impl McpConnection {
    fn is_closed(&self) -> bool {
        self.peer.is_transport_closed()
    }

    async fn close(&self) {
        for (_, control) in self.subscriptions.lock().await.drain() {
            if let Some(task) = control.task {
                task.abort();
            }
        }
        if let Some(mut service) = self.service.lock().await.take() {
            let _ = tokio::time::timeout(MCP_CLOSE_TIMEOUT, service.close()).await;
        }
    }
}

pub(super) struct McpRuntime {
    pub(super) resolver: McpResolver,
    environment: PluginEnvironment,
    pub(super) connections: Mutex<HashMap<String, Arc<McpConnection>>>,
    connection_gates: SyncMutex<HashMap<String, Arc<Mutex<()>>>>,
}

impl McpRuntime {
    pub(super) fn new(store: McpConfigStore, environment: PluginEnvironment) -> Self {
        let resolver = McpResolver::new(store);
        Self::new_with_resolver(resolver, environment)
    }

    pub(super) fn new_with_resolver(resolver: McpResolver, environment: PluginEnvironment) -> Self {
        Self {
            resolver,
            environment,
            connections: Mutex::new(HashMap::new()),
            connection_gates: SyncMutex::new(HashMap::new()),
        }
    }

    fn connection_gate(&self, name: &str) -> Arc<Mutex<()>> {
        self.connection_gates
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entry(name.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    pub(super) async fn connection(&self, name: &str) -> Result<Arc<McpConnection>> {
        let gate = self.connection_gate(name);
        let _connecting = gate.lock().await;
        let (config, value_mode) = match async {
            let (config, value_mode) = self.resolver.resolve(name).await?;
            if !config.enabled {
                bail!("MCP server {name:?} is disabled");
            }
            Ok::<_, anyhow::Error>((config, value_mode))
        }
        .await
        {
            Ok(config) => config,
            Err(error) => {
                self.remove_connection(name).await;
                return Err(error);
            }
        };
        let environment_revision = match value_mode {
            McpValueMode::EnvironmentReferences => {
                self.resolver.environment_revision(&self.environment)
            }
            McpValueMode::Literal => 0,
        };
        let connection = self.connections.lock().await.get(name).cloned();
        if let Some(connection) = connection
            && connection.config == config
            && connection.environment_revision == environment_revision
            && !connection.is_closed()
        {
            return Ok(connection);
        }
        let stale = self.connections.lock().await.remove(name);
        if let Some(connection) = stale {
            connection.close().await;
        }
        match self
            .connect_with_timeout_mode(name, config.clone(), value_mode, MCP_CONNECTION_TIMEOUT)
            .await
        {
            Ok(connection) => {
                let connection = Arc::new(connection);
                self.connections
                    .lock()
                    .await
                    .insert(name.to_string(), connection.clone());
                Ok(connection)
            }
            Err(error) => Err(error),
        }
    }

    pub(super) async fn connect_with_timeout_mode(
        &self,
        name: &str,
        config: McpServerConfig,
        value_mode: McpValueMode,
        timeout: Duration,
    ) -> Result<McpConnection> {
        let result = tokio::time::timeout(timeout, self.connect(name, config, value_mode))
            .await
            .map_err(|_| {
                anyhow!("MCP server {name:?} initialization timed out after {timeout:?}")
            })?;
        if value_mode == McpValueMode::Literal {
            result.map_err(|_| {
                anyhow!(
                    "could not initialize session MCP server {name:?}; connection details are hidden because the session configuration may contain credentials"
                )
            })
        } else {
            result
        }
    }

    async fn connect(
        &self,
        name: &str,
        config: McpServerConfig,
        value_mode: McpValueMode,
    ) -> Result<McpConnection> {
        let (environment_values, environment_revision) = match value_mode {
            McpValueMode::EnvironmentReferences => self.environment.snapshot_with_revision().await,
            McpValueMode::Literal => (BTreeMap::new(), 0),
        };
        let explicit_only = self.resolver.store().is_explicit();
        let notifications = Arc::new(SyncMutex::new(Vec::new()));
        let client = McpHandler {
            info: mcp_client_info(),
            notifications: notifications.clone(),
        };
        let lifecycle = ClientLifecycleMode::Auto {
            preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            legacy_version: Some(ProtocolVersion::V_2025_11_25),
        };
        let service = match &config.transport {
            McpTransportConfig::Stdio {
                command,
                args,
                cwd,
                environment,
            } => {
                let process_environment = environment
                    .iter()
                    .map(|(target, source_or_value)| {
                        let value = match value_mode {
                            McpValueMode::EnvironmentReferences => environment_values
                                .get(source_or_value)
                                .ok_or_else(|| {
                                    anyhow!(
                                        "MCP server {name:?} requires missing Agent environment variable {source_or_value:?}"
                                    )
                                })?,
                            McpValueMode::Literal => source_or_value,
                        };
                        Ok((target.clone(), value.clone()))
                    })
                    .collect::<Result<BTreeMap<_, _>>>()?;
                let transport = self
                    .stdio_transport(
                        name,
                        command,
                        args,
                        cwd.as_deref(),
                        &process_environment,
                        explicit_only,
                    )
                    .await?;
                Box::pin(client.serve_with_lifecycle(transport, lifecycle))
                    .await
                    .with_context(|| format!("could not initialize MCP server {name:?}"))?
            }
            McpTransportConfig::StreamableHttp { url, headers } => {
                let headers =
                    self.expand_headers(name, headers, &environment_values, value_mode)?;
                let mut transport_config =
                    StreamableHttpClientTransportConfig::with_uri(url.clone())
                        .custom_headers(headers)
                        .reinit_on_expired_session(false);
                transport_config.retry_config = Arc::new(NeverRetry::default());
                if let Some(oauth) = &config.oauth {
                    let mut manager = AuthorizationManager::new(url.clone())
                        .await
                        .context("cannot initialize MCP OAuth discovery")?;
                    if explicit_only {
                        manager.set_credential_store(InMemoryCredentialStore::new());
                    } else {
                        manager.set_credential_store(super::oauth::store_for(
                            self.resolver.store(),
                            name,
                        )?);
                    }
                    if manager.initialize_from_store().await? {
                        let (client_id, _) = manager.get_credentials().await?;
                        let client_secret = match &oauth.client_secret {
                            Some(secret) => Some(match value_mode {
                                McpValueMode::EnvironmentReferences => {
                                    expand_template(secret, &environment_values)?
                                }
                                McpValueMode::Literal => secret.clone(),
                            }),
                            None => None,
                        };
                        let redirect_uri =
                            oauth.redirect_uri.clone().unwrap_or_else(|| url.clone());
                        let mut client_config = OAuthClientConfig::new(client_id, redirect_uri);
                        client_config.client_secret = client_secret;
                        client_config.scopes = oauth.scopes.clone();
                        manager.configure_client(client_config)?;
                        if !oauth.scopes.is_empty() {
                            manager.set_refresh_scopes(oauth.scopes.clone());
                        }
                    }
                    let auth_client = AuthClient::new(reqwest::Client::new(), manager);
                    let transport =
                        StreamableHttpClientTransport::with_client(auth_client, transport_config);
                    Box::pin(client.serve_with_lifecycle(transport, lifecycle))
                        .await
                        .with_context(|| {
                            format!(
                                "could not initialize OAuth MCP server {name:?}; run `uat mcp auth {name}` if authorization is required"
                            )
                        })?
                } else {
                    let transport = StreamableHttpClientTransport::from_config(transport_config);
                    Box::pin(client.serve_with_lifecycle(transport, lifecycle))
                        .await
                        .with_context(|| format!("could not initialize MCP server {name:?}"))?
                }
            }
        };
        let peer = service.peer().clone();
        let protocol_version = peer.peer_info().map(|info| info.protocol_version.clone());
        Ok(McpConnection {
            config,
            environment_revision,
            peer,
            service: Mutex::new(Some(service)),
            protocol_version,
            notifications,
            subscriptions: Mutex::new(HashMap::new()),
        })
    }

    async fn stdio_transport(
        &self,
        name: &str,
        executable: &str,
        args: &[String],
        cwd: Option<&Path>,
        environment: &BTreeMap<String, String>,
        explicit_only: bool,
    ) -> Result<ProcessTreeTransport> {
        #[cfg(unix)]
        let guard = self.resolver.store().guard.as_deref();
        #[cfg(not(unix))]
        let guard: Option<&Path> = None;
        let mut command = Command::new(guard.unwrap_or_else(|| Path::new(executable)));
        if explicit_only {
            crate::process::sanitize_command_environment(&mut command);
        }
        #[cfg(target_os = "linux")]
        if explicit_only && guard.is_none() {
            use std::os::unix::process::CommandExt;
            let parent_pid = std::process::id() as libc::pid_t;
            // SAFETY: prctl and getppid are async-signal-safe syscalls.
            unsafe {
                command.as_std_mut().pre_exec(move || {
                    if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                    if libc::getppid() != parent_pid {
                        return Err(io::Error::from_raw_os_error(libc::ESRCH));
                    }
                    Ok(())
                });
            }
        }
        command
            .current_dir(cwd.map_or_else(
                || self.project_directory(),
                |cwd| {
                    if cwd.is_absolute() {
                        cwd.to_path_buf()
                    } else {
                        self.project_directory().join(cwd)
                    }
                },
            ))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if guard.is_none() {
            command.args(args).envs(environment);
        }
        #[cfg(unix)]
        let mut control = if guard.is_some() {
            let (socket, peer) = std::os::unix::net::UnixStream::pair()?;
            socket.set_nonblocking(true)?;
            command
                .arg("--guard-mcp")
                .stderr(std::os::fd::OwnedFd::from(peer));
            Some(tokio::net::UnixStream::from_std(socket)?)
        } else {
            None
        };
        let (mut child, tree) = ProcessTree::spawn(&mut command)
            .with_context(|| format!("could not start MCP server {name:?}"))?;
        drop(command);
        #[cfg(unix)]
        if let Some(socket) = &mut control {
            use tokio::io::AsyncWriteExt;
            let payload = serde_json::to_vec(&(executable, args, environment))?;
            socket.write_u32(payload.len().try_into()?).await?;
            socket.write_all(&payload).await?;
        }
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("MCP server {name:?} stdout is unavailable"))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("MCP server {name:?} stdin is unavailable"))?;
        if let Some(mut stderr) = child.stderr.take() {
            tokio::spawn(async move {
                let _ = tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await;
            });
        }
        Ok(ProcessTreeTransport {
            inner: AsyncRwTransport::new_client(stdout, stdin),
            child,
            tree,
            #[cfg(unix)]
            control,
        })
    }

    fn project_directory(&self) -> PathBuf {
        self.resolver.project_directory()
    }

    async fn remove_connection(&self, name: &str) {
        let connection = self.connections.lock().await.remove(name);
        if let Some(connection) = connection {
            connection.close().await;
        }
    }

    pub(super) async fn shutdown(&self) {
        let connections = self
            .connections
            .lock()
            .await
            .drain()
            .map(|(_, connection)| connection)
            .collect::<Vec<_>>();
        for connection in connections {
            connection.close().await;
        }
    }

    fn expand_headers(
        &self,
        name: &str,
        templates: &BTreeMap<String, String>,
        environment: &BTreeMap<String, String>,
        value_mode: McpValueMode,
    ) -> Result<HashMap<HeaderName, HeaderValue>> {
        let mut headers = HashMap::new();
        for (header, template) in templates {
            let header_name = header
                .parse::<HeaderName>()
                .with_context(|| format!("invalid MCP server {name:?} header {header:?}"))?;
            let value = match value_mode {
                McpValueMode::EnvironmentReferences => expand_template(template, environment)
                    .with_context(|| {
                        format!("cannot resolve MCP server {name:?} header {header:?}")
                    })?,
                McpValueMode::Literal => template.clone(),
            };
            let value = HeaderValue::from_str(&value)
                .with_context(|| format!("invalid MCP server {name:?} header {header:?}"))?;
            headers.insert(header_name, value);
        }
        Ok(headers)
    }
}

pub(super) fn mcp_client_info() -> ClientConfig {
    let mut capabilities = ClientCapabilities::default();
    capabilities.extensions = Some(
        [(TASKS_EXTENSION_ID.to_string(), JsonObject::new())]
            .into_iter()
            .collect(),
    );
    let mut elicitation = rmcp::model::ElicitationCapability::new();
    elicitation.form = Some(Default::default());
    elicitation.url = Some(Default::default());
    capabilities.elicitation = Some(elicitation);
    ClientConfig::new(
        capabilities,
        Implementation::new("uat", env!("CARGO_PKG_VERSION")),
    )
    .with_protocol_version(ProtocolVersion::V_2026_07_28)
}

pub(super) fn expand_template(
    template: &str,
    environment: &BTreeMap<String, String>,
) -> Result<String> {
    let mut output = String::new();
    let mut rest = template;
    while let Some(start) = rest.find("${") {
        output.push_str(&rest[..start]);
        let variable = &rest[start + 2..];
        let end = variable
            .find('}')
            .ok_or_else(|| anyhow!("unterminated environment variable template"))?;
        let name = &variable[..end];
        if name.is_empty() {
            bail!("environment variable template name cannot be empty");
        }
        let value = environment
            .get(name)
            .ok_or_else(|| anyhow!("missing Agent environment variable {name:?}"))?;
        output.push_str(value);
        rest = &variable[end + 1..];
    }
    output.push_str(rest);
    Ok(output)
}

struct ProcessTreeTransport {
    inner: AsyncRwTransport<RoleClient, ChildStdout, ChildStdin>,
    child: Child,
    tree: ProcessTree,
    #[cfg(unix)]
    control: Option<tokio::net::UnixStream>,
}

impl Transport<RoleClient> for ProcessTreeTransport {
    type Error = io::Error;

    fn send(
        &mut self,
        item: TxJsonRpcMessage<RoleClient>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        self.inner.send(item)
    }

    async fn receive(&mut self) -> Option<RxJsonRpcMessage<RoleClient>> {
        self.inner.receive().await
    }

    async fn close(&mut self) -> Result<(), Self::Error> {
        self.inner.close().await?;
        #[cfg(unix)]
        if let Some(socket) = &mut self.control {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let _ = tokio::time::timeout(Duration::from_secs(1), async {
                socket.write_u8(1).await?;
                socket.read_u8().await
            })
            .await;
        }
        self.tree.terminate_and_wait(&mut self.child).await?;
        Ok(())
    }
}

impl McpRuntime {
    pub(super) async fn call_tool_value(
        self: Arc<Self>,
        identity: &str,
        name: String,
        arguments: JsonObject,
        input_responses: Option<InputResponses>,
        request_state: Option<String>,
    ) -> Result<Value> {
        let connection = self.connection(identity).await?;
        let mut params = CallToolRequestParams::new(name.clone()).with_arguments(arguments);
        if let Some(input_responses) = input_responses {
            params = params.with_input_responses(input_responses);
        }
        if let Some(request_state) = request_state {
            params = params.with_request_state(request_state);
        }
        let result = connection.peer.call_tool_once(params).await?;
        let mut value = serialize_call_response(result)?;
        if value.get("structuredContent").is_some()
            && let Ok(tools) = connection.peer.list_all_tools().await
            && let Some(schema) = tools
                .iter()
                .find(|tool| tool.name == name)
                .and_then(|tool| tool.output_schema.clone())
        {
            value["outputSchemaValidation"] =
                validate_output_schema(&schema, &value["structuredContent"]);
        }
        Ok(value)
    }

    pub(super) async fn read_resource_value(
        &self,
        identity: &str,
        uri: String,
        input_responses: Option<InputResponses>,
        request_state: Option<String>,
    ) -> Result<Value> {
        let connection = self.connection(identity).await?;
        let mut params = ReadResourceRequestParams::new(uri);
        if let Some(input_responses) = input_responses {
            params = params.with_input_responses(input_responses);
        }
        if let Some(request_state) = request_state {
            params = params.with_request_state(request_state);
        }
        let result = connection.peer.read_resource_once(params).await?;
        serde_json::to_value(ServerResult::from(result))
            .context("cannot serialize MCP resource result")
    }

    pub(super) async fn resource_read_value(
        &self,
        identity: &str,
        uri: String,
        offset: Option<usize>,
        limit: Option<usize>,
        raw: bool,
    ) -> Result<Value> {
        if raw {
            let result = self
                .read_resource_value(identity, uri.clone(), None, None)
                .await?;
            return Ok(json!({
                "untrusted": true,
                "server": identity,
                "uri": uri,
                "result": result,
            }));
        }
        let connection = self.connection(identity).await?;
        let response = connection
            .peer
            .read_resource_once(ReadResourceRequestParams::new(uri.clone()))
            .await?;
        match response {
            ReadResourceResponse::Complete(result) => {
                let mut parts = Vec::new();
                for content in result.contents {
                    match content {
                        ResourceContents::TextResourceContents {
                            uri,
                            mime_type,
                            text,
                            ..
                        } => {
                            let (text, truncated, next_offset) =
                                resource_text_page(&text, offset, limit);
                            parts.push(json!({
                                "type": "text",
                                "uri": uri,
                                "mimeType": mime_type,
                                "text": text,
                                "bytes": text.len(),
                                "truncated": truncated,
                                "nextOffset": next_offset,
                            }));
                        }
                        ResourceContents::BlobResourceContents {
                            uri,
                            mime_type,
                            blob,
                            ..
                        } => {
                            let data = BASE64
                                .decode(blob)
                                .with_context(|| format!("invalid base64 MCP resource {uri}"))?;
                            if ImageKind::detect(&data).is_some() {
                                let prepared = prepare_image(&data, mime_type.as_deref())
                                    .with_context(|| format!("cannot read image {uri}"))?;
                                parts.push(json!({
                                    "type": "image",
                                    "uri": uri,
                                    "mimeType": prepared.image.mime_type,
                                    "data": prepared.image.data,
                                    "bytes": prepared.bytes,
                                    "note": image_note(&uri, &prepared),
                                    "hint": "Save with write_binary(path, data), then read the file to view it.",
                                }));
                            } else {
                                parts.push(json!({
                                    "type": "binary",
                                    "uri": uri,
                                    "mimeType": mime_type,
                                    "data": BASE64.encode(&data),
                                    "bytes": data.len(),
                                    "hint": "Save with write_binary(path, data).",
                                }));
                            }
                        }
                        _ => bail!("unsupported MCP resource content"),
                    }
                }
                if parts.len() == 1 {
                    let mut value = parts.remove(0);
                    value["untrusted"] = json!(true);
                    value["server"] = json!(identity);
                    Ok(value)
                } else {
                    Ok(json!({
                        "untrusted": true,
                        "server": identity,
                        "uri": uri,
                        "parts": parts,
                    }))
                }
            }
            ReadResourceResponse::InputRequired(result) => Ok(json!({
                "untrusted": true,
                "server": identity,
                "uri": uri,
                "resultType": "input_required",
                "requestState": result.request_state,
                "inputRequests": result.input_requests,
            })),
            _ => bail!("unexpected MCP resource response"),
        }
    }

    pub(super) async fn expand_resource_links(
        &self,
        identity: &str,
        value: Value,
    ) -> Result<Value> {
        self.expand_resource_value(identity, value, 0).await
    }

    fn expand_resource_value<'a>(
        &'a self,
        identity: &'a str,
        value: Value,
        depth: usize,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<Value>> + Send + 'a>> {
        Box::pin(async move {
            if depth > 1 {
                return Ok(value);
            }
            match value {
                Value::Object(mut map) => {
                    if map.get("type").and_then(Value::as_str) == Some("resource_link") {
                        let Some(uri) = map.get("uri").and_then(Value::as_str).map(str::to_string)
                        else {
                            return Ok(Value::Object(map));
                        };
                        let link = Value::Object(map.clone());
                        return match self
                            .resource_read_value(identity, uri, None, None, false)
                            .await
                        {
                            Ok(read) => Ok(json!({
                                "type": "resource",
                                "resource": read,
                                "link": link,
                            })),
                            Err(error) => {
                                map.insert("error".to_string(), json!(format!("{error:#}")));
                                Ok(Value::Object(map))
                            }
                        };
                    }
                    for value in map.values_mut() {
                        let current = std::mem::take(value);
                        *value = self
                            .expand_resource_value(identity, current, depth + 1)
                            .await?;
                    }
                    Ok(Value::Object(map))
                }
                Value::Array(values) => {
                    let mut expanded = Vec::with_capacity(values.len());
                    for value in values {
                        expanded.push(
                            self.expand_resource_value(identity, value, depth + 1)
                                .await?,
                        );
                    }
                    Ok(Value::Array(expanded))
                }
                other => Ok(other),
            }
        })
    }

    pub(super) async fn get_prompt_value(
        &self,
        identity: &str,
        prompt: String,
        arguments: serde_json::Map<String, Value>,
        input_responses: Option<InputResponses>,
        request_state: Option<String>,
    ) -> Result<Value> {
        let connection = self.connection(identity).await?;
        let mut params = GetPromptRequestParams::new(prompt).with_arguments(arguments);
        if let Some(input_responses) = input_responses {
            params = params.with_input_responses(input_responses);
        }
        if let Some(request_state) = request_state {
            params = params.with_request_state(request_state);
        }
        let result = connection.peer.get_prompt_once(params).await?;
        serde_json::to_value(ServerResult::from(result))
            .context("cannot serialize MCP prompt result")
    }

    pub(super) async fn task_get_value(&self, identity: &str, task_id: String) -> Result<Value> {
        let connection = self.connection(identity).await?;
        let result = connection
            .peer
            .get_task(GetTaskParams::new(task_id))
            .await?;
        serde_json::to_value(result).context("cannot serialize MCP task")
    }

    pub(super) async fn task_update_value(
        &self,
        identity: &str,
        task_id: String,
        input_responses: InputResponses,
    ) -> Result<Value> {
        let connection = self.connection(identity).await?;
        connection
            .peer
            .update_task(UpdateTaskParams::new(task_id, input_responses))
            .await?;
        Ok(json!({"accepted": true}))
    }

    pub(super) async fn task_cancel_value(&self, identity: &str, task_id: String) -> Result<Value> {
        let connection = self.connection(identity).await?;
        connection
            .peer
            .cancel_task(CancelTaskParams::new(task_id))
            .await?;
        Ok(json!({"accepted": true}))
    }

    pub(super) async fn resource_templates_value(&self, identity: &str) -> Result<Value> {
        let connection = self.connection(identity).await?;
        let templates = connection.peer.list_all_resource_templates().await?;
        serde_json::to_value(templates).context("cannot serialize MCP resource templates")
    }

    pub(super) async fn complete_value(
        &self,
        identity: &str,
        reference: Reference,
        argument_name: String,
        argument_value: String,
    ) -> Result<Value> {
        let connection = self.connection(identity).await?;
        let result = connection
            .peer
            .complete(CompleteRequestParams::new(
                reference,
                rmcp::model::ArgumentInfo::new(argument_name, argument_value),
            ))
            .await?;
        serde_json::to_value(result).context("cannot serialize MCP completion result")
    }

    #[allow(deprecated)]
    pub(super) async fn subscribe(&self, identity: &str, uri: String) -> Result<Value> {
        let connection = self.connection(identity).await?;
        let modern = connection
            .protocol_version
            .as_ref()
            .is_some_and(|version| version >= &ProtocolVersion::V_2026_07_28);
        if modern {
            let filter = SubscriptionFilter::builder()
                .resource_subscription(uri.clone())
                .build();
            let mut subscription = connection.peer.listen(filter).await?;
            let queue = connection.notifications.clone();
            let task = tokio::spawn(async move {
                loop {
                    match subscription.next().await {
                        Ok(Some(notification)) => {
                            push_notification(&queue, "resource_updated", &notification);
                        }
                        Ok(None) => {
                            push_notification_value(
                                &queue,
                                json!({"kind": "subscription_end", "end": format!("{:?}", subscription.end())}),
                            );
                            break;
                        }
                        Err(error) => {
                            push_notification_value(
                                &queue,
                                json!({"kind": "subscription_error", "error": error.to_string()}),
                            );
                            break;
                        }
                    }
                }
            });
            connection.subscriptions.lock().await.insert(
                uri,
                SubscriptionControl {
                    modern: true,
                    task: Some(task),
                },
            );
        } else {
            connection
                .peer
                .subscribe(rmcp::model::SubscribeRequestParams::new(uri.clone()))
                .await?;
            connection.subscriptions.lock().await.insert(
                uri,
                SubscriptionControl {
                    modern: false,
                    task: None,
                },
            );
        }
        Ok(json!({"subscribed": true}))
    }

    #[allow(deprecated)]
    pub(super) async fn unsubscribe(&self, identity: &str, uri: String) -> Result<Value> {
        let connection = self.connection(identity).await?;
        if let Some(control) = connection.subscriptions.lock().await.remove(&uri) {
            if let Some(task) = control.task {
                task.abort();
            }
            if !control.modern {
                connection
                    .peer
                    .unsubscribe(rmcp::model::UnsubscribeRequestParams::new(uri))
                    .await?;
            }
        }
        Ok(json!({"subscribed": false}))
    }

    pub(super) async fn drain_notifications(&self, identity: &str) -> Result<Value> {
        let connection = self.connection(identity).await?;
        let notifications = std::mem::take(
            &mut *connection
                .notifications
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        );
        Ok(json!({"untrusted": true, "notifications": notifications}))
    }

    pub(super) async fn describe_server(&self, identity: &str) -> Result<Value> {
        let connection = self.connection(identity).await?;
        Ok(json!({
            "untrusted": true,
            "server": identity,
            "protocolVersion": connection.protocol_version,
            "info": connection.peer.peer_info(),
            "capabilities": connection.peer.peer_info().map(|info| info.capabilities.clone()),
        }))
    }
}

struct SubscriptionControl {
    modern: bool,
    task: Option<tokio::task::JoinHandle<()>>,
}

fn resource_text_page(
    text: &str,
    offset: Option<usize>,
    limit: Option<usize>,
) -> (String, bool, Option<usize>) {
    let lines = text.lines().collect::<Vec<_>>();
    let total = lines.len();
    let offset = offset.unwrap_or(1).max(1);
    let limit = limit
        .unwrap_or(DEFAULT_RESOURCE_LIMIT)
        .clamp(1, MAX_RESOURCE_LIMIT);
    let start = offset.saturating_sub(1).min(total);
    let end = start.saturating_add(limit).min(total);
    let mut output = lines[start..end].join("\n");
    let truncated = end < total;
    if truncated {
        output.push_str(&format!(
            "\n\n[truncated; continue with offset {}]",
            end + 1
        ));
    }
    (output, truncated, truncated.then_some(end + 1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::model::{
        CallToolResult, ContentBlock, CreateTaskResult, InputRequiredResult, Task, TaskStatus,
    };

    #[test]
    fn client_advertises_tasks_and_elicitation() {
        let info = mcp_client_info();
        assert!(info.capabilities.supports_tasks());
        assert!(info.capabilities.elicitation.is_some());
    }

    #[test]
    fn raw_call_responses_preserve_complete_input_required_and_task_shapes() {
        let complete =
            serialize_call_response(CallToolResponse::Complete(CallToolResult::success(vec![
                ContentBlock::text("done"),
            ])))
            .unwrap();
        assert_eq!(complete["content"][0]["text"], "done");

        let input = serialize_call_response(CallToolResponse::InputRequired(
            InputRequiredResult::from_request_state("opaque-state"),
        ))
        .unwrap();
        assert_eq!(input["resultType"], "input_required");
        assert_eq!(input["requestState"], "opaque-state");

        let task = Task::new(
            "task-1",
            TaskStatus::Working,
            "2026-12-01T00:00:00Z",
            "2026-12-01T00:00:00Z",
        );
        let task =
            serialize_call_response(CallToolResponse::Task(CreateTaskResult::new(task))).unwrap();
        assert_eq!(task["resultType"], "task");
        assert_eq!(task["taskId"], "task-1");
    }

    #[test]
    fn output_schema_validation_reports_errors_without_changing_data() {
        let schema = serde_json::from_value(json!({
            "type": "object",
            "properties": {"count": {"type": "integer"}},
            "required": ["count"]
        }))
        .unwrap();
        assert_eq!(
            validate_output_schema(&schema, &json!({"count": 2}))["status"],
            "valid"
        );
        let invalid = validate_output_schema(&schema, &json!({"count": "two"}));
        assert_eq!(invalid["status"], "invalid");
        assert!(!invalid["errors"].as_array().unwrap().is_empty());
    }
}
