//! Minimal HTTP ingress for the simple mode. A request either submits a
//! prompt and waits for its reply or injects a Steer message into an active
//! session. The session, context, and queue are the ordinary runtime ones;
//! this module only adapts text to `AgentHandle`.

use crate::agent::{AgentHandle, AgentHost, AgentPrompt, AgentStatus, PromptContent, SubmitKind};
use crate::auth::{Auth, AuthError, Scope};
use crate::builtins::mcp::McpConfigStore;
use crate::catalog::ThinkingLevel;
use crate::config::{Config, ConfigScope};
use crate::execute;
use crate::remote::store::{
    AllocatedExecutorCommand, AllocatorCommandRecord, ControlPlane, SessionBindingRecord,
};
use crate::session::{Session, SessionEvent, SessionUpdate};
use anyhow::{Context, Result, bail};
use axum::extract::rejection::JsonRejection;
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header::IF_MATCH};
use axum::response::sse::{Event as SseEvent, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post, put};
use axum::{Json, Router};
use futures_util::stream;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::convert::Infallible;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, broadcast};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const MAX_HTTP_BODY_BYTES: usize = 32 * 1024 * 1024;

#[derive(Clone)]
struct AppState {
    host: AgentHost,
    config: Arc<Config>,
    sessions: Arc<Mutex<HashMap<String, AgentHandle>>>,
    config_revision: Arc<Mutex<u64>>,
    auth: Arc<Auth>,
    public_url: Option<String>,
}

struct ApiError(StatusCode, String);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, self.1).into_response()
    }
}

type ApiResult<T> = std::result::Result<T, ApiError>;

fn api_error(error: anyhow::Error) -> ApiError {
    ApiError(StatusCode::INTERNAL_SERVER_ERROR, format!("{error:#}"))
}

fn config_write_error(error: anyhow::Error) -> ApiError {
    if error
        .chain()
        .any(|cause| cause.downcast_ref::<std::io::Error>().is_some())
    {
        api_error(error)
    } else {
        ApiError(StatusCode::BAD_REQUEST, format!("{error:#}"))
    }
}

fn bad_request(message: impl Into<String>) -> ApiError {
    ApiError(StatusCode::BAD_REQUEST, message.into())
}

impl From<AuthError> for ApiError {
    fn from(error: AuthError) -> Self {
        Self(error.status, error.message)
    }
}

fn parse_public_url(value: &str) -> Result<String> {
    let url = reqwest::Url::parse(value).context("invalid public URL")?;
    if !matches!(url.scheme(), "http" | "https") {
        bail!("public URL must use http or https");
    }
    if !url.username().is_empty() || url.password().is_some() {
        bail!("public URL must not include credentials");
    }
    if url.path() != "/" {
        bail!("public URL must not include a path");
    }
    if url.query().is_some() || url.fragment().is_some() {
        bail!("public URL must not include a query or fragment");
    }
    if url.host_str().is_none() {
        bail!("public URL must include a host");
    }
    Ok(url.origin().ascii_serialization())
}

pub async fn serve(
    host: AgentHost,
    config: Config,
    listen: &str,
    public_url: Option<&str>,
) -> Result<()> {
    let admin_token = std::env::var("UAT_HTTP_TOKEN")
        .ok()
        .filter(|token| !token.is_empty());
    let control = host.control();
    let auth = Arc::new(Auth::new(control.connection(), admin_token).await?);
    let token_configured = auth.enabled();
    let public_url = public_url.map(parse_public_url).transpose()?;
    let remote = crate::remote::http::RemoteHttpState {
        control,
        auth: auth.clone(),
    };
    let state = AppState {
        host,
        config: Arc::new(config),
        sessions: Arc::new(Mutex::new(HashMap::new())),
        config_revision: Arc::new(Mutex::new(0)),
        auth,
        public_url,
    };
    let app = app(state).merge(crate::remote::http::router(remote));
    let listener = tokio::net::TcpListener::bind(listen)
        .await
        .with_context(|| format!("cannot bind {listen}"))?;
    let address = listener
        .local_addr()
        .context("cannot read server address")?;
    if !address.ip().is_loopback() && !token_configured {
        bail!("refusing to serve on non-loopback address {address} without UAT_HTTP_TOKEN");
    }
    eprintln!("uat serve listening on http://{address}");
    axum::serve(listener, app)
        .await
        .context("HTTP server failed")?;
    Ok(())
}

fn app(state: AppState) -> Router {
    let auth = state.auth.clone();
    Router::new()
        .route("/v1/health", get(health))
        .route("/v1/sessions", get(list_sessions).post(create_session))
        .route("/v1/sessions/{id}", get(session_detail))
        .route(
            "/v1/sessions/{id}/archived",
            put(archive_session).delete(unarchive_session),
        )
        .route("/v1/sessions/{id}/events", get(session_events))
        .route("/v1/sessions/{id}/events/stream", get(session_event_stream))
        .route("/v1/sessions/{id}/cancel", post(cancel))
        .route("/v1/messages", post(messages))
        .route("/v1/config", get(config_detail))
        .route("/v1/config/settings", patch(config_patch_settings))
        .route("/v1/config/model", put(config_set_model))
        .route(
            "/v1/config/credentials/{provider}",
            put(config_set_credential).delete(config_delete_credential),
        )
        .route(
            "/v1/config/environment/{name}",
            put(config_set_environment).delete(config_delete_environment),
        )
        .route(
            "/v1/config/mcp/{server}",
            put(config_set_mcp_server).delete(config_delete_mcp_server),
        )
        .route("/v1/config/reload", post(config_reload))
        .layer(DefaultBodyLimit::max(MAX_HTTP_BODY_BYTES))
        .with_state(state)
        .merge(crate::auth::router(auth))
}

async fn health(State(state): State<AppState>, headers: HeaderMap) -> ApiResult<&'static str> {
    state.auth.require_any(&headers).await?;
    Ok("ok")
}

#[derive(Serialize)]
struct SessionEntry {
    session: String,
    status: &'static str,
    archived: bool,
}

