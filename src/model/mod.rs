//! Model contracts and provider facade.
//!
//! Provider HTTP integration and request compatibility are implemented by the
//! Rig backend. Provider-owned security or transport boundaries live in their
//! own modules; Cloudflare AI Gateway, Codex, and experimental Antigravity
//! remain private implementation details of this facade.

#[cfg(feature = "model")]
mod antigravity;
#[cfg(feature = "model")]
mod cloudflare;
#[cfg(feature = "model")]
mod codex_websocket;
#[cfg(feature = "model")]
pub mod direct;
mod failure;
#[cfg(feature = "model")]
mod pi_messages;
#[cfg(feature = "model")]
mod request_transform;
#[cfg(any(feature = "agent", all(test, feature = "model")))]
mod retry;
#[cfg(feature = "model")]
mod rig_backend;
#[cfg(feature = "model")]
mod workbuddy;

#[cfg(feature = "model")]
use crate::catalog::{CatalogModel, ModelCatalog, ModelLimits, ThinkingLevel};
#[cfg(feature = "model")]
use crate::config::{ActiveSettings, ConfigManager};
use anyhow::Result;
use async_trait::async_trait;
pub use rig;
pub use rig::completion::{CompletionError, FinishReason, ToolDefinition, Usage};
pub use rig::message::{
    AssistantContent, Message, ToolCall, ToolCallId, ToolFunction, ToolResultContent, UserContent,
};
#[cfg(feature = "model")]
use std::sync::Arc;
use tokio::sync::mpsc;

#[cfg(feature = "model")]
pub(crate) use crate::model::antigravity::{ensure_antigravity_version, generation_user_agent};
#[cfg(feature = "model")]
pub use direct::{DirectModelBackend, DirectModelBuilder};
pub use failure::{ModelFailure, ModelFailureKind, ModelFailurePhase};
#[cfg(feature = "agent")]
pub(crate) use failure::{looks_like_cerebras_bodyless_overflow, looks_like_context_overflow};
#[cfg(any(feature = "agent", all(test, feature = "model")))]
pub(crate) use retry::model_retry_policy;
#[cfg(feature = "agent")]
pub(crate) use retry::{model_retry_delay, model_retry_reason};

#[derive(Clone, Debug)]
pub enum ModelDelta {
    Text(String),
    Reasoning(String),
    ToolCall(String),
}

#[derive(Clone)]
pub struct ModelRequest {
    pub system: String,
    pub history: Vec<Message>,
    pub tools: Vec<ToolDefinition>,
    pub estimated_context: usize,
    pub max_output_tokens: Option<usize>,
}

impl ModelRequest {
    pub fn new(system: impl Into<String>, history: Vec<Message>) -> Self {
        let system = system.into();
        let estimated_context = crate::context_meter::estimate_tokens(&system, &history);
        Self {
            system,
            history,
            tools: Vec::new(),
            estimated_context,
            max_output_tokens: None,
        }
    }

    pub fn with_tools(mut self, tools: Vec<ToolDefinition>) -> Self {
        self.tools = tools;
        self.estimated_context =
            crate::context_meter::estimate_request_tokens(&self.system, &self.history, &self.tools);
        self
    }

    pub fn with_max_output_tokens(mut self, max: usize) -> Self {
        self.max_output_tokens = Some(max);
        self
    }
}

pub fn model_failure(error: &anyhow::Error) -> Option<&ModelFailure> {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<ModelFailure>())
}

pub fn model_failure_kind(error: &anyhow::Error) -> Option<ModelFailureKind> {
    model_failure(error).map(ModelFailure::kind)
}

pub struct ModelResponse {
    pub content: Vec<AssistantContent>,
    pub usage: Option<rig::completion::Usage>,
    pub context_tokens: Option<usize>,
    pub finish_reason: Option<FinishReason>,
}

#[async_trait]
pub trait ModelBackend: Send + Sync {
    async fn prepare(&self) -> Result<()> {
        Ok(())
    }

    async fn complete(
        &self,
        request: ModelRequest,
        deltas: mpsc::UnboundedSender<ModelDelta>,
    ) -> Result<ModelResponse>;

    fn accepts_image_input(&self) -> bool {
        false
    }

    fn desired_max_output_tokens(&self) -> usize {
        0
    }
}

#[cfg(feature = "model")]
pub async fn configured_backend(
    settings: &ActiveSettings,
    catalog: &ModelCatalog,
    session_id: Option<&str>,
    manager: Arc<ConfigManager>,
) -> Result<Option<(Arc<dyn ModelBackend>, ModelLimits)>> {
    if !settings.model_configured() || settings.api_key.is_none() {
        return Ok(None);
    }
    let model = settings.catalog_model(catalog).await.ok_or_else(|| {
        anyhow::anyhow!(
            "model {}/{} is not available in the runnable Pi catalog",
            settings.provider,
            settings.model
        )
    })?;
    let limits = model.limits();
    let backend: Arc<dyn ModelBackend> = if model.provider == cloudflare::PROVIDER {
        Arc::new(cloudflare::CloudflareBackend::new(
            model,
            settings.clone(),
            session_id,
            manager,
        ))
    } else if model.provider == workbuddy::PROVIDER {
        Arc::new(workbuddy::WorkBuddyBackend::new(
            model,
            settings.clone(),
            session_id,
            manager,
        ))
    } else if model.api == "pi-messages" {
        Arc::new(pi_messages::PiMessagesBackend::new(
            model,
            settings.clone(),
            session_id,
            manager,
        )?)
    } else {
        rig_backend::deferred_backend(model, settings.clone(), session_id, manager)
    };
    Ok(Some((backend, limits)))
}

#[cfg(feature = "model")]
pub(crate) fn clamp_thinking_level(
    model: &CatalogModel,
    requested: ThinkingLevel,
) -> ThinkingLevel {
    if model.supports_thinking_level(requested) {
        return requested;
    }
    let index = ThinkingLevel::ALL
        .iter()
        .position(|level| *level == requested)
        .unwrap_or_default();
    ThinkingLevel::ALL[index..]
        .iter()
        .copied()
        .find(|level| model.supports_thinking_level(*level))
        .or_else(|| {
            ThinkingLevel::ALL[..index]
                .iter()
                .rev()
                .copied()
                .find(|level| model.supports_thinking_level(*level))
        })
        .unwrap_or(ThinkingLevel::Off)
}

#[cfg(all(test, feature = "model"))]
mod tests;
