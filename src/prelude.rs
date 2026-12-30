#[cfg(feature = "agent")]
pub use crate::agent::{
    AgentHandle, AgentHost, AgentPrompt, AgentSpec, AgentStatus, CapabilitySelection,
    PromptContent, SubmitKind, SystemPromptSelection,
};
#[cfg(feature = "model")]
pub use crate::catalog::ThinkingLevel;
#[cfg(feature = "code-exec")]
pub use crate::code_exec::CodeExecTool;
pub use crate::context_meter::{
    ContextAccuracy, ContextUsage, RolloverSettings, context_usage, estimate_request_tokens,
    estimate_text_tokens, estimate_tokens, should_rollover_usage,
};
pub use crate::environment::AgentEnvironment;
#[cfg(feature = "model")]
pub use crate::model::configured_backend;
pub use crate::model::{ModelBackend, ModelDelta, ModelRequest, ModelResponse};
pub use crate::plugin::{
    ModelTool, ModelToolDescriptor, ModelToolImage, ModelToolOutput, ModelToolRegistry, Plugin,
    PluginHost, PluginRegistry, StartupContribution, ToolCatalog, ToolCatalogCall,
    ToolCatalogEntry, ToolCatalogSource,
};
