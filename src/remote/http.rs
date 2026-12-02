use crate::agent::{AgentHost, AgentStatus};
use crate::remote::protocol::AllocationMode;
use crate::remote::store::{
    AllocatedExecutorCommand, AllocatorCommandRecord, AllocatorRecord, ControlPlane,
    ExecutorRecord, MachineRecord, SessionBindingRecord, WorkspaceRecord,
};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header::AUTHORIZATION};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;
use uuid::Uuid;

#[derive(Clone)]
pub struct RemoteHttpState {
    pub control: Arc<ControlPlane>,
    pub host: AgentHost,
    pub token: Option<String>,
}

pub fn router(state: RemoteHttpState) -> Router {
    let sockets = Router::new()
        .route("/v1/allocator/ws", get(crate::remote::server::allocator_ws))
        .route("/v1/executor/ws", get(crate::remote::server::executor_ws))
        .with_state(crate::remote::server::SocketState {
            control: state.control.clone(),
        });
    sockets.merge(
        Router::new()
            .route(
                "/v1/allocators",
                get(list_allocators).post(register_allocator),
            )
            .route("/v1/machines", get(list_machines))
            .route("/v1/workspaces", post(create_workspace))
            .route("/v1/workspaces/{id}", get(workspace_detail))
            .route("/v1/executors", get(list_executors).post(register_executor))
            .route(
                "/v1/allocators/{id}/commands",
                get(list_commands).post(create_command),
            )
            .route(
                "/v1/sessions/{id}/executor",
                get(session_executor)
                    .put(bind_session_executor)
                    .delete(unbind_session_executor),
            )
            .with_state(state),
    )
}

struct ApiError(StatusCode, String);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, self.1).into_response()
    }
}

type ApiResult<T> = std::result::Result<T, ApiError>;

fn api_error(error: anyhow::Error) -> ApiError {
    ApiError(StatusCode::BAD_REQUEST, format!("{error:#}"))
}

fn conflict(message: impl Into<String>) -> ApiError {
    ApiError(StatusCode::CONFLICT, message.into())
}

fn authorize(state: &RemoteHttpState, headers: &HeaderMap) -> ApiResult<()> {
    let Some(token) = &state.token else {
        return Ok(());
    };
    let authorized = headers
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .is_some_and(|value| value == token);
    if authorized {
        Ok(())
    } else {
        Err(ApiError(
            StatusCode::UNAUTHORIZED,
            "missing or invalid bearer token".to_string(),
        ))
    }
}

#[derive(Deserialize)]
struct AllocatorRegistrationRequest {
    name: Option<String>,
    token: Option<String>,
    #[serde(default)]
    capabilities: Option<Vec<String>>,
}

#[derive(serde::Serialize)]
struct AllocatorRegistrationResponse {
    allocator: AllocatorRecord,
    token: String,
}

async fn register_allocator(
    State(state): State<RemoteHttpState>,
    headers: HeaderMap,
    Json(request): Json<AllocatorRegistrationRequest>,
) -> ApiResult<Json<AllocatorRegistrationResponse>> {
    authorize(&state, &headers)?;
    let token = request.token.unwrap_or_else(generate_token);
    let allocator = state
        .control
        .register_allocator(
            request.name.as_deref(),
            &token,
            request.capabilities.unwrap_or_default(),
        )
        .await
        .map_err(api_error)?;
    Ok(Json(AllocatorRegistrationResponse { allocator, token }))
}

async fn list_allocators(
    State(state): State<RemoteHttpState>,
    headers: HeaderMap,
) -> ApiResult<Json<Vec<AllocatorRecord>>> {
    authorize(&state, &headers)?;
    let allocators = state.control.list_allocators().await.map_err(api_error)?;
    Ok(Json(allocators))
}

#[derive(Deserialize)]
struct MachineQuery {
    allocator: Option<String>,
}

async fn list_machines(
    State(state): State<RemoteHttpState>,
    headers: HeaderMap,
    Query(query): Query<MachineQuery>,
) -> ApiResult<Json<Vec<MachineRecord>>> {
    authorize(&state, &headers)?;
    let machines = state
        .control
        .list_machines(query.allocator.as_deref())
        .await
        .map_err(api_error)?;
    Ok(Json(machines))
}

#[derive(Deserialize)]
struct WorkspaceCreateRequest {
    machine_id: Option<String>,
    external_ref: Option<String>,
    #[serde(default)]
    spec: Value,
}

