use super::*;
use anyhow::Context;
use serde_json::{Value, json};
use tokio::sync::{broadcast, oneshot, watch};
use tokio::time::{Duration, Instant};
use uat_core::prelude::{
    AgentPrompt, DirectModelBackend, ModelBackend, ModelDelta, ModelRequest, ModelResponse,
    ModelTool, ModelToolDescriptor, ModelToolImage, ModelToolOutput, Plugin, PluginHost,
    estimate_text_tokens,
};
use uat_core::runtime::current_task_context;
use uat_core::session::SessionUpdate;
use uat_core::types::PromptContent;

#[path = "queue.rs"]
mod queue;

struct SessionModel {
    backend: DirectModelBackend,
    instruction: watch::Receiver<String>,
    before_model: Option<mpsc::Sender<HostRequest>>,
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
            let default = self.instruction.borrow();
            let scoped = current_task_context()
                .and_then(|task| task.output_schema)
                .map(|schema| schema_instruction(&schema.to_string()));
            let instruction = scoped.as_deref().unwrap_or(&default);
            request.system.push_str(instruction);
            request.estimated_context = request
                .estimated_context
                .saturating_add(estimate_text_tokens(instruction));
        }
        if let Some(requests) = &self.before_model {
            ensure!(
                matches!(
                    ask(requests, HostAction::BeforeModel(request.estimated_context)).await?,
                    Answer::Decision(true)
                ),
                "model request blocked by host hook"
            );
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

enum HostAction {
    Tool(RequestKind, String),
    BeforeInput {
        text_blocks: usize,
        image_blocks: usize,
    },
    BeforeModel(usize),
}

impl HostAction {
    fn before_input(prompt: &AgentPrompt) -> Self {
        let image_blocks = prompt
            .content
            .iter()
            .filter(|block| matches!(block, PromptContent::Image { .. }))
            .count();
        Self::BeforeInput {
            text_blocks: prompt.content.len() - image_blocks,
            image_blocks,
        }
    }

    fn payload(self, attempt: &mut u64) -> (RequestKind, String) {
        match self {
            Self::Tool(kind, json) => (kind, json),
            Self::BeforeInput {text_blocks, image_blocks} => (RequestKind::Hook, json!({"hook":"before_input", "text_blocks":text_blocks, "image_blocks":image_blocks}).to_string()),
            Self::BeforeModel(estimated_context) => {
                *attempt += 1;
                (RequestKind::Hook, json!({"hook":"before_model", "attempt":attempt, "estimated_context":estimated_context}).to_string())
            }
        }
    }
}

struct HostRequest {
    task: Option<u64>,
    action: HostAction,
    reply: oneshot::Sender<Result<Answer>>,
}

async fn ask(requests: &mpsc::Sender<HostRequest>, action: HostAction) -> Result<Answer> {
    let (reply, response) = oneshot::channel();
    requests
        .send(HostRequest {
            task: current_task_context().map(|task| task.input_id),
            action,
            reply,
        })
        .await
        .map_err(|_| anyhow::anyhow!("session closed"))?;
    response.await?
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
            HostAction::Tool(
                RequestKind::Callback,
                json!({"name":self.descriptor.name,"arguments":arguments}).to_string(),
            ),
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
    bash_cwd: Option<std::path::PathBuf>,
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

fn schema_instruction(schema: &str) -> String {
    format!(
        "\n\nFor this turn only, return your final answer as a single JSON value matching the following JSON Schema. Omit Markdown fences and surrounding prose. This format applies only to the final answer, not tool calls.\n{schema}"
    )
}

fn budget_json(report: &uat_core::runtime::TaskBudgetReport) -> Value {
    let usage = &report.usage;
    json!({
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
        if let Some(cwd) = &self.bash_cwd {
            #[cfg(unix)]
            let executable = std::env::current_exe()?;
            #[cfg(windows)]
            let executable = {
                use std::ffi::OsString;
                use std::os::windows::ffi::OsStringExt;
                use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;

                let mut buffer = vec![0u16; 32768];
                let len = unsafe { GetSystemDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) }
                    as usize;
                ensure!(
                    len > 0 && len < buffer.len(),
                    "cannot resolve Windows system directory"
                );
                let system = std::path::PathBuf::from(OsString::from_wide(&buffer[..len]));
                ensure!(system.is_absolute(), "invalid Windows system directory");
                system.join(r"WindowsPowerShell\v1.0\powershell.exe")
            };
            host.model_tools
                .replace(uat_core::builtins::guarded_bash_tool(cwd, executable))?;
        }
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
    if !opts.project_instructions {
        binding["project_instructions"] = json!(false);
    }
    if !opts.custom_tools.is_empty() {
        let mut declarations = serde_json::to_value(&opts.custom_tools)?;
        declarations.sort_all_objects();
        binding["custom_tools_sha256"] =
            json!(Sha256::digest(serde_json::to_vec(&declarations)?).as_slice());
    }
    if let Some(explicit) = &opts.explicit_mcp {
        let mut value = serde_json::to_value(explicit)?;
        value.sort_all_objects();
        binding["explicit_mcp_sha256"] =
            json!(Sha256::digest(serde_json::to_vec(&value)?).as_slice());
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
    let hooks = opts.hooks.unwrap_or_default();
    let before_input = hooks.before_input.then(|| requests.clone());
    let explicit_mcp = opts.explicit_mcp.filter(|_| !opts.reconcile_only);
    let allowed_tools: std::collections::HashSet<String> = opts.tools.iter().cloned().collect();
    let explicit_servers: Option<std::collections::BTreeSet<String>> = explicit_mcp
        .as_ref()
        .map(|map| map.keys().cloned().collect());
    let mut host_builder = AgentHost::builder()
        .working_directory(&opts.cwd)
        .data_directory(opts.data)
        .builtin_plugins(true)
        .project_instructions(opts.project_instructions)
        .mcp(explicit_mcp.is_some())
        .local_tools_only(true)
        .plugin(SessionTools {
            read,
            bash_cwd: opts
                .tools
                .iter()
                .any(|name| name == "bash")
                .then(|| opts.cwd.clone().into()),
            custom: opts.custom_tools,
            requests: requests.clone(),
        })
        .model_backend(
            Arc::new(SessionModel {
                backend,
                instruction,
                before_model: hooks.before_model.then(|| requests.clone()),
            }),
            limits,
        );
    if let Some(explicit) = explicit_mcp {
        host_builder = host_builder.explicit_mcp(explicit);
        #[cfg(unix)]
        {
            host_builder = host_builder.mcp_guard(std::env::current_exe()?);
        }
    }
    let host = host_builder
        .tool_authorizer(move |call| {
            let requests = requests.clone();
            let allowed_tools = allowed_tools.clone();
            let explicit_servers = explicit_servers.clone();
            async move {
                let whitelisted = if call.name == "mcp" {
                    match &explicit_servers {
                        Some(servers) => match call.arguments["server"].as_str() {
                            Some(server) => servers.contains(server),
                            None => call.arguments["op"].as_str() == Some("list_servers"),
                        },
                        None => false,
                    }
                } else {
                    allowed_tools.contains(&call.name)
                };
                if !whitelisted {
                    return Ok(false);
                }
                Ok(matches!(
                    ask(
                        &requests,
                        HostAction::Tool(
                            RequestKind::Approval,
                            json!({"name":call.name,"arguments":call.arguments}).to_string()
                        ),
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
    let agent = if opts.reconcile_only {
        host.open_task_root_for_reconcile(
            opts.resume.as_deref().context("missing resume")?,
            spec,
            "uat-ffi/3/queue",
            binding,
        )
        .await?
    } else if opts.queue {
        host.open_task_root(opts.resume.as_deref(), spec, "uat-ffi/3/queue", binding)
            .await?
    } else {
        host.open_bound_root(opts.resume.as_deref(), spec, "uat-ffi/3", binding)
            .await?
    };
    if opts.queue && !opts.reconcile_only {
        agent
            .services()
            .runtime
            .set_task_output_validator(Some(Arc::new(queue::Validator)))
            .await?;
    }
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
    let timeout = Duration::from_millis(hooks.timeout_ms);
    let result = if opts.queue {
        queue::run(&agent, &output, commands, incoming, hooks).await
    } else {
        run(
            &agent,
            &output,
            commands,
            incoming,
            format,
            before_input,
            timeout,
        )
        .await
    };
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
    before_input: Option<mpsc::Sender<HostRequest>>,
    timeout: Duration,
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
                mode: None,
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
            format.send_replace(schema_instruction(&schema));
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
        let turn = async {
            if let Some(requests) = &before_input {
                let action = HostAction::before_input(&prompt);
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Ok(None),
                    decision = ask(requests, action) => {
                        if !matches!(decision?, Answer::Decision(true)) {
                            return Ok(None);
                        }
                    }
                }
            }
            agent.settle_turn(prompt, cancel.clone()).await.map(Some)
        };
        tokio::pin!(turn);
        let mut pending: Option<oneshot::Sender<Result<Answer>>> = None;
        let mut attempt = 0_u64;
        let mut deadline: Option<Instant> = None;
        let mut blocked = None;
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
                    Some(Control::Answer { id: target, request: key, mut answer }) => {
                        if target == id && key == request && !cancel.is_cancelled()
                            && let Some(reply) = pending.take() {
                            if let Some(end) = deadline.take() {
                                if Instant::now() >= end {
                                    blocked = Some(HOOK_TIMEOUT);
                                    answer = Answer::Decision(false);
                                } else if !matches!(answer, Answer::Decision(true)) {
                                    blocked = Some(HOOK_DENIED);
                                }
                            }
                            let _ = reply.send(Ok(answer));
                        }
                    }
                    _ => anyhow::bail!("unexpected command during submission"),
                },
                _ = async { tokio::time::sleep_until(deadline.unwrap()).await }, if deadline.is_some() && !cancel.is_cancelled() => {
                    deadline = None;
                    blocked = Some(HOOK_TIMEOUT);
                    if let Some(reply) = pending.take() {
                        let _ = reply.send(Ok(Answer::Decision(false)));
                    }
                }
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
                Some(HostRequest {action, reply, ..}) = incoming.recv(), if !replay && outgoing.is_none() && pending.is_none() && !cancel.is_cancelled() && settled.is_none() => {
                    if reply.is_closed() {
                        continue;
                    }
                    let (kind, json) = action.payload(&mut attempt);
                    if kind == RequestKind::Hook {
                        deadline = Some(Instant::now() + timeout);
                    }
                    request = request.checked_add(1).ok_or_else(|| anyhow::anyhow!("request overflow"))?;
                    pending = Some(reply);
                    outgoing = Some(encode(&Reply::Request { id, request, kind, json })?);
                }
            }
        }
        runtime.set_task_budget(Default::default())?;
        format.send_replace(String::new());
        let Some(settled) = settled.unwrap() else {
            output
                .send(encode(&Reply::Settled {
                    id,
                    result: Err(blocked.unwrap_or(CANCELLED)),
                })?)
                .await?;
            if closing {
                break;
            }
            continue;
        };
        if let Some(report) = &settled.budget {
            let mut value = budget_json(report);
            value["update"] = json!("budget");
            let json = value.to_string();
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
            _ => Err(blocked.unwrap_or(FAILED)),
        };
        output.send(encode(&Reply::Settled { id, result })?).await?;
        if closing {
            break;
        }
    }
    Ok(())
}
