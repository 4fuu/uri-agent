use crate::builtins;
use crate::config::AgentEnvironment;
use crate::plugin::{ModelToolRegistry, PluginHost};
use crate::remote::protocol::{
    ExecutorClientMessage, ExecutorServerMessage, PROTOCOL_VERSION, normalize_remote_cwd,
};
use anyhow::{Context, Result, bail};
use futures_util::{SinkExt, StreamExt};
use reqwest::Url;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;

pub async fn run(control_url: &str, token: &str, root: &Path) -> Result<()> {
    let root = if root.is_absolute() {
        root.to_path_buf()
    } else {
        std::env::current_dir()?.join(root)
    };
    let cwd = root
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("executor cwd is not valid UTF-8"))?;
    let cwd = normalize_remote_cwd(cwd)?;
    let metadata = tokio::fs::metadata(&cwd)
        .await
        .context("executor cwd is unavailable")?;
    if !metadata.is_dir() {
        bail!("executor cwd is not a directory");
    }
    let root = PathBuf::from(&cwd);

    let plugins = builtins::workspace_plugins(&root);
    let mut tools = ModelToolRegistry::new();
    plugins.install(&mut PluginHost::new(
        &mut tools,
        Arc::new(AgentEnvironment::in_memory()),
    ))?;
    crate::builtins::register_hidden_tools(&mut tools, &root)?;
    let tools = Arc::new(tools);

    let url = websocket_url(control_url, "/v1/executor/ws")?;
    let (mut socket, _) = tokio_tungstenite::connect_async(url.as_str())
        .await
        .context("cannot connect executor WSS")?;
    let hello = ExecutorClientMessage::Hello {
        version: PROTOCOL_VERSION,
        token: token.to_string(),
        executor_id: None,
        cwd,
        capabilities: vec![
            "read".to_string(),
            "write".to_string(),
            "write_binary".to_string(),
            "edit".to_string(),
            "bash".to_string(),
            "grep".to_string(),
            "semantic_search".to_string(),
            "apply_patch".to_string(),
        ],
    };
    socket
        .send(Message::Text(serde_json::to_string(&hello)?.into()))
        .await?;
    let ack = socket
        .next()
        .await
        .context("executor closed before hello ack")??;
    match serde_json::from_str::<ExecutorServerMessage>(message_text(&ack)?)? {
        ExecutorServerMessage::HelloAck { version, .. } if version == PROTOCOL_VERSION => {}
        ExecutorServerMessage::Error { message } => bail!("executor handshake failed: {message}"),
        _ => bail!("unexpected executor hello response"),
    }

    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<ExecutorClientMessage>();
    let mut cancellations =
        HashMap::<String, (CancellationToken, tokio::task::JoinHandle<()>)>::new();
    loop {
        tokio::select! {
            message = socket.next() => {
                let Some(message) = message else { break };
                let message = message?;
                if message.is_close() {
                    break;
                }
                if message.is_ping() || message.is_pong() {
                    continue;
                }
                let server: ExecutorServerMessage = serde_json::from_str(message_text(&message)?)?;
                match server {
                    ExecutorServerMessage::ToolCall {
                        request_id,
                        binding_generation,
                        tool,
                        arguments,
                        deadline_ms,
                    } => {
                        let cancel = CancellationToken::new();
                        let task_cancel = cancel.clone();
                        let task_tools = tools.clone();
                        let task_tx = out_tx.clone();
                        let task_request = request_id.clone();
                        let handle = tokio::spawn(async move {
                            let result = tokio::time::timeout(
                                Duration::from_millis(deadline_ms),
                                task_tools.dispatch_remote(&tool, &arguments, &task_cancel),
                            )
                            .await;
                            let response = match result {
                                Ok(Ok(output)) => {
                                    let (output, images) = output.into_parts();
                                    ExecutorClientMessage::ToolResult {
                                        request_id: task_request,
                                        binding_generation,
                                        output,
                                        images,
                                        failed: false,
                                        outcome_unknown: false,
                                    }
                                }
                                Ok(Err(error)) => ExecutorClientMessage::ToolResult {
                                    request_id: task_request,
                                    binding_generation,
                                    output: format!("{error:#}"),
                                    images: Vec::new(),
                                    failed: true,
                                    outcome_unknown: false,
                                },
                                Err(_) => ExecutorClientMessage::ToolResult {
                                    request_id: task_request,
                                    binding_generation,
                                    output: "remote tool timed out".to_string(),
                                    images: Vec::new(),
                                    failed: true,
                                    outcome_unknown: true,
                                },
                            };
                            let _ = task_tx.send(response);
                        });
                        cancellations.insert(request_id.clone(), (cancel, handle));
                    }
                    ExecutorServerMessage::ToolCancel {
                        request_id,
                        ..
                    } => {
                        if let Some((cancel, handle)) = cancellations.remove(&request_id) {
                            cancel.cancel();
                            handle.abort();
                        }
                    }
                    ExecutorServerMessage::Error { message } => {
                        bail!("executor server error: {message}")
                    }
                    ExecutorServerMessage::HelloAck { .. } | ExecutorServerMessage::Ping { .. } => {}
                }
            }
            outgoing = out_rx.recv() => {
                let Some(outgoing) = outgoing else { break };
                if let ExecutorClientMessage::ToolResult { request_id, .. } = &outgoing {
                    cancellations.remove(request_id);
                }
                socket
                    .send(Message::Text(serde_json::to_string(&outgoing)?.into()))
                    .await?;
            }
        }
    }
    for (_, (cancel, handle)) in cancellations {
        cancel.cancel();
        handle.abort();
    }
    Ok(())
}

fn websocket_url(control_url: &str, path: &str) -> Result<Url> {
    let mut url = Url::parse(control_url).context("invalid control URL")?;
    match url.scheme() {
        "http" => url
            .set_scheme("ws")
            .map_err(|_| anyhow::anyhow!("cannot set ws scheme"))?,
        "https" => url
            .set_scheme("wss")
            .map_err(|_| anyhow::anyhow!("cannot set wss scheme"))?,
        "ws" | "wss" => {}
        other => bail!("unsupported control URL scheme {other}"),
    }
    url.set_path(path);
    url.set_query(None);
    url.set_fragment(None);
    Ok(url)
}

fn message_text(message: &Message) -> Result<&str> {
    match message {
        Message::Text(text) => Ok(text),
        Message::Binary(bytes) => std::str::from_utf8(bytes).context("WSS message is not UTF-8"),
        _ => bail!("unexpected WSS message"),
    }
}