async fn list_sessions(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> ApiResult<Json<Vec<SessionEntry>>> {
    state.auth.require(&headers, Scope::SessionsRead).await?;
    let handles = state
        .sessions
        .lock()
        .await
        .iter()
        .map(|(id, handle)| (id.clone(), handle.clone()))
        .collect::<Vec<_>>();
    let mut entries = Vec::with_capacity(handles.len());
    for (session, handle) in handles {
        let status = match handle.status().await {
            AgentStatus::Idle => "idle",
            AgentStatus::Running => "running",
            AgentStatus::Closed => "closed",
        };
        let archived = handle.is_archived().await;
        entries.push(SessionEntry {
            session,
            status,
            archived,
        });
    }
    Ok(Json(entries))
}

#[derive(Serialize)]
struct SessionExecutor {
    id: String,
    cwd: Option<String>,
    state: String,
    error: Option<String>,
}

fn session_executor(binding: SessionBindingRecord) -> SessionExecutor {
    SessionExecutor {
        id: binding.executor_id,
        cwd: binding.cwd,
        state: binding.state,
        error: binding.error,
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateSessionRequest {
    allocator: Option<String>,
}

#[derive(Serialize)]
struct CreateSessionResponse {
    session: String,
    status: &'static str,
    executor: Option<SessionExecutor>,
}

async fn create_session(
    State(state): State<AppState>,
    headers: HeaderMap,
    payload: Result<Json<CreateSessionRequest>, JsonRejection>,
) -> ApiResult<Response> {
    let principal = state.auth.require(&headers, Scope::SessionsWrite).await?;
    let Json(request) = payload.map_err(|rejection| bad_request(rejection.body_text()))?;
    if request.allocator.is_some() {
        state
            .auth
            .require_principal(&principal, Scope::SessionsAllocate)?;
    }
    let initial = state.config.manager.current().await;
    let spec = execute::simple_spec(
        &initial.provider,
        &initial.model,
        initial.thinking,
        &state.config.cwd,
        true,
    );

    let mut executor = None;
    let session_id = if let Some(allocator_id) = request.allocator {
        let control = state.host.control();
        control
            .allocator(&allocator_id)
            .await
            .map_err(api_error)?
            .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, "unknown allocator".to_string()))?;
        if !control.hub.allocator_online(&allocator_id).await {
            return Err(ApiError(
                StatusCode::CONFLICT,
                "allocator is offline".to_string(),
            ));
        }
        let control_url = state.public_url.clone().ok_or_else(|| {
            ApiError(
                StatusCode::SERVICE_UNAVAILABLE,
                "allocator sessions require uat serve --public-url or UAT_PUBLIC_URL".to_string(),
            )
        })?;
        let session_id = Uuid::now_v7().simple().to_string();
        let handle = state
            .host
            .create_root_session(Some(&session_id), spec)
            .await
            .map_err(api_error)?;
        let command_id = Uuid::now_v7().simple().to_string();
        let executor_id = Uuid::now_v7().simple().to_string();
        let token_hash = control.executor_token_hash(&command_id, &executor_id);
        let payload = json!({
            "session": { "id": session_id },
            "executor": { "id": executor_id, "control_url": control_url }
        });
        let (command, _) = match control
            .create_allocated_executor_command(AllocatedExecutorCommand {
                allocator_id: &allocator_id,
                command_id: &command_id,
                executor_id: &executor_id,
                session_id: &session_id,
                idempotency_key: &session_id,
                payload,
                token_hash: &token_hash,
                capabilities: vec![
                    "read".to_string(),
                    "write".to_string(),
                    "edit".to_string(),
                    "bash".to_string(),
                    "grep".to_string(),
                    #[cfg(feature = "retrieval")]
                    "semantic_search".to_string(),
                    "apply_patch".to_string(),
                ],
            })
            .await
        {
            Ok(command) => command,
            Err(error) => {
                handle.close().await;
                return Err(api_error(error));
            }
        };
        state
            .sessions
            .lock()
            .await
            .insert(session_id.clone(), handle);

        let command =
            wait_for_allocation(&control, &allocator_id, &session_id, &command.id).await?;
        if command.state != "succeeded" {
            return Err(ApiError(
                StatusCode::BAD_GATEWAY,
                format!(
                    "allocation failed for session {session_id}: {}",
                    command
                        .error
                        .unwrap_or_else(|| "allocator returned no error".to_string())
                ),
            ));
        }
        let binding = control
            .binding_for_session(&session_id)
            .await
            .map_err(api_error)?
            .ok_or_else(|| {
                ApiError(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "allocation finished without a session binding".to_string(),
                )
            })?;
        executor = Some(session_executor(binding));
        session_id
    } else {
        let handle = state
            .host
            .create_root_session(None, spec)
            .await
            .map_err(api_error)?;
        let session_id = handle.session_id().to_string();
        state
            .sessions
            .lock()
            .await
            .insert(session_id.clone(), handle);
        session_id
    };

    Ok((
        StatusCode::CREATED,
        Json(CreateSessionResponse {
            session: session_id,
            status: "idle",
            executor,
        }),
    )
        .into_response())
}

async fn wait_for_allocation(
    control: &ControlPlane,
    allocator_id: &str,
    session_id: &str,
    command_id: &str,
) -> ApiResult<AllocatorCommandRecord> {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let command = control
            .command_for_allocator(allocator_id, command_id)
            .await
            .map_err(api_error)?
            .ok_or_else(|| {
                ApiError(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "allocator command disappeared".to_string(),
                )
            })?;
        if matches!(command.state.as_str(), "succeeded" | "failed") {
            return Ok(command);
        }
        if Instant::now() >= deadline {
            let _ = control
                .fail_binding(session_id, "allocator allocation timed out")
                .await;
            return Err(ApiError(
                StatusCode::GATEWAY_TIMEOUT,
                format!("allocation timed out for session {session_id}"),
            ));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[derive(Serialize)]
struct SessionDetail {
    session: String,
    status: &'static str,
    archived: bool,
    answer: Option<String>,
    executor: Option<SessionExecutor>,
}

async fn session_detail(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<Json<SessionDetail>> {
    state.auth.require(&headers, Scope::SessionsRead).await?;
    let handle = resolve_session(&state, Some(&id)).await?;
    Ok(Json(
        session_detail_value(&handle, &state.host.control()).await?,
    ))
}

async fn session_detail_value(
    handle: &AgentHandle,
    control: &ControlPlane,
) -> ApiResult<SessionDetail> {
    let status = match handle.status().await {
        AgentStatus::Idle => "idle",
        AgentStatus::Running => "running",
        AgentStatus::Closed => "closed",
    };
    let archived = handle.is_archived().await;
    let answer = handle.result().await;
    let executor = control
        .binding_for_session(handle.session_id())
        .await
        .map_err(api_error)?
        .map(session_executor);
    Ok(SessionDetail {
        session: handle.session_id().to_string(),
        status,
        archived,
        answer,
        executor,
    })
}

async fn archive_session(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<Json<SessionDetail>> {
    set_session_archived(state, headers, id, true).await
}

async fn unarchive_session(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<Json<SessionDetail>> {
    set_session_archived(state, headers, id, false).await
}

async fn set_session_archived(
    state: AppState,
    headers: HeaderMap,
    id: String,
    archived: bool,
) -> ApiResult<Json<SessionDetail>> {
    state.auth.require(&headers, Scope::SessionsWrite).await?;
    let handle = resolve_session_with_resume(&state, Some(&id), false).await?;
    handle.set_archived(archived).await.map_err(|error| {
        if error.to_string().contains("running session") {
            ApiError(
                StatusCode::CONFLICT,
                "cannot archive a running session; cancel or wait for the turn to finish"
                    .to_string(),
            )
        } else {
            api_error(error)
        }
    })?;
    Ok(Json(
        session_detail_value(&handle, &state.host.control()).await?,
    ))
}

#[derive(Deserialize)]
struct EventQuery {
    after: Option<u64>,
    limit: Option<usize>,
}

#[derive(Serialize)]
struct EventPage {
    session: String,
    events: Vec<SessionEvent>,
    next_after: Option<u64>,
    has_more: bool,
}

async fn session_events(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<EventQuery>,
) -> ApiResult<Json<EventPage>> {
    state.auth.require(&headers, Scope::SessionsRead).await?;
    let limit = query.limit.unwrap_or(512);
    if limit == 0 || limit > 5_000 {
        return Err(bad_request("event limit must be between 1 and 5000"));
    }
    let handle = resolve_session(&state, Some(&id)).await?;
    let session = handle.services().runtime.session();
    let mut events = match query.after {
        Some(after) => session.events_since(after).await,
        None => session.snapshot().await,
    }
    .map_err(api_error)?;
    let has_more = events.len() > limit;
    events.truncate(limit);
    let next_after = has_more
        .then(|| events.last().map(|event| event.sequence))
        .flatten();
    Ok(Json(EventPage {
        session: handle.session_id().to_string(),
        events,
        next_after,
        has_more,
    }))
}

struct EventStreamState {
    pending: VecDeque<SessionEvent>,
    snapshot_through: Option<u64>,
    updates: broadcast::Receiver<SessionUpdate>,
}

fn sse_update(update: SessionUpdate) -> SseEvent {
    SseEvent::default()
        .json_data(update)
        .unwrap_or_else(|error| SseEvent::default().event("error").data(error.to_string()))
}

async fn session_event_stream(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<Sse<impl futures_util::Stream<Item = Result<SseEvent, Infallible>>>> {
    state.auth.require(&headers, Scope::SessionsRead).await?;
    let handle = resolve_session(&state, Some(&id)).await?;
    let session = handle.services().runtime.session().clone();
    let updates = session.subscribe();
    let pending: VecDeque<SessionEvent> = session.snapshot().await.map_err(api_error)?.into();
    let snapshot_through = pending.back().map(|event| event.sequence);
    let stream = stream::unfold(
        EventStreamState {
            pending,
            snapshot_through,
            updates,
        },
        |mut state| async move {
            loop {
                if let Some(event) = state.pending.pop_front() {
                    return Some((Ok(sse_update(SessionUpdate::Persisted(event))), state));
                }
                match state.updates.recv().await {
                    Ok(SessionUpdate::Persisted(event))
                        if state
                            .snapshot_through
                            .is_some_and(|through| event.sequence <= through) =>
                    {
                        continue;
                    }
                    Ok(update) => return Some((Ok(sse_update(update)), state)),
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        let event = SseEvent::default()
                            .event("lagged")
                            .data(format!("{{\"lagged\":{skipped}}}"));
                        return Some((Ok(event), state));
                    }
                    Err(broadcast::error::RecvError::Closed) => return None,
                }
            }
        },
    );
    Ok(Sse::new(stream))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MessageRequest {
    session: Option<String>,
    #[serde(default)]
    text: String,
    content: Option<Vec<PromptContent>>,
    mode: Option<String>,
    wait: Option<bool>,
}

impl MessageRequest {
    fn prompt(&self) -> Result<AgentPrompt> {
        match &self.content {
            Some(content) => {
                if !self.text.trim().is_empty() {
                    bail!("send either text or content, not both");
                }
                Ok(AgentPrompt::from_content(content.clone()))
            }
            None if self.text.trim().is_empty() => bail!("text or content cannot be empty"),
            None => Ok(AgentPrompt::text(self.text.trim())),
        }
    }
}

#[derive(Serialize)]
struct MessageResponse {
    session: String,
    accepted: bool,
    answer: Option<String>,
    events: Vec<SessionEvent>,
}

async fn messages(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<MessageRequest>,
) -> ApiResult<Json<MessageResponse>> {
    state.auth.require(&headers, Scope::SessionsWrite).await?;
    let prompt = request
        .prompt()
        .map_err(|error| bad_request(format!("{error:#}")))?;
    prompt
        .validate()
        .map_err(|error| bad_request(format!("{error:#}")))?;
    let handle = resolve_session(&state, request.session.as_deref()).await?;
    if handle.is_archived().await {
        return Err(ApiError(
            StatusCode::CONFLICT,
            "session is archived; unarchive it before sending a message".to_string(),
        ));
    }
    let session = handle.session_id().to_string();
    if let Some(binding) = state
        .host
        .control()
        .binding_for_session(&session)
        .await
        .map_err(api_error)?
    {
        let online = binding.state == "online"
            && state
                .host
                .control()
                .hub
                .executor_online(&binding.executor_id)
                .await;
        if !online {
            return Err(ApiError(
                StatusCode::CONFLICT,
                "session executor is not online; wait for it to connect".to_string(),
            ));
        }
    }
    match request.mode.as_deref().unwrap_or("prompt") {
        "steer" => {
            handle
                .submit_prompt(prompt, SubmitKind::Steer)
                .await
                .map_err(api_error)?;
            Ok(Json(MessageResponse {
                session,
                accepted: true,
                answer: None,
                events: Vec::new(),
            }))
        }
        "prompt" => {
            if request.wait.unwrap_or(true) {
                let runtime = handle.services().runtime.clone();
                let after = runtime
                    .session()
                    .latest_sequence()
                    .await
                    .map_err(api_error)?
                    .unwrap_or(0);
                let updates = runtime.session().subscribe();
                let answer = execute::run_turn_prompt(
                    &runtime,
                    prompt,
                    updates,
                    |_| {},
                    CancellationToken::new(),
                )
                .await
                .map_err(api_error)?;
                let events = runtime
                    .session()
                    .events_since(after)
                    .await
                    .map_err(api_error)?;
                Ok(Json(MessageResponse {
                    session,
                    accepted: true,
                    answer,
                    events,
                }))
            } else {
                handle
                    .submit_prompt(prompt, SubmitKind::Prompt)
                    .await
                    .map_err(api_error)?;
                Ok(Json(MessageResponse {
                    session,
                    accepted: true,
                    answer: None,
                    events: Vec::new(),
                }))
            }
        }
        other => Err(bad_request(format!(
            "mode must be prompt or steer; got {other:?}"
        ))),
    }
}

async fn cancel(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<Json<MessageResponse>> {
    state.auth.require(&headers, Scope::SessionsWrite).await?;
    let handle = state
        .sessions
        .lock()
        .await
        .get(&id)
        .cloned()
        .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, format!("unknown session: {id}")))?;
    let cancelled = handle.cancel().await;
    Ok(Json(MessageResponse {
        session: id,
        accepted: cancelled,
        answer: None,
        events: Vec::new(),
    }))
}

#[derive(Serialize)]
struct CredentialEntry {
    provider: String,
    kind: String,
}

#[derive(Serialize)]
struct ConfigDetail {
    revision: u64,
    project: String,
    active: Value,
    settings: Value,
    credentials: Vec<CredentialEntry>,
    environment: Value,
    mcp: Value,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum ConfigAppliesTo {
    #[serde(rename = "new_sessions")]
    Sessions,
    #[serde(rename = "new_connections")]
    Connections,
    #[serde(rename = "new_sessions_and_connections")]
    SessionsAndConnections,
}

#[derive(Serialize)]
struct ConfigMutationResponse {
    revision: u64,
    applies_to: ConfigAppliesTo,
    changed: Vec<String>,
}

#[derive(Deserialize)]
struct SettingsPatchRequest {
    scope: ConfigScope,
    patch: Value,
}

#[derive(Deserialize)]
struct ModelRequest {
    scope: ConfigScope,
    provider: String,
    model: String,
    thinking: Option<ThinkingLevel>,
}

#[derive(Deserialize)]
struct CredentialRequest {
    #[serde(rename = "apiKey")]
    api_key: String,
    metadata: Option<BTreeMap<String, Value>>,
}

#[derive(Deserialize)]
struct EnvironmentRequest {
    value: String,
}

#[derive(Deserialize)]
struct McpScopeQuery {
    scope: ConfigScope,
}

fn check_config_revision(revision: u64, headers: &HeaderMap) -> ApiResult<()> {
    let Some(value) = headers.get(IF_MATCH) else {
        return Ok(());
    };
    let value = value
        .to_str()
        .map_err(|_| {
            ApiError(
                StatusCode::BAD_REQUEST,
                "invalid If-Match header".to_string(),
            )
        })?
        .trim();
    let value = value
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
        .unwrap_or(value);
    if value.parse::<u64>().ok() != Some(revision) {
        return Err(ApiError(
            StatusCode::PRECONDITION_FAILED,
            format!("configuration revision changed; expected {revision}"),
        ));
    }
    Ok(())
}

fn changed_settings_keys(patch: &Value) -> Vec<String> {
    patch
        .as_object()
        .map(|keys| keys.keys().cloned().collect())
        .unwrap_or_default()
}

fn redacted_mcp_document(document: &Value) -> Value {
    let mut servers = serde_json::Map::new();
    if let Some(configured) = document.get("servers").and_then(Value::as_object) {
        for (name, server) in configured {
            let Some(server) = server.as_object() else {
                servers.insert(name.clone(), json!("[invalid]"));
                continue;
            };
            let mut summary = serde_json::Map::new();
            for key in ["description", "enabled", "transport", "command", "cwd"] {
                if let Some(value) = server.get(key) {
                    summary.insert(key.to_string(), value.clone());
                }
            }
            if let Some(args) = server.get("args").and_then(Value::as_array) {
                summary.insert(
                    "args".to_string(),
                    if args.is_empty() {
                        json!([])
                    } else {
                        json!(["[redacted]"])
                    },
                );
            }
            if let Some(url) = server.get("url").and_then(Value::as_str) {
                let end = url.find(['?', '#']).unwrap_or(url.len());
                let mut redacted = url[..end].to_string();
                if end < url.len() {
                    redacted.push_str("?[redacted]");
                }
                summary.insert("url".to_string(), json!(redacted));
            }
            if let Some(headers) = server.get("headers").and_then(Value::as_object) {
                summary.insert(
                    "headers".to_string(),
                    json!(
                        headers
                            .keys()
                            .map(|name| (name.clone(), json!("[redacted]")))
                            .collect::<serde_json::Map<_, _>>()
                    ),
                );
            }
            if let Some(environment) = server.get("environment").and_then(Value::as_object) {
                summary.insert(
                    "environment".to_string(),
                    json!(environment.keys().cloned().collect::<Vec<_>>()),
                );
            }
            if let Some(oauth) = server.get("oauth").and_then(Value::as_object) {
                let mut summary_oauth = serde_json::Map::new();
                for key in ["clientId", "scopes", "redirectUri"] {
                    if let Some(value) = oauth.get(key) {
                        summary_oauth.insert(key.to_string(), value.clone());
                    }
                }
                if oauth.contains_key("clientSecret") {
                    summary_oauth.insert("clientSecret".to_string(), json!("[redacted]"));
                }
                summary.insert("oauth".to_string(), Value::Object(summary_oauth));
            }
            servers.insert(name.clone(), Value::Object(summary));
        }
    }
    json!({"servers": servers})
}

async fn config_detail(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> ApiResult<Json<ConfigDetail>> {
    state
        .auth
        .require_config(&headers, Scope::ConfigRead)
        .await?;
    let revision_guard = state.config_revision.lock().await;
    let revision = *revision_guard;
    let manager = &state.config.manager;
    let active = manager.current().await;
    let (global_settings, project_settings) =
        manager.settings_documents().await.map_err(api_error)?;
    let credentials = manager
        .stored_credentials()
        .await
        .into_iter()
        .map(|credential| CredentialEntry {
            provider: credential.provider,
            kind: credential.kind,
        })
        .collect();
    let (environment_values, environment_revision) =
        state.config.environment.snapshot_with_revision().await;
    let environment_names = environment_values.keys().cloned().collect::<Vec<_>>();
    let mcp = McpConfigStore::new(&state.config.cwd, manager.directory());
    let global_mcp =
        redacted_mcp_document(&mcp.document(ConfigScope::Global).await.map_err(api_error)?);
    let project_mcp = redacted_mcp_document(
        &mcp.document(ConfigScope::Project)
            .await
            .map_err(api_error)?,
    );
    Ok(Json(ConfigDetail {
        revision,
        project: crate::config::display_path(&state.config.cwd),
        active: json!({
            "provider": active.provider,
            "model": active.model,
            "thinking": active.thinking,
            "sources": {
                "provider": active.provider_source.label(),
                "model": active.model_source.label(),
                "thinking": active.thinking_source.label(),
            },
            "compaction": {
                "enabled": active.compaction.enabled,
                "reserveTokens": active.compaction.reserve_tokens,
            },
        }),
        settings: json!({
            "global": global_settings,
            "project": project_settings,
        }),
        credentials,
        environment: json!({
            "revision": environment_revision,
            "names": environment_names,
        }),
        mcp: json!({
            "global": global_mcp,
            "project": project_mcp,
        }),
    }))
}

async fn config_patch_settings(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<SettingsPatchRequest>,
) -> ApiResult<Json<ConfigMutationResponse>> {
    state
        .auth
        .require_config(&headers, Scope::ConfigWrite)
        .await?;
    let mut revision = state.config_revision.lock().await;
    check_config_revision(*revision, &headers)?;
    let changed = changed_settings_keys(&request.patch);
    state
        .config
        .manager
        .patch_settings(request.scope, request.patch)
        .await
        .map_err(config_write_error)?;
    *revision += 1;
    Ok(Json(ConfigMutationResponse {
        revision: *revision,
        applies_to: ConfigAppliesTo::Sessions,
        changed,
    }))
}

async fn config_set_model(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<ModelRequest>,
) -> ApiResult<Json<ConfigMutationResponse>> {
    state
        .auth
        .require_config(&headers, Scope::ConfigWrite)
        .await?;
    if request.provider.trim().is_empty() || request.model.trim().is_empty() {
        return Err(bad_request("provider and model cannot be empty"));
    }
    let mut revision = state.config_revision.lock().await;
    check_config_revision(*revision, &headers)?;
    state
        .config
        .manager
        .set_model_for_scope(
            request.scope,
            &request.provider,
            &request.model,
            request.thinking,
        )
        .await
        .map_err(config_write_error)?;
    *revision += 1;
    let mut changed = vec!["defaultProvider".to_string(), "defaultModel".to_string()];
    if request.thinking.is_some() {
        changed.push("defaultThinkingLevel".to_string());
    }
    Ok(Json(ConfigMutationResponse {
        revision: *revision,
        applies_to: ConfigAppliesTo::Sessions,
        changed,
    }))
}

async fn config_set_credential(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(provider): Path<String>,
    Json(request): Json<CredentialRequest>,
) -> ApiResult<Json<ConfigMutationResponse>> {
    state
        .auth
        .require_config(&headers, Scope::ConfigWrite)
        .await?;
    if provider.trim().is_empty() {
        return Err(bad_request("provider cannot be empty"));
    }
    let mut revision = state.config_revision.lock().await;
    check_config_revision(*revision, &headers)?;
    match request.metadata {
        Some(metadata) => {
            state
                .config
                .manager
                .set_api_key_with_metadata(&provider, request.api_key, metadata)
                .await
                .map_err(config_write_error)?;
        }
        None => {
            state
                .config
                .manager
                .set_api_key(&provider, request.api_key)
                .await
                .map_err(config_write_error)?;
        }
    }
    *revision += 1;
    Ok(Json(ConfigMutationResponse {
        revision: *revision,
        applies_to: ConfigAppliesTo::SessionsAndConnections,
        changed: vec![format!("credentials.{provider}")],
    }))
}

async fn config_delete_credential(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(provider): Path<String>,
) -> ApiResult<Json<ConfigMutationResponse>> {
    state
        .auth
        .require_config(&headers, Scope::ConfigWrite)
        .await?;
    let mut revision = state.config_revision.lock().await;
    check_config_revision(*revision, &headers)?;
    state
        .config
        .manager
        .clear_api_key(&provider)
        .await
        .map_err(config_write_error)?;
    *revision += 1;
    Ok(Json(ConfigMutationResponse {
        revision: *revision,
        applies_to: ConfigAppliesTo::SessionsAndConnections,
        changed: vec![format!("credentials.{provider}")],
    }))
}

async fn config_set_environment(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Json(request): Json<EnvironmentRequest>,
) -> ApiResult<Json<ConfigMutationResponse>> {
    state
        .auth
        .require_config(&headers, Scope::ConfigWrite)
        .await?;
    let mut revision = state.config_revision.lock().await;
    check_config_revision(*revision, &headers)?;
    state
        .config
        .environment
        .set(&name, request.value)
        .await
        .map_err(config_write_error)?;
    *revision += 1;
    Ok(Json(ConfigMutationResponse {
        revision: *revision,
        applies_to: ConfigAppliesTo::Connections,
        changed: vec![format!("environment.{name}")],
    }))
}

async fn config_delete_environment(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> ApiResult<Json<ConfigMutationResponse>> {
    state
        .auth
        .require_config(&headers, Scope::ConfigWrite)
        .await?;
    let mut revision = state.config_revision.lock().await;
    check_config_revision(*revision, &headers)?;
    state
        .config
        .environment
        .remove(&name)
        .await
        .map_err(config_write_error)?;
    *revision += 1;
    Ok(Json(ConfigMutationResponse {
        revision: *revision,
        applies_to: ConfigAppliesTo::Connections,
        changed: vec![format!("environment.{name}")],
    }))
}

async fn config_set_mcp_server(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(server): Path<String>,
    Query(query): Query<McpScopeQuery>,
    Json(config): Json<Value>,
) -> ApiResult<Json<ConfigMutationResponse>> {
    state
        .auth
        .require_config(&headers, Scope::ConfigWrite)
        .await?;
    let mut revision = state.config_revision.lock().await;
    check_config_revision(*revision, &headers)?;
    McpConfigStore::new(&state.config.cwd, state.config.manager.directory())
        .set_server(query.scope, &server, config)
        .await
        .map_err(config_write_error)?;
    *revision += 1;
    Ok(Json(ConfigMutationResponse {
        revision: *revision,
        applies_to: ConfigAppliesTo::Connections,
        changed: vec![format!("mcp.{server}")],
    }))
}

async fn config_delete_mcp_server(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(server): Path<String>,
    Query(query): Query<McpScopeQuery>,
) -> ApiResult<Json<ConfigMutationResponse>> {
    state
        .auth
        .require_config(&headers, Scope::ConfigWrite)
        .await?;
    let mut revision = state.config_revision.lock().await;
    check_config_revision(*revision, &headers)?;
    McpConfigStore::new(&state.config.cwd, state.config.manager.directory())
        .delete_server(query.scope, &server)
        .await
        .map_err(config_write_error)?;
    *revision += 1;
    Ok(Json(ConfigMutationResponse {
        revision: *revision,
        applies_to: ConfigAppliesTo::Connections,
        changed: vec![format!("mcp.{server}")],
    }))
}

async fn config_reload(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> ApiResult<Json<ConfigMutationResponse>> {
    state
        .auth
        .require_config(&headers, Scope::ConfigWrite)
        .await?;
    let mut revision = state.config_revision.lock().await;
    check_config_revision(*revision, &headers)?;
    state.config.reload().await.map_err(config_write_error)?;
    *revision += 1;
    Ok(Json(ConfigMutationResponse {
        revision: *revision,
        applies_to: ConfigAppliesTo::SessionsAndConnections,
        changed: vec!["all".to_string()],
    }))
}

async fn resolve_session(state: &AppState, id: Option<&str>) -> ApiResult<AgentHandle> {
    resolve_session_with_resume(state, id, true).await
}

async fn resolve_session_with_resume(
    state: &AppState,
    id: Option<&str>,
    resume_pending: bool,
) -> ApiResult<AgentHandle> {
    if let Some(id) = id {
        if let Some(handle) = state.sessions.lock().await.get(id).cloned() {
            return Ok(handle);
        }
        if Session::persisted_spec(&state.config.cwd, id)
            .await
            .map_err(api_error)?
            .is_none()
        {
            return Err(ApiError(
                StatusCode::NOT_FOUND,
                format!("unknown session: {id}"),
            ));
        }
    }
    let initial = state.config.manager.current().await;
    let spec = execute::simple_spec(
        &initial.provider,
        &initial.model,
        initial.thinking,
        &state.config.cwd,
        true,
    );
    let handle = state
        .host
        .open_root_with_resume(id, spec, Default::default(), resume_pending)
        .await
        .map_err(api_error)?;
    state
        .sessions
        .lock()
        .await
        .insert(handle.session_id().to_string(), handle.clone());
    Ok(handle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ConfigManager;
    use crate::model::{ModelBackend, ModelDelta, ModelRequest, ModelResponse};
    use crate::plugin::ModelTool;
    #[cfg(feature = "code-exec")]
    use crate::session::EventKind;
    use crate::session::SessionChoice;
    use async_trait::async_trait;
    use axum::http::header::AUTHORIZATION;
    use futures_util::{SinkExt, StreamExt};
    use rig::completion::FinishReason;
    use rig::message::{AssistantContent, Text, UserContent};
    #[cfg(feature = "code-exec")]
    use rig::message::{ToolCall, ToolCallId, ToolFunction};
    #[cfg(feature = "code-exec")]
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tempfile::TempDir;
    use tokio::sync::{Notify, mpsc};
    use tokio_tungstenite::tungstenite::Message;

    #[cfg(feature = "code-exec")]
    struct ArchiveBackend {
        requests: AtomicUsize,
    }

    #[cfg(feature = "code-exec")]
    #[async_trait]
    impl ModelBackend for ArchiveBackend {
        async fn complete(
            &self,
            _request: ModelRequest,
            _deltas: mpsc::UnboundedSender<ModelDelta>,
        ) -> Result<ModelResponse> {
            let request = self.requests.fetch_add(1, Ordering::SeqCst);
            let content = if request == 0 {
                vec![
                    AssistantContent::Text(Text::new("archiving")),
                    AssistantContent::ToolCall(ToolCall::new(
                        ToolCallId::new("archive-call").unwrap(),
                        ToolFunction::new(
                            "code_exec".into(),
                            json!({"code": "sessions.archive(); text(\"unreachable\");"}),
                        ),
                    )),
                    AssistantContent::ToolCall(ToolCall::new(
                        ToolCallId::new("skipped-call").unwrap(),
                        ToolFunction::new("bash".into(), json!({"command": "printf unexpected"})),
                    )),
                ]
            } else {
                vec![AssistantContent::Text(Text::new(
                    "unexpected second request",
                ))]
            };
            Ok(ModelResponse {
                content,
                usage: None,
                context_tokens: None,
                finish_reason: Some(FinishReason::Stop),
            })
        }
    }

    struct BlockingBackend {
        started: Notify,
        release: Notify,
    }

    #[async_trait]
    impl ModelBackend for BlockingBackend {
        async fn complete(
            &self,
            _request: ModelRequest,
            _deltas: mpsc::UnboundedSender<ModelDelta>,
        ) -> Result<ModelResponse> {
            self.started.notify_one();
            self.release.notified().await;
            Ok(ModelResponse {
                content: vec![AssistantContent::Text(Text::new("done"))],
                usage: None,
                context_tokens: None,
                finish_reason: Some(FinishReason::Stop),
            })
        }
    }

    async fn test_state(token: Option<&str>) -> (TempDir, AppState) {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path();
        let project = root.join("project");
        tokio::fs::create_dir_all(&project).await.unwrap();
        tokio::fs::write(
            root.join("models.json"),
            json!({
                "providers": {
                    "stub": {
                        "api": "openai-completions",
                        "baseUrl": "http://127.0.0.1:1/v1",
                        "models": [{"id": "stub-model", "name": "Stub Model"}]
                    }
                }
            })
            .to_string(),
        )
        .await
        .unwrap();
        tokio::fs::write(
            root.join("settings.json"),
            json!({
                "defaultThinkingLevel": "low",
                "custom": {"keep": true}
            })
            .to_string(),
        )
        .await
        .unwrap();
        let manager = ConfigManager::load_for_test(root, &project).await.unwrap();
        let environment = Arc::new(crate::config::AgentEnvironment::load(root).await.unwrap());
        let catalog = Arc::new(
            crate::catalog::ModelCatalog::load(root, true)
                .await
                .unwrap(),
        );
        let control = Arc::new(
            crate::remote::store::ControlPlane::open_at(&temporary.path().join("control.db"))
                .await
                .unwrap(),
        );
        let host = AgentHost::new_with_control(
            manager.clone(),
            environment.clone(),
            catalog.clone(),
            project.clone(),
            control,
        )
        .await
        .unwrap();
        let auth = Arc::new(
            Auth::new(
                tokio_rusqlite::Connection::open_in_memory().await.unwrap(),
                token.map(str::to_string),
            )
            .await
            .unwrap(),
        );
        let config = Arc::new(Config {
            manager,
            environment,
            catalog,
            session: SessionChoice::New,
            cwd: project,
        });
        (
            temporary,
            AppState {
                host,
                config,
                sessions: Arc::new(Mutex::new(HashMap::new())),
                config_revision: Arc::new(Mutex::new(0)),
                auth,
                public_url: None,
            },
        )
    }

    async fn spawn_test_server(state: AppState) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app(state)).await.unwrap();
        });
        (format!("http://{address}"), server)
    }

    async fn spawn_test_server_with_remote(
        state: AppState,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let remote = crate::remote::http::RemoteHttpState {
            control: state.host.control(),
            auth: state.auth.clone(),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let router = app(state).merge(crate::remote::http::router(remote));
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        (format!("http://{address}"), server)
    }

    async fn wait_for_executor_online(
        control: &crate::remote::store::ControlPlane,
        executor_id: &str,
    ) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !control.hub.executor_online(executor_id).await {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn session_creation_persists_an_empty_local_session() {
        let (_temporary, state) = test_state(Some("test-token")).await;
        let (base, server) = spawn_test_server(state).await;
        let client = reqwest::Client::new();
        let auth = "Bearer test-token";

        let response = client
            .post(format!("{base}/v1/sessions"))
            .header(AUTHORIZATION, auth)
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        let created: Value = response.json().await.unwrap();
        let session = created["session"].as_str().unwrap();
        assert!(created["executor"].is_null());

        let detail: Value = client
            .get(format!("{base}/v1/sessions/{session}"))
            .header(AUTHORIZATION, auth)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(detail["status"], "idle");
        assert!(detail["executor"].is_null());

        server.abort();
    }

    #[test]
    fn public_url_must_be_an_http_origin() {
        assert_eq!(
            parse_public_url("https://control.example/").unwrap(),
            "https://control.example"
        );
        for invalid in [
            "ftp://control.example",
            "https://user:pass@control.example",
            "https://control.example/uat",
            "https://control.example/?token=secret",
            "https://control.example/#fragment",
        ] {
            assert!(parse_public_url(invalid).is_err(), "accepted {invalid}");
        }
    }

    #[tokio::test]
    async fn allocator_session_creation_tracks_allocator_and_executor() {
        let (temporary, mut state) = test_state(Some("test-token")).await;
        state.public_url = Some("https://control.example".to_string());
        let control = state.host.control();
        let allocator_token = format!("allocator-{}", uuid::Uuid::now_v7().simple());
        let allocator = control
            .register_allocator(Some("test"), &allocator_token, vec![])
            .await
            .unwrap();
        let workspace = temporary.path().join("workspace");
        tokio::fs::create_dir_all(&workspace).await.unwrap();
        let cwd = workspace
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let (base, server) = spawn_test_server_with_remote(state).await;
        let auth = "Bearer test-token";
        let client = reqwest::Client::new();

        let ws_url = format!(
            "ws://{}/v1/allocator/ws",
            base.trim_start_matches("http://")
        );
        let (mut socket, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
        socket
            .send(Message::Text(
                json!({
                    "type": "hello",
                    "version": 2,
                    "token": allocator_token,
                    "name": null,
                    "capabilities": ["allocate"]
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
        let ack = socket.next().await.unwrap().unwrap();
        let ack: Value = serde_json::from_str(ack.to_text().unwrap()).unwrap();
        assert_eq!(ack["type"], "hello_ack");

        let rejected = client
            .post(format!("{base}/v1/sessions"))
            .header(AUTHORIZATION, auth)
            .json(&json!({
                "allocator": allocator.id.as_str(),
                "control_url": base
            }))
            .send()
            .await
            .unwrap();
        let status = rejected.status();
        let body = rejected.text().await.unwrap();
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(body.contains("control_url"), "{body}");

        let (executor_tx, mut executor_rx) = mpsc::channel(1);
        let allocator_cwd = cwd.clone();
        let allocator_task = tokio::spawn(async move {
            let message = socket.next().await.unwrap().unwrap();
            let message: Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
            let command = &message["command"];
            let command_id = command["command_id"].as_str().unwrap().to_string();
            let executor_id = command["executor"]["id"].as_str().unwrap().to_string();
            let token = command["executor"]["token"].as_str().unwrap().to_string();
            let control_url = command["executor"]["control_url"]
                .as_str()
                .unwrap()
                .to_string();
            let result = json!({
                "type": "command_result",
                "command_id": command_id,
                "ok": true,
                "state": "running",
                "result": { "executor_id": executor_id, "cwd": allocator_cwd },
                "error": null
            });
            socket
                .send(Message::Text(result.to_string().into()))
                .await
                .unwrap();
            let _ = executor_tx.send((executor_id, token, control_url)).await;
        });

        let response = client
            .post(format!("{base}/v1/sessions"))
            .header(AUTHORIZATION, auth)
            .json(&json!({
                "allocator": allocator.id.as_str()
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        let created: Value = response.json().await.unwrap();
        let session = created["session"].as_str().unwrap().to_string();
        assert_eq!(created["executor"]["state"], "offline");
        assert_eq!(created["executor"]["cwd"], cwd);

        let rejected = client
            .post(format!("{base}/v1/messages"))
            .header(AUTHORIZATION, auth)
            .json(&json!({"session": session, "text": "hello", "wait": false}))
            .send()
            .await
            .unwrap();
        assert_eq!(rejected.status(), StatusCode::CONFLICT);

        let (executor_id, token, control_url) = executor_rx.recv().await.unwrap();
        assert_eq!(control_url, "https://control.example");
        let executor_url = base.clone();
        let executor_root = std::path::PathBuf::from(&cwd);
        let executor_task = tokio::spawn(async move {
            crate::remote::executor::run(&executor_url, &token, &executor_root).await
        });
        wait_for_executor_online(&control, &executor_id).await;

        let detail: Value = client
            .get(format!("{base}/v1/sessions/{session}"))
            .header(AUTHORIZATION, auth)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(detail["executor"]["state"], "online");
        assert_eq!(detail["executor"]["cwd"], cwd);

        let binding: Value = client
            .get(format!("{base}/v1/sessions/{session}/executor"))
            .header(AUTHORIZATION, auth)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(binding["executorId"], executor_id);
        assert_eq!(binding["state"], "online");

        executor_task.abort();
        allocator_task.abort();
        server.abort();
    }

    #[tokio::test]
    async fn session_archive_api_marks_offline_and_rejects_messages() {
        let (_temporary, state) = test_state(Some("test-token")).await;
        let session = format!("archive-http-{}", uuid::Uuid::now_v7().simple());
        let initial = state.config.manager.current().await;
        let spec = crate::execute::simple_spec(
            &initial.provider,
            &initial.model,
            initial.thinking,
            &state.config.cwd,
            true,
        );
        let handle = state
            .host
            .open_root_with_resume(Some(&session), spec, Default::default(), false)
            .await
            .unwrap();
        state
            .sessions
            .lock()
            .await
            .insert(session.to_string(), handle);
        let (base, server) = spawn_test_server(state).await;
        let client = reqwest::Client::new();
        let auth = "Bearer test-token";

        let response = client
            .get(format!("{base}/v1/sessions/{session}"))
            .header(AUTHORIZATION, auth)
            .send()
            .await
            .unwrap();
        let status = response.status();
        let body = response.text().await.unwrap();
        assert!(status.is_success(), "{status} {body}");
        let detail: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(detail["archived"], false);

        let archived: Value = client
            .put(format!("{base}/v1/sessions/{session}/archived"))
            .header(AUTHORIZATION, auth)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(archived["archived"], true);

        let sessions: Value = client
            .get(format!("{base}/v1/sessions"))
            .header(AUTHORIZATION, auth)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            sessions
                .as_array()
                .unwrap()
                .iter()
                .find(|entry| entry["session"] == session)
                .unwrap()["archived"],
            true
        );

        let rejected = client
            .post(format!("{base}/v1/messages"))
            .header(AUTHORIZATION, auth)
            .json(&json!({"session": session, "text": "hello", "wait": false}))
            .send()
            .await
            .unwrap();
        assert_eq!(rejected.status(), StatusCode::CONFLICT);

        let events: Value = client
            .get(format!("{base}/v1/sessions/{session}/events"))
            .header(AUTHORIZATION, auth)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(
            events["events"]
                .as_array()
                .unwrap()
                .iter()
                .any(|event| { event["kind"] == "session_archived" && event["archived"] == true })
        );

        let unarchived: Value = client
            .delete(format!("{base}/v1/sessions/{session}/archived"))
            .header(AUTHORIZATION, auth)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(unarchived["archived"], false);
        server.abort();
    }

    #[cfg(feature = "code-exec")]
    #[tokio::test(flavor = "multi_thread")]
    async fn current_session_archive_stops_after_code_exec() {
        let (_temporary, state) = test_state(None).await;
        let session_id = format!("archive-self-{}", uuid::Uuid::now_v7().simple());
        let initial = state.config.manager.current().await;
        let spec = crate::execute::simple_spec(
            &initial.provider,
            &initial.model,
            initial.thinking,
            &state.config.cwd,
            true,
        );
        let handle = state
            .host
            .open_root_with_resume(Some(&session_id), spec, Default::default(), false)
            .await
            .unwrap();
        let runtime = handle.services().runtime.clone();
        let backend = Arc::new(ArchiveBackend {
            requests: AtomicUsize::new(0),
        });
        runtime.set_backend(Some(backend.clone()), None).await;
        let updates = runtime.session().subscribe();

        let answer = execute::run_turn_prompt(
            &runtime,
            AgentPrompt::text("archive this session"),
            updates,
            |_| {},
            CancellationToken::new(),
        )
        .await
        .unwrap();

        assert!(answer.is_none());
        assert_eq!(backend.requests.load(Ordering::SeqCst), 1);
        assert!(handle.is_archived().await);
        let events = runtime.session().events_since(0).await.unwrap();
        let tool_result = events
            .iter()
            .position(|event| {
                matches!(&event.kind, EventKind::ToolResult { name, .. } if name == "code_exec")
            })
            .unwrap();
        let archived = events
            .iter()
            .position(|event| matches!(&event.kind, EventKind::SessionArchived { archived: true }))
            .unwrap();
        let finished = events
            .iter()
            .position(|event| matches!(&event.kind, EventKind::TurnFinished))
            .unwrap();
        assert!(
            archived < tool_result && tool_result < finished,
            "{events:#?}"
        );
        let EventKind::ToolResult { output, .. } = &events[tool_result].kind else {
            panic!("expected a code_exec tool result");
        };
        assert!(output.contains("\"archived\":true"));
        assert!(!output.contains("unreachable"));
        let skipped = events
            .iter()
            .find_map(|event| match &event.kind {
                EventKind::ToolResult {
                    call_id,
                    failed,
                    output,
                    ..
                } if call_id == "skipped-call" => Some((*failed, output.as_str())),
                _ => None,
            })
            .unwrap();
        assert!(skipped.0);
        assert!(skipped.1.contains("not executed"));
        assert!(!skipped.1.contains("unexpected"));
        handle.close().await;
    }

    #[tokio::test]
    async fn restore_rejects_an_archived_running_session() {
        let (_temporary, state) = test_state(None).await;
        let session_id = format!("archive-restore-{}", uuid::Uuid::now_v7().simple());
        let initial = state.config.manager.current().await;
        let spec = crate::execute::simple_spec(
            &initial.provider,
            &initial.model,
            initial.thinking,
            &state.config.cwd,
            true,
        );
        let handle = state
            .host
            .open_root_with_resume(Some(&session_id), spec, Default::default(), false)
            .await
            .unwrap();
        let runtime = handle.services().runtime.clone();
        let backend = Arc::new(BlockingBackend {
            started: Notify::new(),
            release: Notify::new(),
        });
        runtime.set_backend(Some(backend.clone()), None).await;
        let task_runtime = runtime.clone();
        let task = tokio::spawn(async move {
            execute::run_turn_prompt(
                &task_runtime,
                AgentPrompt::text("hold this turn"),
                task_runtime.session().subscribe(),
                |_| {},
                CancellationToken::new(),
            )
            .await
        });

        backend.started.notified().await;
        handle.archive_current_turn().await.unwrap();
        let error = handle.set_archived(false).await.unwrap_err();
        assert!(
            error
                .to_string()
                .contains("cannot restore a running session")
        );
        backend.release.notify_one();
        task.await.unwrap().unwrap();
        handle.close().await;
    }

    #[tokio::test]
    async fn idempotent_unarchive_resumes_pending_input() {
        let (_temporary, state) = test_state(None).await;
        let session_id = format!("archive-idempotent-{}", uuid::Uuid::now_v7().simple());
        let initial = state.config.manager.current().await;
        let spec = crate::execute::simple_spec(
            &initial.provider,
            &initial.model,
            initial.thinking,
            &state.config.cwd,
            true,
        );
        let handle = state
            .host
            .open_root_with_resume(Some(&session_id), spec, Default::default(), false)
            .await
            .unwrap();
        let runtime = handle.services().runtime.clone();
        runtime.session().persist().await.unwrap();
        runtime
            .session()
            .add_pending_input(
                SubmitKind::Prompt,
                "resume me",
                &[UserContent::text("resume me")],
                true,
            )
            .await
            .unwrap();
        let backend = Arc::new(BlockingBackend {
            started: Notify::new(),
            release: Notify::new(),
        });
        backend.release.notify_one();
        runtime.set_backend(Some(backend), None).await;
        let mut completions = runtime.subscribe_turn_completions();

        handle.set_archived(false).await.unwrap();
        let completion =
            tokio::time::timeout(std::time::Duration::from_secs(1), completions.recv())
                .await
                .unwrap()
                .unwrap();
        assert_eq!(completion.outcome, crate::runtime::TurnOutcome::Completed);
        handle.close().await;
    }

    #[tokio::test]
    async fn session_tools_follow_the_process_online_registry() {
        let (_temporary, state) = test_state(None).await;
        let first_id = format!("first-{}", uuid::Uuid::now_v7().simple());
        let second_id = format!("second-{}", uuid::Uuid::now_v7().simple());
        let initial = state.config.manager.current().await;
        let spec = crate::execute::simple_spec(
            &initial.provider,
            &initial.model,
            initial.thinking,
            &state.config.cwd,
            true,
        );
        let first = state
            .host
            .open_root_with_resume(Some(&first_id), spec.clone(), Default::default(), false)
            .await
            .unwrap();
        let second = state
            .host
            .open_root_with_resume(Some(&second_id), spec.clone(), Default::default(), false)
            .await
            .unwrap();
        first.services().runtime.session().persist().await.unwrap();
        second.services().runtime.session().persist().await.unwrap();

        assert_eq!(
            state
                .host
                .set_session_name(&first_id, "Crane")
                .await
                .unwrap(),
            "Crane"
        );
        assert_eq!(
            state
                .host
                .set_session_name(&second_id, "Crane")
                .await
                .unwrap(),
            "Crane 2"
        );
        assert!(state.host.find_online_session("crane").await.is_some());
        assert!(state.host.find_online_session(&second_id).await.is_some());

        let source = crate::builtins::collaboration::CollaborationState::new(
            first.services().runtime.session().clone(),
            state.host.clone(),
        );
        let restore = crate::builtins::traditional::SessionTool::restore(source.clone());
        let descriptor = restore.descriptor();
        assert_eq!(descriptor.parameters["required"], json!(["target"]));
        let missing_target = restore.execute(&json!({})).await.unwrap_err();
        assert!(missing_target.to_string().contains("requires `target`"));
        let self_target = restore
            .execute(&json!({"target": first_id}))
            .await
            .unwrap_err();
        assert!(
            self_target
                .to_string()
                .contains("cannot restore the current session")
        );
        let listing = crate::builtins::collaboration::list_participants(&source)
            .await
            .unwrap();
        assert!(listing.contains("Online sessions: 2"));
        assert!(listing.contains(&format!("session_id: {first_id}")));
        assert!(listing.contains(&format!("session_id: {second_id}")));

        second.set_archived(true).await.unwrap();
        let listing = crate::builtins::collaboration::list_participants(&source)
            .await
            .unwrap();
        assert!(listing.contains("Online sessions: 1"));
        assert!(!listing.contains(&format!("session_id: {second_id}")));
        assert!(state.host.find_online_session("Crane 2").await.is_none());
        assert!(state.host.find_online_session(&second_id).await.is_none());
        assert!(
            crate::builtins::collaboration::send_tool_message(
                &source, "Crane 2", "hello", None, None, None,
            )
            .await
            .is_err()
        );

        second
            .services()
            .runtime
            .session()
            .set_collaboration_name("Crane")
            .await
            .unwrap();
        assert!(state.host.find_active_session("Crane").await.is_err());

        let restored: Value = serde_json::from_str(
            &crate::builtins::collaboration::restore_session(&source, &second_id)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(restored["archived"], false);
        assert_eq!(restored["changed"], true);
        assert!(!second.is_archived().await);
        assert!(state.host.find_online_session("Crane 2").await.is_some());
        assert_eq!(
            second
                .services()
                .runtime
                .session()
                .collaboration_name()
                .await
                .unwrap()
                .as_deref(),
            Some("Crane 2")
        );

        let (archived, stop_turn) =
            crate::builtins::collaboration::archive_session(&source, Some(&second_id))
                .await
                .unwrap();
        let archived: Value = serde_json::from_str(&archived).unwrap();
        assert!(!stop_turn);
        assert_eq!(archived["archived"], true);
        assert!(second.is_archived().await);

        second.set_archived(false).await.unwrap();
        assert!(state.host.find_online_session("Crane 2").await.is_some());

        second
            .services()
            .runtime
            .session()
            .set_collaboration_name("Crane")
            .await
            .unwrap();
        second.close().await;
        let reopened = state
            .host
            .open_root_with_resume(Some(&second_id), spec, Default::default(), false)
            .await
            .unwrap();
        assert_eq!(
            reopened
                .services()
                .runtime
                .session()
                .collaboration_name()
                .await
                .unwrap()
                .as_deref(),
            Some("Crane 2")
        );
    }

    #[test]
    fn message_request_accepts_content_blocks_and_rejects_mixed_text() {
        let request: MessageRequest = serde_json::from_value(json!({
            "content": [
                {"type": "text", "text": "inspect this"},
                {"type": "image", "data": "aGVsbG8=", "mimeType": "image/png"}
            ]
        }))
        .unwrap();
        let prompt = request.prompt().unwrap();
        assert_eq!(prompt.text, "inspect this");
        assert!(matches!(
            &prompt.content[1],
            PromptContent::Image { data, mime_type }
                if data == "aGVsbG8=" && mime_type == "image/png"
        ));
        prompt.validate().unwrap();

        let mixed: MessageRequest = serde_json::from_value(json!({
            "text": "also text",
            "content": [{"type": "text", "text": "content text"}]
        }))
        .unwrap();
        assert!(mixed.prompt().is_err());

        let empty: MessageRequest = serde_json::from_value(json!({})).unwrap();
        assert!(empty.prompt().is_err());
    }

    #[test]
    fn mcp_configuration_view_redacts_secret_bearing_fields() {
        let document = json!({
            "servers": {
                "remote": {
                    "description": "Remote MCP",
                    "transport": "streamable-http",
                    "url": "https://mcp.example.com/mcp?token=url-secret#fragment",
                    "headers": {"X-Custom": "header-secret"},
                    "environment": {"TOKEN": "TOKEN_NAME"},
                    "oauth": {"clientId": "uat", "clientSecret": "oauth-secret", "scopes": ["docs.read"]}
                }
            }
        });
        let redacted = redacted_mcp_document(&document).to_string();
        assert!(redacted.contains("https://mcp.example.com/mcp?[redacted]"));
        assert!(!redacted.contains("url-secret"));
        assert!(!redacted.contains("header-secret"));
        assert!(!redacted.contains("TOKEN_NAME"));
        assert!(!redacted.contains("oauth-secret"));
        assert!(redacted.contains("docs.read"));
        assert!(redacted.contains("X-Custom"));
    }

    #[tokio::test]
    async fn configuration_api_requires_a_token() {
        let (_temporary, state) = test_state(None).await;
        let (base, server) = spawn_test_server(state).await;
        let response = reqwest::Client::new()
            .get(format!("{base}/v1/config"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        server.abort();
    }

    #[tokio::test]
    async fn configuration_api_updates_layered_config_without_exposing_secrets() {
        let (temporary, state) = test_state(Some("test-token")).await;
        let (base, server) = spawn_test_server(state).await;
        let client = reqwest::Client::new();
        let auth = "Bearer test-token";

        let detail: Value = client
            .get(format!("{base}/v1/config"))
            .header(AUTHORIZATION, auth)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(detail["revision"], 0);
        assert_eq!(detail["settings"]["global"]["custom"]["keep"], true);

        let model_response: Value = client
            .put(format!("{base}/v1/config/model"))
            .header(AUTHORIZATION, auth)
            .json(&json!({
                "scope": "global",
                "provider": "stub",
                "model": "stub-model",
                "thinking": "high"
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(model_response["revision"], 1);

        let settings_response: Value = client
            .patch(format!("{base}/v1/config/settings"))
            .header(AUTHORIZATION, auth)
            .header(IF_MATCH, "\"1\"")
            .json(&json!({
                "scope": "project",
                "patch": {
                    "defaultThinkingLevel": "medium",
                    "compaction": {"enabled": false}
                }
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(settings_response["revision"], 2);

        let credential_response: Value = client
            .put(format!("{base}/v1/config/credentials/stub"))
            .header(AUTHORIZATION, auth)
            .json(&json!({"apiKey": "credential-secret"}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(credential_response["revision"], 3);
        assert_eq!(
            credential_response["applies_to"],
            "new_sessions_and_connections"
        );

        let environment_response: Value = client
            .put(format!("{base}/v1/config/environment/STUB_TOKEN"))
            .header(AUTHORIZATION, auth)
            .json(&json!({"value": "environment-secret"}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(environment_response["revision"], 4);

        let mcp_response: Value = client
            .put(format!("{base}/v1/config/mcp/docs?scope=project"))
            .header(AUTHORIZATION, auth)
            .json(&json!({
                "description": "Documentation server",
                "transport": "stdio",
                "command": "echo",
                "args": ["--token", "mcp-arg-secret"]
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(mcp_response["revision"], 5);

        let detail: Value = client
            .get(format!("{base}/v1/config"))
            .header(AUTHORIZATION, auth)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(detail["revision"], 5);
        assert_eq!(detail["active"]["provider"], "stub");
        assert_eq!(detail["active"]["model"], "stub-model");
        assert_eq!(detail["active"]["thinking"], "medium");
        assert_eq!(detail["active"]["compaction"]["enabled"], false);
        assert_eq!(detail["credentials"][0]["provider"], "stub");
        assert_eq!(detail["environment"]["names"][0], "STUB_TOKEN");
        assert_eq!(
            detail["mcp"]["project"]["servers"]["docs"]["command"],
            "echo"
        );
        let rendered = detail.to_string();
        assert!(!rendered.contains("credential-secret"));
        assert!(!rendered.contains("environment-secret"));
        assert!(!rendered.contains("mcp-arg-secret"));

        let stale = client
            .patch(format!("{base}/v1/config/settings"))
            .header(AUTHORIZATION, auth)
            .header(IF_MATCH, "\"0\"")
            .json(&json!({"scope": "global", "patch": {"defaultThinkingLevel": "off"}}))
            .send()
            .await
            .unwrap();
        assert_eq!(stale.status(), StatusCode::PRECONDITION_FAILED);

        let invalid = client
            .patch(format!("{base}/v1/config/settings"))
            .header(AUTHORIZATION, auth)
            .json(&json!({
                "scope": "global",
                "patch": {"defaultThinkingLevel": "not-a-level"}
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);

        let global_before: Value = serde_json::from_slice(
            &tokio::fs::read(temporary.path().join("settings.json"))
                .await
                .unwrap(),
        )
        .unwrap();
        let invalid_compaction = client
            .patch(format!("{base}/v1/config/settings"))
            .header(AUTHORIZATION, auth)
            .json(&json!({
                "scope": "global",
                "patch": {"compaction": {"reserveTokens": 0}}
            }))
            .send()
            .await
            .unwrap();
        let invalid_compaction_status = invalid_compaction.status();
        let invalid_compaction_body = invalid_compaction.text().await.unwrap();
        assert_eq!(
            invalid_compaction_status,
            StatusCode::BAD_REQUEST,
            "{invalid_compaction_body}"
        );
        let global_after: Value = serde_json::from_slice(
            &tokio::fs::read(temporary.path().join("settings.json"))
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(global_after, global_before);

        let project_settings: Value = serde_json::from_slice(
            &tokio::fs::read(temporary.path().join("project/.uat/settings.json"))
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(project_settings["defaultThinkingLevel"], "medium");
        assert_eq!(project_settings["compaction"]["enabled"], false);

        tokio::fs::write(
            temporary.path().join("environment.json"),
            json!({"EXTERNAL_TOKEN": "should-not-commit"}).to_string(),
        )
        .await
        .unwrap();
        let mut invalid_project = project_settings.clone();
        invalid_project["compaction"]["reserveTokens"] = json!(0);
        tokio::fs::write(
            temporary.path().join("project/.uat/settings.json"),
            invalid_project.to_string(),
        )
        .await
        .unwrap();
        let failed_reload = client
            .post(format!("{base}/v1/config/reload"))
            .header(AUTHORIZATION, auth)
            .send()
            .await
            .unwrap();
        assert_eq!(failed_reload.status(), StatusCode::BAD_REQUEST);
        let after_failed_reload: Value = client
            .get(format!("{base}/v1/config"))
            .header(AUTHORIZATION, auth)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(after_failed_reload["revision"], 5);
        assert!(
            !after_failed_reload["environment"]["names"]
                .as_array()
                .unwrap()
                .iter()
                .any(|name| name == "EXTERNAL_TOKEN")
        );
        assert_eq!(
            after_failed_reload["active"]["compaction"]["enabled"],
            false
        );

        tokio::fs::write(
            temporary.path().join("project/.uat/settings.json"),
            project_settings.to_string(),
        )
        .await
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            tokio::fs::set_permissions(
                temporary.path().join("environment.json"),
                std::fs::Permissions::from_mode(0o644),
            )
            .await
            .unwrap();
        }
        let reload_response: Value = client
            .post(format!("{base}/v1/config/reload"))
            .header(AUTHORIZATION, auth)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(reload_response["revision"], 6);
        assert_eq!(
            reload_response["applies_to"],
            "new_sessions_and_connections"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = tokio::fs::metadata(temporary.path().join("environment.json"))
                .await
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        server.abort();
    }

    async fn create_scoped_token(
        client: &reqwest::Client,
        base: &str,
        name: &str,
        scopes: &[&str],
    ) -> (String, String) {
        let response = client
            .post(format!("{base}/v1/tokens"))
            .header(AUTHORIZATION, "Bearer test-token")
            .json(&json!({"name": name, "scopes": scopes}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        let created: Value = response.json().await.unwrap();
        assert_eq!(created["apiToken"]["state"], "active");
        (
            created["apiToken"]["id"].as_str().unwrap().to_string(),
            created["token"].as_str().unwrap().to_string(),
        )
    }

    #[tokio::test]
    async fn token_api_creates_lists_revokes_and_enforces_scopes() {
        let (_temporary, state) = test_state(Some("test-token")).await;
        let (base, server) = spawn_test_server_with_remote(state).await;
        let client = reqwest::Client::new();
        let admin = "Bearer test-token";

        let response = client
            .post(format!("{base}/v1/tokens"))
            .header(AUTHORIZATION, admin)
            .json(&json!({"name": "ci", "scopes": ["sessions:read"]}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        let created: Value = response.json().await.unwrap();
        let token = created["token"].as_str().unwrap().to_string();
        assert!(token.starts_with("uat_"));
        assert!(!created.to_string().contains("tokenHash"));

        let listed: Value = client
            .get(format!("{base}/v1/tokens"))
            .header(AUTHORIZATION, admin)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(listed.as_array().unwrap().len(), 1);
        assert!(listed[0].get("token").is_none());
        assert!(!listed.to_string().contains("tokenHash"));

        let scoped = format!("Bearer {token}");
        let response = client
            .get(format!("{base}/v1/sessions"))
            .header(AUTHORIZATION, &scoped)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        for path in ["/v1/config", "/v1/allocators"] {
            let response = client
                .get(format!("{base}{path}"))
                .header(AUTHORIZATION, &scoped)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{path}");
        }

        let response = client
            .post(format!("{base}/v1/messages"))
            .header(AUTHORIZATION, &scoped)
            .json(&json!({"text": "hello"}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);

        let response = client
            .post(format!("{base}/v1/tokens"))
            .header(AUTHORIZATION, &scoped)
            .json(&json!({"name": "nope", "scopes": ["sessions:read"]}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);

        let me: Value = client
            .get(format!("{base}/v1/auth/me"))
            .header(AUTHORIZATION, &scoped)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(me["kind"], "token");
        assert_eq!(me["scopes"][0], "sessions:read");

        let id = created["apiToken"]["id"].as_str().unwrap();
        let revoked: Value = client
            .delete(format!("{base}/v1/tokens/{id}"))
            .header(AUTHORIZATION, admin)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(revoked["state"], "revoked");

        let response = client
            .get(format!("{base}/v1/sessions"))
            .header(AUTHORIZATION, &scoped)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        server.abort();
    }

    #[tokio::test]
    async fn scoped_tokens_keep_allocation_and_remote_writes_separate() {
        let (_temporary, state) = test_state(Some("test-token")).await;
        let (base, server) = spawn_test_server_with_remote(state).await;
        let client = reqwest::Client::new();

        let (_, writer) = create_scoped_token(&client, &base, "writer", &["sessions:write"]).await;
        let writer = format!("Bearer {writer}");
        let response = client
            .post(format!("{base}/v1/sessions"))
            .header(AUTHORIZATION, &writer)
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);

        let response = client
            .post(format!("{base}/v1/sessions"))
            .header(AUTHORIZATION, &writer)
            .json(&json!({"allocator": "missing"}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);

        let response = client
            .post(format!("{base}/v1/sessions"))
            .header(AUTHORIZATION, "Bearer test-token")
            .json(&json!({"allocator": "missing"}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);

        let (_, reader) =
            create_scoped_token(&client, &base, "remote-reader", &["allocators:read"]).await;
        let reader = format!("Bearer {reader}");
        let response = client
            .get(format!("{base}/v1/allocators"))
            .header(AUTHORIZATION, &reader)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let response = client
            .post(format!("{base}/v1/allocators"))
            .header(AUTHORIZATION, &reader)
            .json(&json!({"name": "nope"}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        server.abort();
    }

    #[tokio::test]
    async fn config_scope_is_read_only_without_config_write() {
        let (_temporary, state) = test_state(Some("test-token")).await;
        let (base, server) = spawn_test_server(state).await;
        let client = reqwest::Client::new();
        let (_, token) =
            create_scoped_token(&client, &base, "config-reader", &["config:read"]).await;
        let token = format!("Bearer {token}");

        let response = client
            .get(format!("{base}/v1/config"))
            .header(AUTHORIZATION, &token)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let response = client
            .patch(format!("{base}/v1/config/settings"))
            .header(AUTHORIZATION, &token)
            .json(&json!({"scope": "global", "patch": {"custom": {"keep": false}}}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        server.abort();
    }

    #[tokio::test]
    async fn token_management_requires_an_admin_token() {
        let (_temporary, state) = test_state(None).await;
        let (base, server) = spawn_test_server(state).await;
        let response = reqwest::Client::new()
            .post(format!("{base}/v1/tokens"))
            .json(&json!({"name": "nope", "scopes": ["sessions:read"]}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        server.abort();
    }
}
