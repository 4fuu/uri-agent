use super::*;
use anyhow::Context;
use serde_json::json;
use tokio::sync::{broadcast, oneshot};
use uat_core::prelude::{AgentPrompt, Plugin, PluginHost, ToolAuthorization};
use uat_core::session::SessionUpdate;

struct ProtectStorage(read::SessionRead);

impl Plugin for ProtectStorage {
    fn register(&self, host: &mut PluginHost<'_>) -> Result<()> {
        host.model_tools.replace(self.0.clone())
    }
}

pub async fn serve(
    opts: AgentOptions,
    read: read::SessionRead,
    mut socket: impl Write + Send + 'static,
    commands: mpsc::Receiver<Control>,
) -> Result<()> {
    let provider = opts.provider.as_deref().unwrap_or("custom");
    let api = opts.api.as_deref().unwrap_or("openai-completions");
    let binding = json!({"endpoint_sha256":Sha256::digest(opts.endpoint.as_bytes()).as_slice(),
        "api":api, "context_window":opts.context_window, "image_input":opts.image_input});
    let mut model = DirectModelBuilder::new(&opts.model, opts.endpoint, opts.key)
        .api(api)
        .provider(provider)
        .thinking(opts.thinking)
        .image_input(opts.image_input)
        .headers(opts.headers);
    if let Some(tokens) = opts.context_window {
        model = model.context_window(tokens);
    }
    if let Some(tokens) = opts.max_output_tokens {
        model = model.max_output_tokens(tokens as u64);
    }
    let backend = model.build().await?;
    let limits = backend.limits().clone();
    let (requests, approvals) = mpsc::channel(1);
    let host = AgentHost::builder()
        .working_directory(&opts.cwd)
        .data_directory(opts.data)
        .builtin_plugins(true)
        .mcp(false)
        .local_tools_only(true)
        .plugin(ProtectStorage(read))
        .model_backend(Arc::new(backend), limits)
        .tool_authorizer(move |call| {
            let requests = requests.clone();
            async move {
                let (decision, response) = oneshot::channel();
                requests
                    .send((call, decision))
                    .await
                    .map_err(|_| anyhow::anyhow!("session closed"))?;
                Ok(response.await?)
            }
        })
        .build()
        .await?;
    let mut spec =
        AgentSpec::root(provider, opts.model, opts.thinking, &opts.cwd).with_tools(opts.tools);
    spec.system_prompt = opts.system_prompt;
    spec.max_output_tokens = opts.max_output_tokens;
    let agent = host
        .open_bound_root(opts.resume.as_deref(), spec, "uat-ffi/3", binding)
        .await?;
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
    mut approvals: mpsc::Receiver<(ToolAuthorization, oneshot::Sender<bool>)>,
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
            Control::Input { id, content } if id > last => (id, AgentPrompt::from_content(content)),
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
                (live, page) = async {
                    // Only resume deltas from a subscription made after the last replayed record.
                    let live = session.subscribe();
                    (live, session.events_after(sequence, 1).await)
                }, if replay && outgoing.is_none() => {
                    if let Some(event) = page?.pop() {
                        sequence = event.sequence;
                        outgoing = Some(update(SessionUpdate::Persisted(event))?);
                    } else {
                        updates = live;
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
                        replay = true;
                        outgoing = Some(encode(&Reply::Update { id,
                            json: json!({"update":"gap", "after":sequence}).to_string()
                        })?);
                    }
                    Err(error) => return Err(error.into()),
                },
                Some((call, reply)) = approvals.recv(), if !replay && outgoing.is_none() && pending.is_none() && !cancel.is_cancelled() && settled.is_none() => {
                    if reply.is_closed() {
                        continue;
                    }
                    request = request.checked_add(1).ok_or_else(|| anyhow::anyhow!("request overflow"))?;
                    pending = Some(reply);
                    outgoing = Some(encode(&Reply::Approval { id, request,
                        json: json!({"name":call.name, "arguments":call.arguments}).to_string()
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