async fn create_workspace(
    State(state): State<RemoteHttpState>,
    headers: HeaderMap,
    Json(request): Json<WorkspaceCreateRequest>,
) -> ApiResult<Json<WorkspaceRecord>> {
    authorize(&state, &headers)?;
    let workspace = state
        .control
        .create_workspace(
            request.machine_id.as_deref(),
            request.external_ref.as_deref(),
            request.spec,
        )
        .await
        .map_err(api_error)?;
    Ok(Json(workspace))
}

async fn workspace_detail(
    State(state): State<RemoteHttpState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<Json<WorkspaceRecord>> {
    authorize(&state, &headers)?;
    let workspace = state
        .control
        .workspace(&id)
        .await
        .map_err(api_error)?
        .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, "unknown workspace".to_string()))?;
    Ok(Json(workspace))
}

#[derive(Deserialize)]
struct ExecutorRegistrationRequest {
    token: Option<String>,
    machine_id: Option<String>,
    allocation_mode: AllocationMode,
    workspace_id: String,
    #[serde(default)]
    capabilities: Option<Vec<String>>,
}

#[derive(serde::Serialize)]
struct ExecutorRegistrationResponse {
    executor: ExecutorRecord,
    token: String,
}

async fn register_executor(
    State(state): State<RemoteHttpState>,
    headers: HeaderMap,
    Json(request): Json<ExecutorRegistrationRequest>,
) -> ApiResult<Json<ExecutorRegistrationResponse>> {
    authorize(&state, &headers)?;
    state
        .control
        .workspace(&request.workspace_id)
        .await
        .map_err(api_error)?
        .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, "unknown workspace".to_string()))?;
    let token = request.token.unwrap_or_else(generate_token);
    let executor = state
        .control
        .register_executor(
            &token,
            request.machine_id.as_deref(),
            request.allocation_mode,
            request.capabilities.unwrap_or_default(),
        )
        .await
        .map_err(api_error)?;
    Ok(Json(ExecutorRegistrationResponse { executor, token }))
}

async fn list_executors(
    State(state): State<RemoteHttpState>,
    headers: HeaderMap,
) -> ApiResult<Json<Vec<ExecutorRecord>>> {
    authorize(&state, &headers)?;
    let executors = state.control.list_executors().await.map_err(api_error)?;
    Ok(Json(executors))
}

#[derive(Deserialize)]
struct CommandCreateRequest {
    op: String,
    idempotency_key: String,
    #[serde(default)]
    payload: Value,
}

async fn create_command(
    State(state): State<RemoteHttpState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(request): Json<CommandCreateRequest>,
) -> ApiResult<Json<AllocatorCommandRecord>> {
    authorize(&state, &headers)?;
    let _mutation = state.control.mutation_lock.clone().lock_owned().await;
    if request.op == "ensure" {
        ensure_session_idle(
            &state,
            request
                .payload
                .get("session_id")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        )
        .await?;
    }
    if let Some(existing) = state
        .control
        .command_by_key(&id, &request.idempotency_key)
        .await
        .map_err(api_error)?
    {
        return Ok(Json(existing));
    }
    let mut payload = request.payload;
    let mut ensured_command = None;
    if request.op == "ensure" {
        let machine_id = payload
            .pointer("/machine/id")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                ApiError(
                    StatusCode::BAD_REQUEST,
                    "ensure requires machine.id".to_string(),
                )
            })?
            .to_string();
        let workspace_id = payload
            .pointer("/workspace/id")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                ApiError(
                    StatusCode::BAD_REQUEST,
                    "ensure requires workspace.id".to_string(),
                )
            })?
            .to_string();
        let session_id = payload
            .get("session_id")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                ApiError(
                    StatusCode::BAD_REQUEST,
                    "ensure requires session_id".to_string(),
                )
            })?
            .to_string();
        let control_url = payload
            .get("control_url")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                ApiError(
                    StatusCode::BAD_REQUEST,
                    "ensure requires control_url".to_string(),
                )
            })?
            .to_string();
        state
            .control
            .allocator(&id)
            .await
            .map_err(api_error)?
            .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, "unknown allocator".to_string()))?;
        let machine = state
            .control
            .machine(&machine_id)
            .await
            .map_err(api_error)?
            .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, "unknown machine".to_string()))?;
        if machine.allocator_id != id {
            return Err(ApiError(
                StatusCode::BAD_REQUEST,
                "machine belongs to another allocator".to_string(),
            ));
        }
        let workspace = state
            .control
            .workspace(&workspace_id)
            .await
            .map_err(api_error)?
            .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, "unknown workspace".to_string()))?;
        if workspace
            .machine_id
            .as_deref()
            .is_some_and(|id| id != machine_id.as_str())
        {
            return Err(ApiError(
                StatusCode::BAD_REQUEST,
                "workspace belongs to another machine".to_string(),
            ));
        }
        payload["machine"] = json!({
            "id": machine.id,
            "external_id": machine.external_id,
            "state": machine.state,
            "spec": machine.spec,
            "labels": machine.labels
        });
        payload["workspace"] = json!({
            "id": workspace.id,
            "external_ref": workspace.external_ref,
            "state": workspace.state,
            "spec": workspace.spec
        });
        let command_id = Uuid::now_v7().simple().to_string();
        let executor_id = Uuid::now_v7().simple().to_string();
        let token_hash = state.control.executor_token_hash(&command_id, &executor_id);
        payload["executor"] = json!({
            "id": executor_id,
            "control_url": control_url,
            "session_id": session_id,
            "workspace_id": workspace_id
        });
        let (command, _) = state
            .control
            .create_allocated_executor_command(AllocatedExecutorCommand {
                allocator_id: &id,
                command_id: &command_id,
                executor_id: &executor_id,
                idempotency_key: &request.idempotency_key,
                payload: payload.clone(),
                token_hash: &token_hash,
                machine_id: &machine_id,
                workspace_id: &workspace_id,
                session_id: &session_id,
                capabilities: vec![
                    "read".to_string(),
                    "write".to_string(),
                    "edit".to_string(),
                    "bash".to_string(),
                    "grep".to_string(),
                    "semantic_search".to_string(),
                    "apply_patch".to_string(),
                ],
            })
            .await
            .map_err(api_error)?;
        ensured_command = Some(command);
    }
    let command = if let Some(command) = ensured_command {
        command
    } else {
        state
            .control
            .create_command(&id, &request.idempotency_key, &request.op, payload)
            .await
            .map_err(api_error)?
            .0
    };
    Ok(Json(command))
}

