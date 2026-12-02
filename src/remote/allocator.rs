use crate::remote::protocol::{
    AdapterResponse, AllocatorClientMessage, AllocatorServerMessage, MachineRegistration,
    PROTOCOL_VERSION,
};
use anyhow::{Context, Result, bail};
use futures_util::{SinkExt, StreamExt};
use reqwest::Url;
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio_tungstenite::tungstenite::Message;

pub async fn connect(
    control_url: &str,
    allocator_token: &str,
    adapter: &str,
    adapter_args: &[String],
) -> Result<()> {
    let url = websocket_url(control_url, "/v1/allocator/ws")?;
    let (mut socket, _) = tokio_tungstenite::connect_async(url.as_str())
        .await
        .context("cannot connect allocator WSS")?;
    let hello = AllocatorClientMessage::Hello {
        version: PROTOCOL_VERSION,
        token: allocator_token.to_string(),
        name: None,
        capabilities: vec![
            "ensure".to_string(),
            "sleep".to_string(),
            "stop".to_string(),
            "destroy".to_string(),
            "executor.ensure".to_string(),
        ],
    };
    socket
        .send(Message::Text(serde_json::to_string(&hello)?.into()))
        .await?;
    let ack = socket
        .next()
        .await
        .context("allocator closed before hello ack")??;
    match serde_json::from_str::<AllocatorServerMessage>(message_text(&ack)?)? {
        AllocatorServerMessage::HelloAck { version, .. } if version == PROTOCOL_VERSION => {}
        AllocatorServerMessage::Error { message } => bail!("allocator handshake failed: {message}"),
        _ => bail!("unexpected allocator hello response"),
    }

    let mut command = Command::new(adapter);
    command.args(adapter_args);
    crate::process::sanitize_command_environment(&mut command);
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("cannot start allocator adapter {adapter}"))?;
    let mut adapter_stdin = child.stdin.take().context("adapter stdin is unavailable")?;
    let adapter_stdout = child
        .stdout
        .take()
        .context("adapter stdout is unavailable")?;
    let mut adapter_lines = BufReader::new(adapter_stdout).lines();

    let describe = serde_json::json!({
        "command_id": "describe",
        "idempotency_key": "describe",
        "op": "describe",
        "options": {}
    });
    let mut describe_line = serde_json::to_string(&describe)?;
    describe_line.push('\n');
    adapter_stdin.write_all(describe_line.as_bytes()).await?;
    adapter_stdin.flush().await?;
    let describe_response = adapter_lines
        .next_line()
        .await?
        .context("allocator adapter closed during describe")?;
    let describe_response: AdapterResponse = serde_json::from_str(&describe_response)
        .context("invalid allocator adapter describe response")?;
    if !describe_response.ok {
        bail!(
            "allocator adapter describe failed: {}",
            describe_response
                .error
                .unwrap_or_else(|| "unknown error".to_string())
        );
    }
    if let Some(machines) = describe_response
        .result
        .and_then(|result| result.get("machines").cloned())
    {
        let machines: Vec<MachineRegistration> = serde_json::from_value(machines)
            .context("allocator adapter returned invalid machine list")?;
        for machine in machines {
            socket
                .send(Message::Text(
                    serde_json::to_string(&AllocatorClientMessage::MachineRegister { machine })?
                        .into(),
                ))
                .await?;
        }
    }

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
                let server: AllocatorServerMessage = serde_json::from_str(message_text(&message)?)?;
                match server {
                    AllocatorServerMessage::Command { command } => {
                        let mut line = serde_json::to_string(&command)?;
                        line.push('\n');
                        adapter_stdin.write_all(line.as_bytes()).await?;
                        adapter_stdin.flush().await?;
                    }
                    AllocatorServerMessage::Error { message } => {
                        bail!("allocator server error: {message}")
                    }
                    AllocatorServerMessage::HelloAck { .. } | AllocatorServerMessage::Ping { .. } => {}
                }
            }
            line = adapter_lines.next_line() => {
                let line = line?.context("allocator adapter stdout closed")?;
                let response: AdapterResponse = serde_json::from_str(&line)
                    .with_context(|| format!("invalid allocator adapter response: {line}"))?;
                let message = AllocatorClientMessage::CommandResult {
                    command_id: response.command_id,
                    ok: response.ok,
                    state: response.state,
                    result: response.result,
                    error: response.error,
                };
                socket
                    .send(Message::Text(serde_json::to_string(&message)?.into()))
                    .await?;
            }
        }
    }
    let _ = child.start_kill();
    let _ = child.wait().await;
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
