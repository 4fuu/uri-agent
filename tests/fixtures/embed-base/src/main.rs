use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use serde_json::{Value, json};
use uat_core::context_meter::{
    RolloverSettings, context_usage, estimate_text_tokens, should_rollover_usage,
};
use uat_core::model::{
    AssistantContent, FinishReason, ModelBackend, ModelDelta, ModelFailure, ModelFailureKind,
    ModelRequest, ModelResponse, model_failure_kind,
};
use uat_core::plugin::{ModelTool, ModelToolDescriptor, ModelToolOutput};
use uat_core::tools::standard_tool_registry;

struct AddTool;

#[async_trait]
impl ModelTool for AddTool {
    fn descriptor(&self) -> ModelToolDescriptor {
        ModelToolDescriptor {
            name: "add".to_string(),
            description: "Add two integers and return their sum.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "a": {"type": "integer"},
                    "b": {"type": "integer"}
                },
                "required": ["a", "b"],
                "additionalProperties": false
            }),
        }
    }

    async fn execute(&self, arguments: &Value) -> Result<ModelToolOutput> {
        let a = arguments["a"].as_i64().context("missing integer a")?;
        let b = arguments["b"].as_i64().context("missing integer b")?;
        Ok(ModelToolOutput::new((a + b).to_string()))
    }
}

struct StubBackend;

#[async_trait]
impl ModelBackend for StubBackend {
    async fn complete(
        &self,
        request: ModelRequest,
        deltas: tokio::sync::mpsc::UnboundedSender<ModelDelta>,
    ) -> Result<ModelResponse> {
        let summary = format!("received {} history items", request.history.len());
        let _ = deltas.send(ModelDelta::Text(summary.clone()));
        Ok(ModelResponse {
            content: vec![AssistantContent::text(summary)],
            usage: None,
            context_tokens: None,
            finish_reason: Some(FinishReason::Stop),
        })
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let dir = tempfile::tempdir()?;
    std::fs::write(dir.path().join("hello.txt"), "hello from embed-base")?;

    let mut registry = standard_tool_registry(dir.path())?;
    registry.register(AddTool)?;
    registry.select(Some(&[
        "read".to_string(),
        "bash".to_string(),
        "add".to_string(),
    ]))?;

    let read = registry
        .dispatch("read", &json!({"path": "hello.txt"}))
        .await?;
    if !read.text().contains("hello from embed-base") {
        bail!("unexpected read output: {}", read.text());
    }

    let sum = registry.dispatch("add", &json!({"a": 40, "b": 2})).await?;
    if sum.text() != "42" {
        bail!("unexpected add output: {}", sum.text());
    }

    let backend = StubBackend;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let response = backend
        .complete(ModelRequest::new("system", Vec::new()), tx)
        .await?;
    let delta = rx.try_recv()?;
    if !delta_text(&delta).contains("received 0") || response.content.is_empty() {
        bail!("unexpected backend response");
    }

    let classified: anyhow::Error =
        ModelFailure::new(ModelFailureKind::RateLimit, "custom backend busy").into();
    if model_failure_kind(&classified) != Some(ModelFailureKind::RateLimit) {
        bail!("ModelFailure::new was not classified by model_failure_kind");
    }

    let tokens = estimate_text_tokens("hello world");
    let usage = context_usage("system", &[], &[], None, false);
    let rollover = should_rollover_usage(usage.tokens, 32_000, RolloverSettings::default());
    if tokens == 0 || rollover {
        bail!("unexpected context meter output");
    }

    println!("embed-base OK: sum={} tokens={tokens}", sum.text());
    Ok(())
}

fn delta_text(delta: &ModelDelta) -> &str {
    match delta {
        ModelDelta::Text(text) | ModelDelta::Reasoning(text) | ModelDelta::ToolCall(text) => text,
    }
}
