use crate::remote::store::{
    AllocatorCommandRecord, AllocatorRecord, ControlPlane, ExecutorRecord, SessionBindingRecord,
};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header::AUTHORIZATION};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde::Deserialize;
use std::sync::Arc;
use uuid::Uuid;

#[derive(Clone)]
pub struct RemoteHttpState {
    pub control: Arc<ControlPlane>,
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
            .route("/v1/allocators/{id}/commands", get(list_commands))
            .route("/v1/executors", get(list_executors))
            .route("/v1/sessions/{id}/executor", get(session_executor))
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

async fn list_executors(
    State(state): State<RemoteHttpState>,
    headers: HeaderMap,
) -> ApiResult<Json<Vec<ExecutorRecord>>> {
    authorize(&state, &headers)?;
    let executors = state.control.list_executors().await.map_err(api_error)?;
    Ok(Json(executors))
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

fn generate_token() -> String {
    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}
