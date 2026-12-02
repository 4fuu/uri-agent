use crate::remote::protocol::{
    AdapterCommand, AllocatorClientMessage, AllocatorServerMessage, ExecutorClientMessage,
    ExecutorServerMessage, PROTOCOL_VERSION,
};
use crate::remote::store::{AllocatorCommandRecord, ControlPlane};
use anyhow::{Context, Result, bail};
use axum::extract::{
    State,
    ws::{Message, WebSocket, WebSocketUpgrade},
};
use axum::response::Response;
use futures_util::{SinkExt, StreamExt};
use serde::de::DeserializeOwned;
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

#[derive(Clone)]
pub struct SocketState {
    pub control: Arc<ControlPlane>,
}

pub async fn allocator_ws(State(state): State<SocketState>, upgrade: WebSocketUpgrade) -> Response {
    upgrade.on_upgrade(move |socket| async move {
        if let Err(error) = allocator_socket(state, socket).await {
            eprintln!("allocator connection closed: {error:#}");
        }
    })
}

pub async fn executor_ws(State(state): State<SocketState>, upgrade: WebSocketUpgrade) -> Response {
    upgrade.on_upgrade(move |socket| async move {
        if let Err(error) = executor_socket(state, socket).await {
            eprintln!("executor connection closed: {error:#}");
        }
    })
}

