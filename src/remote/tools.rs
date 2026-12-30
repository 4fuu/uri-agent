use crate::plugin::{ModelTool, ModelToolDescriptor, ModelToolOutput};
use crate::remote::store::ControlPlane;
use anyhow::{Result, bail};
use async_trait::async_trait;
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

pub const WORKSPACE_TOOLS: &[&str] = &[
    "read",
    "write",
    "write_binary",
    "edit",
    "bash",
    "grep",
    #[cfg(feature = "retrieval")]
    "semantic_search",
    "apply_patch",
];

pub struct RemoteTool {
    local: Arc<dyn ModelTool>,
    session_id: String,
    control: Arc<ControlPlane>,
}

impl RemoteTool {
    pub fn new(local: Arc<dyn ModelTool>, session_id: &str, control: Arc<ControlPlane>) -> Self {
        Self {
            local,
            session_id: session_id.to_string(),
            control,
        }
    }
}

#[async_trait]
impl ModelTool for RemoteTool {
    fn descriptor(&self) -> ModelToolDescriptor {
        self.local.descriptor()
    }

    async fn execute(&self, arguments: &Value) -> Result<ModelToolOutput> {
        self.execute_cancellable(arguments, &CancellationToken::new())
            .await
    }

    async fn execute_cancellable(
        &self,
        arguments: &Value,
        cancel: &CancellationToken,
    ) -> Result<ModelToolOutput> {
        let Some(binding) = self.control.binding_for_session(&self.session_id).await? else {
            return self.local.execute_cancellable(arguments, cancel).await;
        };
        if binding.state != "online" {
            bail!("session executor is {}", binding.state);
        }
        if !self.control.hub.executor_online(&binding.executor_id).await {
            bail!("session executor is offline");
        }
        let output = self
            .control
            .hub
            .call_tool(
                &binding.executor_id,
                binding.binding_generation,
                self.local.descriptor().name.as_str(),
                arguments.clone(),
                Duration::from_secs(600),
                cancel,
            )
            .await?;
        Ok(ModelToolOutput::with_images(output.output, output.images))
    }
}
