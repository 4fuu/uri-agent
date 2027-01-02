use super::*;
use anyhow::Context;
use serde_json::{Value, json};
use tokio::sync::{broadcast, oneshot, watch};
use uat_core::prelude::{
    AgentPrompt, DirectModelBackend, ModelBackend, ModelDelta, ModelRequest, ModelResponse,
    ModelTool, ModelToolDescriptor, ModelToolImage, ModelToolOutput, Plugin, PluginHost,
    estimate_text_tokens,
};
use uat_core::session::SessionUpdate;

struct SessionModel {
    backend: DirectModelBackend,
    instruction: watch::Receiver<String>,
}

#[async_trait::async_trait]
impl ModelBackend for SessionModel {
    async fn prepare(&self) -> Result<()> {
        self.backend.prepare().await
    }

    async fn complete(
        &self,
        mut request: ModelRequest,
        deltas: mpsc::UnboundedSender<ModelDelta>,
    ) -> Result<ModelResponse> {
        {
            let instruction = self.instruction.borrow();
            request.system.push_str(&instruction);
            request.estimated_context = request
                .estimated_context
                .saturating_add(estimate_text_tokens(&instruction));
        }
        self.backend.complete(request, deltas).await
    }

    fn accepts_image_input(&self) -> bool {
        self.backend.accepts_image_input()
    }

    fn desired_max_output_tokens(&self) -> usize {
        self.backend.desired_max_output_tokens()
    }
}

struct HostRequest {
    kind: RequestKind,
    json: String,
    reply: oneshot::Sender<Answer>,
}

async fn ask(
    requests: &mpsc::Sender<HostRequest>,
    kind: RequestKind,
    name: &str,
    arguments: &Value,
) -> Result<Answer> {
    let (reply, response) = oneshot::channel();
    let json = json!({"name":name, "arguments":arguments}).to_string();
    requests
        .send(HostRequest { kind, json, reply })
        .await
        .map_err(|_| anyhow::anyhow!("session closed"))?;
    Ok(response.await?)
}

struct HostTool {
    descriptor: ModelToolDescriptor,
    validator: jsonschema::Validator,
    requests: mpsc::Sender<HostRequest>,
}

#[async_trait::async_trait]
impl ModelTool for HostTool {
    fn descriptor(&self) -> ModelToolDescriptor {
        self.descriptor.clone()
    }

    async fn execute(&self, arguments: &Value) -> Result<ModelToolOutput> {
        ensure!(
            self.validator.is_valid(arguments),
            "invalid arguments for {}",
            self.descriptor.name
        );
        match ask(
            &self.requests,
            RequestKind::Callback,
            &self.descriptor.name,
            arguments,
        )
        .await?
        {
            Answer::Decision(_) => anyhow::bail!("unexpected decision"),
            Answer::Error(message) => anyhow::bail!(message),
            Answer::Success { content, images } => Ok(ModelToolOutput::with_images(
                content,
                images
                    .into_iter()
                    .map(|image| ModelToolImage {
                        data: image.data,
                        mime_type: image.mime_type,
                    })
                    .collect(),
            )),
        }
    }
}

struct SessionTools {
    read: read::SessionRead,
    custom: Vec<CustomTool>,
    requests: mpsc::Sender<HostRequest>,
}

fn local_refs(value: &Value) -> bool {
    match value {
        Value::Object(fields) => fields.iter().all(|(key, child)| match key.as_str() {
            "$ref" | "$recursiveRef" | "$dynamicRef" if child.is_string() => {
                child.as_str().is_some_and(|s| s.starts_with('#'))
            }
            _ => local_refs(child),
        }),
        Value::Array(items) => items.iter().all(local_refs),
        _ => true,
    }
}

fn compile_schema(schema: &Value) -> Result<jsonschema::Validator> {
    ensure!(local_refs(schema), "external schema reference");
    Ok(jsonschema::validator_for(schema)?)
}

impl Plugin for SessionTools {
    fn model_tool_descriptors(&self) -> Vec<ModelToolDescriptor> {
        self.custom
            .iter()
            .map(|tool| ModelToolDescriptor {
                name: tool.name.clone(),
                description: tool.description.clone(),
                parameters: tool.parameters.clone(),
            })
            .collect()
    }

