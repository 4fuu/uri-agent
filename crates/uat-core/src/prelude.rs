#[cfg(feature = "agent")]
pub use crate::agent::{
    AgentHandle, AgentHost, AgentHostBuilder, AgentPrompt, AgentSpec, AgentStatus,
    CapabilitySelection, PromptContent, SubmitKind, SystemPromptSelection, TurnOutcome, TurnResult,
};
#[cfg(feature = "model")]
pub use crate::catalog::{ModelLimits, ThinkingLevel};
#[cfg(feature = "code-exec")]
pub use crate::code_exec::{CodeExecRunner, CodeExecRunnerBuilder, CodeExecTool};
pub use crate::context_meter::{
    ContextAccuracy, ContextUsage, RolloverSettings, context_usage, estimate_request_tokens,
    estimate_text_tokens, estimate_tokens, should_rollover_usage,
};
pub use crate::environment::AgentEnvironment;
#[cfg(feature = "model")]
pub use crate::model::{DirectModelBackend, DirectModelBuilder, configured_backend};
pub use crate::model::{
    ModelBackend, ModelDelta, ModelFailure, ModelFailureKind, ModelFailurePhase, ModelRequest,
    ModelResponse, model_failure, model_failure_kind,
};
#[cfg(feature = "agent")]
pub use crate::plugin::ToolAuthorization;
pub use crate::plugin::{
    ModelTool, ModelToolDescriptor, ModelToolImage, ModelToolOutput, ModelToolRegistry, Plugin,
    PluginHost, PluginRegistry, StartupContribution, ToolCatalog, ToolCatalogCall,
    ToolCatalogEntry, ToolCatalogSource,
};
