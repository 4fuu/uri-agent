use super::*;
use serde_json::{Value, json};
use std::path::PathBuf;
use tokio::sync::{broadcast, oneshot};
use uat_core::prelude::{ModelTool, ModelToolDescriptor, ModelToolOutput, Plugin, PluginHost};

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
    mut commands: mpsc::Receiver<Control>,
    mut approvals: mpsc::Receiver<oneshot::Sender<bool>>,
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
    let mut last = 0;
    let mut request = 0_u64;
    while let Some(command) = commands.recv().await {
        let (id, prompt) = match command {
            Control::Close => break,
            Control::Cancel(id) | Control::Decide { id, .. } if id <= last => continue,
            Control::Submit { id, prompt } if id > last => (id, prompt),
            _ => anyhow::bail!("unexpected command"),
        };
        last = id;
        let mut updates = agent.services().runtime.session().subscribe();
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
        let settled = loop {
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
                event = updates.recv(), if outgoing.is_none() => outgoing = Some(update(event?)?),
                result = &mut turn => break result?,
                Some(reply) = approvals.recv(), if outgoing.is_none() && pending.is_none() && !cancel.is_cancelled() => {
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
        };
        if let Some(frame) = outgoing {
            output.send(frame).await?;
        }
        loop {
            match updates.try_recv() {
                Ok(event) => output.send(update(event)?).await?,
                Err(broadcast::error::TryRecvError::Empty) => break,
                Err(error) => return Err(error.into()),
            }
        }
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
    agent.close().await;
    output.send(encode(&Reply::Closed)?).await?;
    drop(output);
    writer
        .join()
        .map_err(|_| anyhow::anyhow!("writer panicked"))??;
    Ok(())
}
