use crate::plugin::ModelToolImage;
use crate::remote::protocol::{ExecutorClientMessage, ExecutorServerMessage};
use anyhow::{Result, bail};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[derive(Default)]
pub struct RemoteHub {
    inner: Mutex<HubInner>,
}

#[derive(Default)]
struct HubInner {
    allocators: HashMap<String, mpsc::UnboundedSender<String>>,
    executors: HashMap<String, mpsc::UnboundedSender<String>>,
    pending_tools: HashMap<String, PendingToolCall>,
}

struct PendingToolCall {
    executor_id: String,
    sender: oneshot::Sender<ExecutorClientMessage>,
}

#[derive(Debug)]
pub struct RemoteToolOutput {
    pub output: String,
    pub images: Vec<ModelToolImage>,
}

impl RemoteHub {
    pub async fn register_allocator(
        &self,
        allocator_id: &str,
        sender: mpsc::UnboundedSender<String>,
    ) -> Result<()> {
        let mut inner = self.inner.lock().await;
        if inner.allocators.contains_key(allocator_id) {
            bail!("allocator is already connected");
        }
        inner.allocators.insert(allocator_id.to_string(), sender);
        Ok(())
    }

    pub async fn unregister_allocator(&self, allocator_id: &str) {
        self.inner.lock().await.allocators.remove(allocator_id);
    }

    pub async fn allocator_online(&self, allocator_id: &str) -> bool {
        self.inner
            .lock()
            .await
            .allocators
            .contains_key(allocator_id)
    }

    pub async fn register_executor(
        &self,
        executor_id: &str,
        sender: mpsc::UnboundedSender<String>,
    ) -> Result<()> {
        let mut inner = self.inner.lock().await;
        if inner.executors.contains_key(executor_id) {
            bail!("executor is already connected");
        }
        inner.executors.insert(executor_id.to_string(), sender);
        Ok(())
    }

    pub async fn unregister_executor(&self, executor_id: &str) {
        let mut inner = self.inner.lock().await;
        inner.executors.remove(executor_id);
        inner
            .pending_tools
            .retain(|_, pending| pending.executor_id != executor_id && !pending.sender.is_closed());
    }

    pub async fn executor_online(&self, executor_id: &str) -> bool {
        self.inner.lock().await.executors.contains_key(executor_id)
    }

    pub async fn send_executor(
        &self,
        executor_id: &str,
        message: &ExecutorServerMessage,
    ) -> Result<()> {
        let sender = self.inner.lock().await.executors.get(executor_id).cloned();
        let sender = sender.ok_or_else(|| anyhow::anyhow!("executor is offline"))?;
        let text = serde_json::to_string(message)?;
        sender
            .send(text)
            .map_err(|_| anyhow::anyhow!("executor connection closed"))
    }