async fn allocator_socket(state: SocketState, socket: WebSocket) -> Result<()> {
    let (mut sink, mut stream) = socket.split();
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    let forward: JoinHandle<()> = tokio::spawn(async move {
        while let Some(text) = rx.recv().await {
            if sink.send(Message::Text(text.into())).await.is_err() {
                break;
            }
        }
    });

    let hello = tokio::time::timeout(Duration::from_secs(10), stream.next())
        .await
        .context("allocator hello timed out")?
        .context("allocator closed before hello")?;
    let allocator = match parse_message::<AllocatorClientMessage>(hello?)? {
        Incoming::Data(AllocatorClientMessage::Hello {
            version,
            token,
            name,
            capabilities,
        }) => {
            if version != PROTOCOL_VERSION {
                bail!("unsupported allocator protocol version {version}");
            }
            let allocator = state.control.authenticate_allocator(&token).await?;
            state.control.reset_sending_commands(&allocator.id).await?;
            if let Some(name) = name {
                let _ = name;
            }
            let _ = capabilities;
            allocator
        }
        _ => bail!("allocator first message must be hello"),
    };
    state
        .control
        .hub
        .register_allocator(&allocator.id, tx.clone())
        .await?;
    let ack = AllocatorServerMessage::HelloAck {
        allocator_id: allocator.id.clone(),
        version: PROTOCOL_VERSION,
    };
    if tx.send(serde_json::to_string(&ack)?).is_err() {
        drop(tx);
        state.control.hub.unregister_allocator(&allocator.id).await;
        let _ = state
            .control
            .touch_allocator(&allocator.id, "offline")
            .await;
        let _ = state.control.reset_sending_commands(&allocator.id).await;
        let _ = forward.await;
        bail!("allocator connection closed during hello ack");
    }

    let pump_control = state.control.clone();
    let pump_allocator = allocator.id.clone();
    let pump_tx = tx.clone();
    let pump = tokio::spawn(async move {
        loop {
            if pump_tx.is_closed() {
                break;
            }
            match pump_control.pending_commands(&pump_allocator).await {
                Ok(commands) => {
                    for command in commands {
                        if command.state != "pending" {
                            continue;
                        }
                        if pump_tx.is_closed() {
                            break;
                        }
                        let mut command_value = match adapter_command(&command) {
                            Ok(command) => match serde_json::to_value(command) {
                                Ok(value) => value,
                                Err(error) => {
                                    eprintln!("cannot serialize allocator command: {error:#}");
                                    continue;
                                }
                            },
                            Err(error) => {
                                eprintln!("cannot adapt allocator command: {error:#}");
                                continue;
                            }
                        };
                        if command.op == "ensure"
                            && let Some(executor_id) = command
                                .payload
                                .pointer("/executor/id")
                                .and_then(|value| value.as_str())
                        {
                            let token =
                                pump_control.executor_enrollment_token(&command.id, executor_id);
                            command_value["executor"]["token"] = json!(token);
                        }
                        if let Err(error) = pump_control.mark_command_sending(&command.id).await {
                            eprintln!("cannot mark allocator command sending: {error:#}");
                            continue;
                        }
                        let message = AllocatorServerMessage::Command {
                            command: command_value,
                        };
                        if pump_tx
                            .send(serde_json::to_string(&message).unwrap())
                            .is_err()
                        {
                            break;
                        }
                    }
                }
                Err(error) => {
                    eprintln!("cannot read allocator commands: {error:#}");
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    });

    let result = allocator_loop(&state, &allocator.id, &mut stream, &tx).await;
    pump.abort();
    drop(tx);
    state.control.hub.unregister_allocator(&allocator.id).await;
    let _ = state
        .control
        .touch_allocator(&allocator.id, "offline")
        .await;
    let _ = state.control.reset_sending_commands(&allocator.id).await;
    let _ = forward.await;
    result
}

async fn allocator_loop(
    state: &SocketState,
    allocator_id: &str,
    stream: &mut futures_util::stream::SplitStream<WebSocket>,
    tx: &mpsc::UnboundedSender<String>,
) -> Result<()> {
    while let Some(message) = stream.next().await {
        let message = message?;
        let message = match parse_message::<AllocatorClientMessage>(message)? {
            Incoming::Data(message) => message,
            Incoming::Ignore => continue,
            Incoming::Close => break,
        };
        match message {
            AllocatorClientMessage::Hello { .. } => bail!("duplicate allocator hello"),
            AllocatorClientMessage::MachineRegister { machine } => {
                state
                    .control
                    .register_machine_with_id(
                        allocator_id,
                        &machine.id,
                        machine.external_id.as_deref(),
                        &machine.state,
                        machine.spec,
                        machine.labels,
                    )
                    .await?;
            }
            AllocatorClientMessage::MachineReport {
                machine_id,
                state: machine_state,
                external_id,
                ..
            } => {
                state
                    .control
                    .update_machine(
                        allocator_id,
                        &machine_id,
                        &machine_state,
                        external_id.as_deref(),
                    )
                    .await?;
            }
            AllocatorClientMessage::CommandResult {
                command_id,
                ok,
                state: command_state,
                result,
                error,
            } => {
                state
                    .control
                    .finish_command_with_machine(
                        allocator_id,
                        &command_id,
                        ok,
                        command_state.as_deref(),
                        result,
                        error.as_deref(),
                    )
                    .await?;
            }
            AllocatorClientMessage::Pong { .. } => {}
        }
    }
    let _ = tx;
    Ok(())
}

async fn executor_socket(state: SocketState, socket: WebSocket) -> Result<()> {
    let (mut sink, mut stream) = socket.split();
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    let forward: JoinHandle<()> = tokio::spawn(async move {
        while let Some(text) = rx.recv().await {
            if sink.send(Message::Text(text.into())).await.is_err() {
                break;
            }
        }
    });

    let hello = tokio::time::timeout(Duration::from_secs(10), stream.next())
        .await
        .context("executor hello timed out")?
        .context("executor closed before hello")?;
    let (version, token, executor_id, machine_id, allocation_mode, workspace_id) =
        match parse_message::<ExecutorClientMessage>(hello?)? {
            Incoming::Data(ExecutorClientMessage::Hello {
                version,
                token,
                executor_id,
                machine_id,
                allocation_mode,
                workspace_id,
                ..
            }) => (
                version,
                token,
                executor_id,
                machine_id,
                allocation_mode,
                workspace_id,
            ),
            _ => bail!("executor first message must be hello"),
        };
    if version != PROTOCOL_VERSION {
        bail!("unsupported executor protocol version {version}");
    }
    let executor = state.control.authenticate_executor(&token).await?;
    if executor_id.is_some_and(|id| id != executor.id) {
        bail!("executor ID does not match its token");
    }
    if machine_id != executor.machine_id {
        bail!("executor machine does not match its enrollment");
    }
    if allocation_mode != executor.allocation_mode {
        bail!("executor allocation mode does not match its enrollment");
    }
    let mutation = state.control.mutation_lock.clone().lock_owned().await;
    let binding = state
        .control
        .binding_for_executor(&executor.id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("executor is not bound to a session"))?;
    if binding.workspace_id != workspace_id {
        drop(mutation);
        bail!("executor workspace does not match its session binding");
    }
    if let Err(error) = state
        .control
        .hub
        .register_executor(&executor.id, tx.clone())
        .await
    {
        drop(mutation);
        drop(tx);
        let _ = forward.await;
        return Err(error);
    }
    let online_result = async {
        state
            .control
            .set_executor_state(&executor.id, "online")
            .await?;
        state
            .control
            .set_binding_state(&binding.session_id, "online")
            .await?;
        Ok::<(), anyhow::Error>(())
    }
    .await;
    if let Err(error) = online_result {
        drop(mutation);
        drop(tx);
        state.control.hub.unregister_executor(&executor.id).await;
        let _ = state
            .control
            .set_executor_state(&executor.id, "offline")
            .await;
        let _ = state
            .control
            .set_binding_state(&binding.session_id, "offline")
            .await;
        let _ = forward.await;
        return Err(error);
    }
    drop(mutation);
    let ack = ExecutorServerMessage::HelloAck {
        executor_id: executor.id.clone(),
        session_id: binding.session_id.clone(),
        workspace_id: binding.workspace_id.clone(),
        binding_generation: binding.binding_generation,
        version: PROTOCOL_VERSION,
    };
    if tx.send(serde_json::to_string(&ack)?).is_err() {
        drop(tx);
        state.control.hub.unregister_executor(&executor.id).await;
        let _ = state
            .control
            .set_executor_state(&executor.id, "offline")
            .await;
        let _ = state
            .control
            .set_binding_state(&binding.session_id, "offline")
            .await;
        let _ = forward.await;
        bail!("executor connection closed during hello ack");
    }

    let result = executor_loop(
        &state,
        &executor.id,
        &binding.session_id,
        binding.binding_generation,
        &mut stream,
        &tx,
    )
    .await;
    drop(tx);
    state.control.hub.unregister_executor(&executor.id).await;
    let _ = state
        .control
        .set_executor_state(&executor.id, "offline")
        .await;
    let _ = state
        .control
        .set_binding_state(&binding.session_id, "offline")
        .await;
    let _ = forward.await;
    result
}

async fn executor_loop(
    state: &SocketState,
    executor_id: &str,
    session_id: &str,
    binding_generation: i64,
    stream: &mut futures_util::stream::SplitStream<WebSocket>,
    tx: &mpsc::UnboundedSender<String>,
) -> Result<()> {
    while let Some(message) = stream.next().await {
        let message = message?;
        let message = match parse_message::<ExecutorClientMessage>(message)? {
            Incoming::Data(message) => message,
            Incoming::Ignore => continue,
            Incoming::Close => break,
        };
        match message {
            ExecutorClientMessage::Hello { .. } => bail!("duplicate executor hello"),
            ExecutorClientMessage::ToolResult {
                request_id,
                binding_generation: response_generation,
                output,
                failed,
                outcome_unknown,
            } => {
                let current = state.control.binding_for_session(session_id).await?;
                if response_generation == binding_generation
                    && current.as_ref().is_some_and(|current| {
                        current.executor_id == executor_id
                            && current.binding_generation == binding_generation
                    })
                {
                    let response = ExecutorClientMessage::ToolResult {
                        request_id: request_id.clone(),
                        binding_generation: response_generation,
                        output,
                        failed,
                        outcome_unknown,
                    };
                    state
                        .control
                        .hub
                        .resolve_tool_result(&request_id, response)
                        .await;
                }
            }
            ExecutorClientMessage::ToolProgress { .. } | ExecutorClientMessage::Pong { .. } => {}
        }
    }
    let _ = (executor_id, tx);
    Ok(())
}

enum Incoming<T> {
    Data(T),
    Ignore,
    Close,
}

fn parse_message<T: DeserializeOwned>(message: Message) -> Result<Incoming<T>> {
    match message {
        Message::Text(text) => Ok(Incoming::Data(serde_json::from_str(&text)?)),
        Message::Binary(bytes) => Ok(Incoming::Data(serde_json::from_slice(&bytes)?)),
        Message::Close(_) => Ok(Incoming::Close),
        Message::Ping(_) | Message::Pong(_) => Ok(Incoming::Ignore),
    }
}

fn adapter_command(command: &AllocatorCommandRecord) -> Result<AdapterCommand> {
    Ok(AdapterCommand {
        command_id: command.id.clone(),
        idempotency_key: command.idempotency_key.clone(),
        op: command.op.clone(),
        machine: command.payload.get("machine").cloned(),
        workspace: command.payload.get("workspace").cloned(),
        executor: command.payload.get("executor").cloned(),
        options: command
            .payload
            .get("options")
            .cloned()
            .unwrap_or_else(|| json!({})),
    })
}