async fn list_commands(
    State(state): State<RemoteHttpState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<Json<Vec<AllocatorCommandRecord>>> {
    authorize(&state, &headers)?;
    let commands = state.control.list_commands(&id).await.map_err(api_error)?;
    Ok(Json(commands))
}

async fn session_executor(
    State(state): State<RemoteHttpState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<Json<SessionBindingRecord>> {
    authorize(&state, &headers)?;
    let binding = state
        .control
        .binding_for_session(&id)
        .await
        .map_err(api_error)?
        .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, "session has no executor".to_string()))?;
    Ok(Json(binding))
}

#[derive(Deserialize)]
struct BindExecutorRequest {
    executor_id: String,
    workspace_id: String,
}

async fn bind_session_executor(
    State(state): State<RemoteHttpState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(request): Json<BindExecutorRequest>,
) -> ApiResult<Json<SessionBindingRecord>> {
    authorize(&state, &headers)?;
    let _mutation = state.control.mutation_lock.clone().lock_owned().await;
    ensure_session_idle(&state, &id).await?;
    state
        .control
        .executor(&request.executor_id)
        .await
        .map_err(api_error)?
        .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, "unknown executor".to_string()))?;
    if state
        .control
        .hub
        .executor_online(&request.executor_id)
        .await
    {
        return Err(conflict("executor must be offline before binding"));
    }
    let binding = state
        .control
        .bind_session(&id, &request.executor_id, &request.workspace_id)
        .await
        .map_err(api_error)?;
    Ok(Json(binding))
}

async fn unbind_session_executor(
    State(state): State<RemoteHttpState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<Json<serde_json::Value>> {
    authorize(&state, &headers)?;
    let _mutation = state.control.mutation_lock.clone().lock_owned().await;
    ensure_session_idle(&state, &id).await?;
    if let Some(binding) = state
        .control
        .binding_for_session(&id)
        .await
        .map_err(api_error)?
        && state
            .control
            .hub
            .executor_online(&binding.executor_id)
            .await
    {
        return Err(conflict("executor must be offline before unbinding"));
    }
    let removed = state.control.unbind_session(&id).await.map_err(api_error)?;
    Ok(Json(serde_json::json!({"session": id, "removed": removed})))
}

async fn ensure_session_idle(state: &RemoteHttpState, session_id: &str) -> ApiResult<()> {
    if let Some(handle) = state.host.active_session(session_id).await
        && handle.status().await == AgentStatus::Running
    {
        return Err(conflict(
            "cannot change executor while the session is running",
        ));
    }
    Ok(())
}

fn generate_token() -> String {
    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}
