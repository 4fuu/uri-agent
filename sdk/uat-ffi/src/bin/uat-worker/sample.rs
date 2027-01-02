use super::*;
use anyhow::Context;
use serde_json::{Value, json};
use std::path::PathBuf;
use tokio::sync::{broadcast, oneshot};
use uat_core::prelude::{ModelTool, ModelToolDescriptor, ModelToolOutput, Plugin, PluginHost};
use uat_core::session::SessionUpdate;

const FILE: &str = "uat-approved.txt";

#[derive(Clone)]
pub struct Marker {
    pub cwd: PathBuf,
    pub requests: mpsc::Sender<oneshot::Sender<bool>>,
}

impl Plugin for Marker {
    fn model_tool_descriptors(&self) -> Vec<ModelToolDescriptor> {
        vec![self.descriptor()]
    }

    fn register(&self, host: &mut PluginHost<'_>) -> Result<()> {
        host.model_tools.register(self.clone())
    }
}

#[async_trait::async_trait]
impl ModelTool for Marker {
    fn descriptor(&self) -> ModelToolDescriptor {
        ModelToolDescriptor {
            name: "create_marker".into(),
            description: format!(
                "Create an empty {FILE} with host approval. Never replace a file."
            ),
            parameters: json!({"type":"object", "properties":{}, "required":[], "additionalProperties":false}),
        }
    }

    async fn execute(&self, arguments: &Value) -> Result<ModelToolOutput> {
        ensure!(arguments == &json!({}), "no arguments allowed");
        let (decision, response) = oneshot::channel();
        self.requests.send(decision).await?;
        ensure!(response.await?, "denied by host");
        File::create_new(self.cwd.join(FILE))?;
        Ok(ModelToolOutput::new("marker created".into()))
    }
}

pub async fn serve(
    agent: AgentHandle,
    mut socket: impl Write + Send + 'static,
    commands: mpsc::Receiver<Control>,
    approvals: mpsc::Receiver<oneshot::Sender<bool>>,
) -> Result<()> {
    let (output, mut frames) = mpsc::channel::<Vec<u8>>(8);
    let writer = std::thread::spawn(move || -> io::Result<()> {
        while let Some(frame) = frames.blocking_recv() {
            socket.write_all(&frame)?;
        }
        Ok(())
    });
    output
        .send(encode(&Reply::ReadyV3(agent.session_id().into()))?)
        .await?;
    let result = run(&agent, &output, commands, approvals).await;
    agent.close().await;
    result?;
    output.send(encode(&Reply::Closed)?).await?;
    drop(output);
    writer
        .join()
        .map_err(|_| anyhow::anyhow!("writer panicked"))??;
    Ok(())
}

async fn run(
    agent: &AgentHandle,
    output: &mpsc::Sender<Vec<u8>>,
    mut commands: mpsc::Receiver<Control>,
    mut approvals: mpsc::Receiver<oneshot::Sender<bool>>,
) -> Result<()> {
    let mut last = 0;
    let mut request = 0_u64;
    let session = agent.services().runtime.session();
    let mut sequence = session
        .tail_events(1)
        .await?
        .last()
        .context("missing initial event")?
        .sequence;
    while let Some(command) = commands.recv().await {
        let (id, prompt) = match command {
            Control::Close => break,
            Control::Cancel(id) | Control::Decide { id, .. } if id <= last => continue,
            Control::Submit { id, prompt } if id > last => (id, prompt),
            _ => anyhow::bail!("unexpected command"),
        };
        last = id;
        let mut updates = session.subscribe();
        let mut replay = false;
        let update = |event| {
            encode(&Reply::Update {
                id,
                json: serde_json::to_string(&event)?,
            })
        };
        let cancel = CancellationToken::new();
        let turn = agent.settle_turn(prompt, cancel.clone());
        tokio::pin!(turn);
        let mut pending: Option<oneshot::Sender<bool>> = None;
        let mut outgoing = None;
        let mut closing = false;
        let mut settled = None;
        while settled.is_none() || outgoing.is_some() || replay || !updates.is_empty() {
            tokio::select! {
                biased;
                control = commands.recv(), if !closing => match control {
                    Some(Control::Cancel(target)) if target == id => cancel.cancel(),
                    Some(Control::Close) | None => {
                        closing = true;
                        cancel.cancel();
                    }
                    Some(Control::Decide { id: target, request: key, allow }) => {
                        if target == id && key == request && !cancel.is_cancelled()
                            && let Some(reply) = pending.take() {
                            let _ = reply.send(allow);
                        }
                    }
                    _ => anyhow::bail!("unexpected command during submission"),
                },
                slot = output.reserve(), if outgoing.is_some() => slot?.send(outgoing.take().unwrap()),
                result = &mut turn, if settled.is_none() => settled = Some(result?),
                page = session.events_after(sequence, 1), if replay && outgoing.is_none() => {
                    if let Some(event) = page?.pop() {
                        sequence = event.sequence;
                        outgoing = Some(update(SessionUpdate::Persisted(event))?);
                    } else {
                        replay = false;
                    }
                }
                event = updates.recv(), if !replay && outgoing.is_none() => match event {
                    Ok(event) => {
                        if let SessionUpdate::Persisted(record) = &event {
                            if record.sequence <= sequence {
                                continue;
                            }
                            sequence = record.sequence;
                        }
                        outgoing = Some(update(event)?);
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        updates = session.subscribe();
                        replay = true;
                        outgoing = Some(encode(&Reply::Update { id,
                            json: json!({"update":"gap", "after":sequence}).to_string()
                        })?);
                    }
                    Err(error) => return Err(error.into()),
                },
                Some(reply) = approvals.recv(), if !replay && outgoing.is_none() && pending.is_none() && !cancel.is_cancelled() && settled.is_none() => {
                    if reply.is_closed() {
                        continue;
                    }
                    request = request.checked_add(1).ok_or_else(|| anyhow::anyhow!("request overflow"))?;
                    pending = Some(reply);
                    outgoing = Some(encode(&Reply::Approval { id, request,
                        json: json!({"tool":"create_marker", "arguments":{}, "path":FILE}).to_string()
                    })?);
                }
            }
        }
        let settled = settled.unwrap();
        let result = match settled.outcome {
            TurnOutcome::Completed => settled.text.ok_or(FAILED),
            TurnOutcome::Cancelled => Err(CANCELLED),
            _ => Err(FAILED),
        };
        output.send(encode(&Reply::Settled { id, result })?).await?;
        if closing {
            break;
        }
    }
    Ok(())
}
