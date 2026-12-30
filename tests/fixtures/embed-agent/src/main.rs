use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use uat_core::agent::{AgentHost, AgentSpec, TurnOutcome};
use uat_core::catalog::ModelLimits;
use uat_core::model::{
    AssistantContent, FinishReason, Message, ModelBackend, ModelDelta, ModelRequest, ModelResponse,
    ToolCall, ToolCallId, ToolFunction,
};
use uat_core::plugin::{ModelTool, ModelToolDescriptor, ModelToolOutput, Plugin, PluginHost};

struct CountPlugin;

#[async_trait]
impl ModelTool for CountPlugin {
    fn descriptor(&self) -> ModelToolDescriptor {
        ModelToolDescriptor {
            name: "count_letters".to_string(),
            description: "Count letters in text.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {"text": {"type": "string"}},
                "required": ["text"],
                "additionalProperties": false
            }),
        }
    }

    async fn execute(&self, arguments: &Value) -> Result<ModelToolOutput> {
        let count = arguments["text"]
            .as_str()
            .context("text must be a string")?
            .chars()
            .count();
        Ok(ModelToolOutput::new(count.to_string()))
    }
}

impl Plugin for CountPlugin {
    fn model_tool_descriptors(&self) -> Vec<ModelToolDescriptor> {
        vec![self.descriptor()]
    }

    fn register(&self, host: &mut PluginHost<'_>) -> Result<()> {
        host.model_tools.register(CountPlugin)
    }
}

struct ScriptedBackend {
    responses: Mutex<VecDeque<ModelResponse>>,
    requests: Arc<Mutex<Vec<Vec<Message>>>>,
}

#[async_trait]
impl ModelBackend for ScriptedBackend {
    async fn complete(
        &self,
        request: ModelRequest,
        _: mpsc::UnboundedSender<ModelDelta>,
    ) -> Result<ModelResponse> {
        self.requests.lock().unwrap().push(request.history);
        self.responses
            .lock()
            .unwrap()
            .pop_front()
            .context("scripted backend ran out of responses")
    }
}

fn tool_response(id: &str, name: &str, arguments: Value) -> ModelResponse {
    ModelResponse {
        content: vec![AssistantContent::ToolCall(ToolCall::new(
            ToolCallId::new(id).expect("valid tool call id"),
            ToolFunction::new(name.to_string(), arguments),
        ))],
        usage: None,
        context_tokens: None,
        finish_reason: Some(FinishReason::ToolCalls),
    }
}

fn text_response(text: &str) -> ModelResponse {
    ModelResponse {
        content: vec![AssistantContent::text(text)],
        usage: None,
        context_tokens: None,
        finish_reason: Some(FinishReason::Stop),
    }
}

fn spec(cwd: &std::path::Path) -> AgentSpec {
    AgentSpec::root("fixture", "scripted", Default::default(), cwd)
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let project = tempfile::tempdir()?;
    let cwd = project.path().canonicalize()?;
    std::fs::write(cwd.join("hello.txt"), "u a t")?;
    let storage = tempfile::tempdir()?;
    let data = storage.path().join("app-data");
    let requests = Arc::new(Mutex::new(Vec::new()));

    let first_backend = Arc::new(ScriptedBackend {
        responses: Mutex::new(VecDeque::from([
            tool_response(
                "call-script",
                "code_exec",
                json!({"code": "const content = read(\"hello.txt\"); text(content);"}),
            ),
            tool_response(
                "call-plugin",
                "count_letters",
                json!({"text": "u a t".to_string()}),
            ),
            text_response("turn-one-finished"),
        ])),
        requests: Arc::clone(&requests),
    });

    let host = AgentHost::builder()
        .working_directory(&cwd)
        .data_directory(&data)
        .model_backend(first_backend, ModelLimits::default())
        .plugin(CountPlugin)
        .mcp(false)
        .local_tools_only(true)
        .build()
        .await?;

    let handle = host.open_root(None, spec(&cwd)).await?;
    let turn = handle.run_turn("start").await?;
    if turn.outcome != TurnOutcome::Completed || turn.text.as_deref() != Some("turn-one-finished") {
        bail!("unexpected first turn result: {turn:?}");
    }
    if turn.session_id != handle.session_id() {
        bail!("turn result session_id mismatch");
    }
    let session_id = handle.session_id().to_string();
    handle.close().await;
    drop(handle);
    drop(host);

    let resumed_backend = Arc::new(ScriptedBackend {
        responses: Mutex::new(VecDeque::from([text_response("turn-two-resumed")])),
        requests: Arc::clone(&requests),
    });
    let host2 = AgentHost::builder()
        .working_directory(&cwd)
        .data_directory(&data)
        .model_backend(resumed_backend, ModelLimits::default())
        .plugin(CountPlugin)
        .mcp(false)
        .local_tools_only(true)
        .build()
        .await?;
    assert!(host2.session_database_path().is_file());
    let listed = host2.sessions().await?;
    if !listed.iter().any(|summary| summary.id == session_id) {
        bail!("session not listed in isolated data directory");
    }

    let resumed = host2.open_root(Some(&session_id), spec(&cwd)).await?;
    let turn2 = resumed.run_turn("continue").await?;
    if turn2.text.as_deref() != Some("turn-two-resumed") {
        bail!("unexpected resumed turn result: {turn2:?}");
    }
    resumed.close().await;

    let all_requests = requests.lock().unwrap();
    let last_history = serde_json::to_string(all_requests.last().context("backend never called")?)?;
    if !last_history.contains("turn-one-finished") || !last_history.contains("count_letters") {
        bail!("resumed history is missing earlier turns: {last_history}");
    }

    println!(
        "embed-agent OK: agent+code_exec on current_thread, custom plugin, isolated SQLite resume"
    );
    Ok(())
}