    pub async fn call_tool(
        &self,
        executor_id: &str,
        binding_generation: i64,
        tool: &str,
        arguments: Value,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<RemoteToolOutput> {
        let request_id = Uuid::new_v4().simple().to_string();
        let (sender, receiver) = oneshot::channel();
        self.inner.lock().await.pending_tools.insert(
            request_id.clone(),
            PendingToolCall {
                executor_id: executor_id.to_string(),
                sender,
            },
        );
        let call = ExecutorServerMessage::ToolCall {
            request_id: request_id.clone(),
            binding_generation,
            tool: tool.to_string(),
            arguments,
            deadline_ms: timeout.as_millis().min(u64::MAX as u128) as u64,
        };
        if let Err(error) = self.send_executor(executor_id, &call).await {
            self.inner.lock().await.pending_tools.remove(&request_id);
            return Err(error);
        }
        tokio::select! {
            _ = cancel.cancelled() => {
                self.cancel_tool(executor_id, binding_generation, &request_id).await;
                bail!("remote tool call cancelled")
            }
            result = tokio::time::timeout(timeout, receiver) => {
                match result {
                    Ok(Ok(ExecutorClientMessage::ToolResult {
                        output,
                        images,
                        failed,
                        outcome_unknown,
                        ..
                    })) => {
                        if outcome_unknown {
                            bail!("remote tool outcome is unknown: {output}")
                        }
                        if failed {
                            bail!("remote tool failed: {output}")
                        }
                        Ok(RemoteToolOutput { output, images })
                    }
                    Ok(Ok(_)) => bail!("unexpected remote tool response"),
                    Ok(Err(_)) => bail!("remote tool response channel closed"),
                    Err(_) => {
                        self.cancel_tool(executor_id, binding_generation, &request_id).await;
                        bail!("remote tool call timed out")
                    }
                }
            }
        }
    }

    pub async fn resolve_tool_result(
        &self,
        request_id: &str,
        message: ExecutorClientMessage,
    ) -> bool {
        let pending = self.inner.lock().await.pending_tools.remove(request_id);
        if let Some(pending) = pending {
            pending.sender.send(message).is_ok()
        } else {
            false
        }
    }

    async fn cancel_tool(&self, executor_id: &str, binding_generation: i64, request_id: &str) {
        self.inner.lock().await.pending_tools.remove(request_id);
        let message = ExecutorServerMessage::ToolCancel {
            request_id: request_id.to_string(),
            binding_generation,
        };
        let _ = self.send_executor(executor_id, &message).await;
    }
}

pub type SharedRemoteHub = Arc<RemoteHub>;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn tool_calls_roundtrip_through_the_hub() {
        let hub = Arc::new(RemoteHub::default());
        let (sender, mut receiver) = mpsc::unbounded_channel();
        hub.register_executor("executor-1", sender).await.unwrap();
        let worker_hub = hub.clone();
        let worker = tokio::spawn(async move {
            let text = receiver.recv().await.unwrap();
            let message: ExecutorServerMessage = serde_json::from_str(&text).unwrap();
            let ExecutorServerMessage::ToolCall {
                request_id,
                binding_generation,
                ..
            } = message
            else {
                panic!("expected tool call");
            };
            worker_hub
                .resolve_tool_result(
                    &request_id,
                    ExecutorClientMessage::ToolResult {
                        request_id: request_id.clone(),
                        binding_generation,
                        output: "ok".to_string(),
                        images: Vec::new(),
                        failed: false,
                        outcome_unknown: false,
                    },
                )
                .await;
        });
        let output = hub
            .call_tool(
                "executor-1",
                1,
                "read",
                json!({"path": "a.txt"}),
                Duration::from_secs(1),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(output.output, "ok");
        worker.await.unwrap();
    }

    #[tokio::test]
    async fn tool_results_carry_images() {
        let hub = Arc::new(RemoteHub::default());
        let (sender, mut receiver) = mpsc::unbounded_channel();
        hub.register_executor("executor-1", sender).await.unwrap();
        let worker_hub = hub.clone();
        let worker = tokio::spawn(async move {
            let text = receiver.recv().await.unwrap();
            let message: ExecutorServerMessage = serde_json::from_str(&text).unwrap();
            let ExecutorServerMessage::ToolCall {
                request_id,
                binding_generation,
                ..
            } = message
            else {
                panic!("expected tool call");
            };
            worker_hub
                .resolve_tool_result(
                    &request_id,
                    ExecutorClientMessage::ToolResult {
                        request_id: request_id.clone(),
                        binding_generation,
                        output: "Read image".to_string(),
                        images: vec![ModelToolImage {
                            data: "aGVsbG8=".to_string(),
                            mime_type: "image/png".to_string(),
                        }],
                        failed: false,
                        outcome_unknown: false,
                    },
                )
                .await;
        });
        let output = hub
            .call_tool(
                "executor-1",
                1,
                "read",
                json!({"path": "pixel.png"}),
                Duration::from_secs(1),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(output.images.len(), 1);
        assert_eq!(output.images[0].mime_type, "image/png");
        worker.await.unwrap();
    }

    #[tokio::test]
    async fn disconnect_fails_pending_calls() {
        let hub = Arc::new(RemoteHub::default());
        let (sender, mut receiver) = mpsc::unbounded_channel();
        hub.register_executor("executor-1", sender).await.unwrap();
        let call_hub = hub.clone();
        let call = tokio::spawn(async move {
            call_hub
                .call_tool(
                    "executor-1",
                    1,
                    "bash",
                    json!({"command": "sleep 30"}),
                    Duration::from_secs(30),
                    &CancellationToken::new(),
                )
                .await
        });
        let _ = receiver.recv().await.unwrap();
        hub.unregister_executor("executor-1").await;
        let error = tokio::time::timeout(Duration::from_secs(1), call)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert!(error.to_string().contains("closed"));
    }

    #[tokio::test]
    async fn offline_executors_fail_without_falling_back() {
        let hub = RemoteHub::default();
        let error = hub
            .call_tool(
                "missing",
                1,
                "read",
                json!({"path": "a.txt"}),
                Duration::from_secs(1),
                &CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("offline"));
    }
}