    fn register(&self, host: &mut PluginHost<'_>) -> Result<()> {
        host.model_tools.replace(self.read.clone())?;
        for descriptor in self.model_tool_descriptors() {
            host.model_tools.register(HostTool {
                validator: compile_schema(&descriptor.parameters)?,
                descriptor,
                requests: self.requests.clone(),
            })?;
        }
        Ok(())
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
    let mut binding = json!({"endpoint_sha256":Sha256::digest(opts.endpoint.as_bytes()).as_slice(),
        "api":api, "context_window":opts.context_window, "image_input":opts.image_input});
    if !opts.custom_tools.is_empty() {
        let mut declarations = serde_json::to_value(&opts.custom_tools)?;
        declarations.sort_all_objects();
        binding["custom_tools_sha256"] =
            json!(Sha256::digest(serde_json::to_vec(&declarations)?).as_slice());
    }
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
    let (format, instruction) = watch::channel(String::new());
    let (requests, incoming) = mpsc::channel(1);
    let host = AgentHost::builder()
        .working_directory(&opts.cwd)
        .data_directory(opts.data)
        .builtin_plugins(true)
        .mcp(false)
        .local_tools_only(true)
        .plugin(SessionTools {
            read,
            custom: opts.custom_tools,
            requests: requests.clone(),
        })
        .model_backend(
            Arc::new(SessionModel {
                backend,
                instruction,
            }),
            limits,
        )
        .tool_authorizer(move |call| {
            let requests = requests.clone();
            async move {
                Ok(matches!(
                    ask(
                        &requests,
                        RequestKind::Approval,
                        &call.name,
                        &call.arguments
                    )
                    .await?,
                    Answer::Decision(true)
                ))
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
    let result = run(&agent, &output, commands, incoming, format).await;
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
    mut incoming: mpsc::Receiver<HostRequest>,
    format: watch::Sender<String>,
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
        let (id, prompt, output_schema, budget) = match command {
            Control::Close => break,
            Control::Cancel(id) | Control::Answer { id, .. } if id <= last => continue,
            Control::Input {
                id,
                content,
                output_schema,
                budget,
            } if id > last => (
                id,
                AgentPrompt::from_content(content),
                output_schema,
                budget,
            ),
            _ => anyhow::bail!("unexpected command"),
        };
        last = id;
        let validator = if let Some(schema) = output_schema {
            let Some(validator) = serde_json::from_str(&schema)
                .ok()
                .and_then(|value| compile_schema(&value).ok())
            else {
                output
                    .send(encode(&Reply::Settled {
                        id,
                        result: Err(INVALID_SCHEMA),
                    })?)
                    .await?;
                continue;
            };
            format.send_replace(format!("\n\nFor this turn only, return your final answer as a single JSON value matching the following JSON Schema. Omit Markdown fences and surrounding prose. This format applies only to the final answer, not tool calls.\n{schema}"));
            Some(validator)
        } else {
            None
        };
        let mut updates = session.subscribe();
        let mut replay = false;
        let update = |event| {
            encode(&Reply::Update {
                id,
                json: serde_json::to_string(&event)?,
            })
        };
        let cancel = CancellationToken::new();
        let runtime = &agent.services().runtime;
        runtime.set_task_budget(
            budget
                .as_ref()
                .map(Budget::task)
                .transpose()?
                .unwrap_or_default(),
        )?;
        let turn = agent.settle_turn(prompt, cancel.clone());
        tokio::pin!(turn);
        let mut pending: Option<oneshot::Sender<Answer>> = None;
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
                    Some(Control::Answer { id: target, request: key, answer }) => {
                        if target == id && key == request && !cancel.is_cancelled()
                            && let Some(reply) = pending.take() {
                            let _ = reply.send(answer);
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
                Some(HostRequest {kind, json, reply}) = incoming.recv(), if !replay && outgoing.is_none() && pending.is_none() && !cancel.is_cancelled() && settled.is_none() => {
                    if reply.is_closed() {
                        continue;
                    }
                    request = request.checked_add(1).ok_or_else(|| anyhow::anyhow!("request overflow"))?;
                    pending = Some(reply);
                    outgoing = Some(encode(&Reply::Request { id, request, kind, json })?);
                }
            }
        }
        let settled = settled.unwrap();
        runtime.set_task_budget(Default::default())?;
        format.send_replace(String::new());
        if let Some(report) = &settled.budget {
            let usage = &report.usage;
            let json = json!({
                "update": "budget",
                "exceeded": report.exceeded.as_ref().map(|e| e.kind.as_str()),
                "usage": {
                    "model_calls": usage.model_calls,
                    "input_tokens": usage.input_tokens,
                    "output_tokens": usage.output_tokens,
                    "reasoning_tokens": usage.reasoning_tokens,
                    "cache_read_tokens": usage.cache_read_tokens,
                    "cache_write_tokens": usage.cache_write_tokens,
                    "total_tokens": usage.total_tokens(),
                    "cost_usd": usage.cost_usd,
                    "usage_reports": usage.usage_reports,
                    "unpriced_reports": usage.unpriced_reports,
                    "unreported_calls": usage.unreported_calls(),
                }
            })
            .to_string();
            output.send(encode(&Reply::Update { id, json })?).await?;
        }
        let result = match (settled.outcome, validator) {
            _ if settled.budget.is_some_and(|report| report.is_exceeded()) => Err(BUDGET_EXCEEDED),
            (TurnOutcome::Completed, Some(validator)) => settled
                .text
                .filter(|text| {
                    serde_json::from_str::<Value>(text)
                        .is_ok_and(|value| validator.is_valid(&value))
                })
                .ok_or(INVALID_OUTPUT),
            (TurnOutcome::Completed, None) => settled.text.ok_or(FAILED),
            (TurnOutcome::Cancelled, _) => Err(CANCELLED),
            _ => Err(FAILED),
        };
        output.send(encode(&Reply::Settled { id, result })?).await?;
        if closing {
            break;
        }
    }
    Ok(())
}
