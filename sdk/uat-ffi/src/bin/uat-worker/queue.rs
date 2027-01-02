use super::*;
use std::collections::{BTreeMap, VecDeque};
use tokio::task::JoinSet;
use uat_core::runtime::{
    TaskCancelResult, TaskFailure, TaskFailureKind, TaskOptions, TaskOutputValidator, TaskRecord,
    TaskState,
};
use uat_core::types::SubmitKind;

pub(super) struct Validator;

impl TaskOutputValidator for Validator {
    fn validate(&self, _: u64, schema: Option<&Value>, text: Option<&str>) -> Result<(), String> {
        let Some(schema) = schema else { return Ok(()) };
        if let Some(value) = text.and_then(|s| serde_json::from_str::<Value>(s).ok())
            && compile_schema(schema).is_ok_and(|validator| validator.is_valid(&value))
        {
            return Ok(());
        }
        Err("final answer does not match output schema".into())
    }
}

fn status(task: &TaskRecord) -> Option<i32> {
    match task.state {
        TaskState::Queued | TaskState::Running | TaskState::Absorbed => None,
        TaskState::Completed => Some(0),
        TaskState::Cancelled => Some(CANCELLED),
        TaskState::Interrupted | TaskState::Unexecuted => Some(FAILED),
        TaskState::Failed => Some(match task.cause {
            Some(TaskFailureKind::BudgetExceeded) => BUDGET_EXCEEDED,
            Some(TaskFailureKind::InvalidOutput) => INVALID_OUTPUT,
            Some(TaskFailureKind::ModelHookRejected) => HOOK_DENIED,
            Some(TaskFailureKind::ModelHookTimeout) => HOOK_TIMEOUT,
            _ => FAILED,
        }),
    }
}

fn record(task: &TaskRecord) -> Value {
    json!({"input_id":Id(task.input_id),"kind":task.kind,"state":task.state.as_str(),
        "status":status(task),"absorbed_by":task.absorbed_by.map(Id),"text":task.text,
        "reason":task.reason,"budget":task.budget.as_ref().map(budget_json),
        "structured":task.structured,
        "output_schema":task.output_schema,"start_sequence":task.start_sequence,
        "end_sequence":task.end_sequence,"orphaned":task.orphaned})
}

fn command_frame(id: u64, value: Result<Value>) -> io::Result<Vec<u8>> {
    if let Ok(value) = value
        && let Ok(frame) = encode(&Reply::Result {
            id,
            result: Ok(value.to_string()),
        })
    {
        return Ok(frame);
    }
    encode(&Reply::Result {
        id,
        result: Err(FAILED),
    })
}

struct Submission {
    prompt: AgentPrompt,
    kind: SubmitKind,
    options: TaskOptions,
}

enum Pending {
    Admission(Submission),
    Host(oneshot::Sender<Result<Answer>>),
}

struct Gate {
    request: u64,
    deadline: Option<Instant>,
    pending: Pending,
}

struct Active {
    op: u64,
    attempt: u64,
}

struct Queue<'a> {
    agent: &'a AgentHandle,
    timeout: Duration,
    request: u64,
    gates: BTreeMap<u64, Gate>,
    inputs: BTreeMap<u64, u64>,
    active: BTreeMap<u64, Active>,
    waits: JoinSet<(u64, bool, Result<Option<TaskRecord>>)>,
    outgoing: VecDeque<Vec<u8>>,
}

impl Queue<'_> {
    fn send(&mut self, frame: Reply) -> Result<()> {
        self.outgoing.push_back(encode(&frame)?);
        Ok(())
    }

    fn reject(&mut self, id: u64, status: i32) -> Result<()> {
        self.send(Reply::Task {
            id,
            status,
            json: None,
        })
    }

    fn gate(&mut self, id: u64, kind: RequestKind, json: String, pending: Pending) -> Result<()> {
        self.request = self.request.checked_add(1).context("request overflow")?;
        let request = self.request;
        let deadline = (kind == RequestKind::Hook).then(|| Instant::now() + self.timeout);
        ensure!(
            self.gates
                .insert(
                    id,
                    Gate {
                        request,
                        deadline,
                        pending
                    }
                )
                .is_none(),
            "duplicate host request"
        );
        self.send(Reply::Request {
            id,
            request,
            kind,
            json,
        })
    }

    fn wait(&mut self, id: u64, input_id: u64, submission: bool) {
        let agent = self.agent.clone();
        self.waits.spawn(async move {
            (
                id,
                submission,
                agent.services().runtime.wait_for_task(input_id).await,
            )
        });
    }

    async fn admit(&mut self, id: u64, input: Submission) -> Result<()> {
        let Ok(receipt) = self
            .agent
            .services()
            .runtime
            .submit_task(input.prompt, input.kind, input.options)
            .await
        else {
            return self.reject(id, FAILED);
        };
        let input_id = receipt.input_id;
        self.inputs.insert(id, input_id);
        self.active.insert(input_id, Active { op: id, attempt: 0 });
        self.send(Reply::Accepted {
            id,
            input_id,
            kind: receipt.kind,
        })?;
        self.wait(id, input_id, true);
        Ok(())
    }

    async fn answer(&mut self, id: u64, request: u64, answer: Answer) -> Result<()> {
        if self.gates.get(&id).is_none_or(|g| g.request != request) {
            return Ok(());
        }
        let gate = self.gates.remove(&id).unwrap();
        let expired = gate
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline);
        match gate.pending {
            Pending::Admission(input) => {
                if expired {
                    self.reject(id, HOOK_TIMEOUT)?;
                } else if matches!(answer, Answer::Decision(true)) {
                    self.admit(id, input).await?;
                } else {
                    self.reject(id, HOOK_DENIED)?;
                }
            }
            Pending::Host(reply) => {
                let result = if expired {
                    Err(
                        TaskFailure::new(TaskFailureKind::ModelHookTimeout, "model hook timed out")
                            .into(),
                    )
                } else if gate.deadline.is_some() && !matches!(answer, Answer::Decision(true)) {
                    Err(TaskFailure::new(
                        TaskFailureKind::ModelHookRejected,
                        "model request blocked by host hook",
                    )
                    .into())
                } else {
                    Ok(answer)
                };
                let _ = reply.send(result);
            }
        }
        Ok(())
    }

    async fn cancel(&mut self, op: Option<Id>, input: Option<Id>) -> Result<Value> {
        let input_id = if let Some(Id(id)) = op {
            if let Some(&task) = self.inputs.get(&id) {
                Some(task)
            } else {
                if self.gates.remove(&id).is_some() {
                    self.reject(id, CANCELLED)?;
                }
                None
            }
        } else {
            input.map(|id| id.0)
        };
        let mut absorbed_by = None;
        if let Some(task) = input_id {
            match self.agent.services().runtime.cancel_task(task).await? {
                TaskCancelResult::Absorbed { main_input_id } => {
                    absorbed_by = Some(Id(main_input_id))
                }
                TaskCancelResult::NotFound => anyhow::bail!("unknown task"),
                TaskCancelResult::Orphaned => anyhow::bail!("task requires reconciliation"),
                TaskCancelResult::CancelledQueued
                | TaskCancelResult::CancellationRequested
                | TaskCancelResult::AlreadySettled => {}
            }
        }
        Ok(json!({"input_id":input_id.map(Id), "absorbed_by":absorbed_by}))
    }

    async fn list(&self, id: u64, mut after: Option<u64>, limit: usize) -> Result<Value> {
        let mut tasks = Vec::new();
        let mut bytes = 0;
        let mut next = None;
        for _ in 0..limit {
            let page = self.agent.services().runtime.task_results(after, 1).await?;
            let Some(task) = page.tasks.first() else {
                ensure!(!page.has_more, "empty nonterminal page");
                next = None;
                break;
            };
            let item = record(task);
            let cursor = page.next_after.map(Id);
            let empty = json!({"tasks":[],"next_after":cursor,"has_more":page.has_more});
            let envelope = encode(&Reply::Result {
                id,
                result: Ok(empty.to_string()),
            })?;
            // The IPC envelope embeds the page as a string. Exclude the item's two enclosing quotes.
            bytes +=
                serde_json::to_vec(&item.to_string())?.len() - 2 + usize::from(!tasks.is_empty());
            if envelope.len() + bytes > MAX_FRAME + 4 {
                ensure!(!tasks.is_empty(), "task exceeds frame limit");
                break;
            }
            tasks.push(item);
            next = cursor;
            if !page.has_more {
                break;
            }
            ensure!(
                page.next_after == Some(task.input_id) && Some(task.input_id) > after,
                "invalid cursor"
            );
            after = page.next_after;
        }
        Ok(json!({"tasks":tasks,"next_after":next,"has_more":next.is_some()}))
    }

    async fn command(&mut self, id: u64, command: Command) -> Result<()> {
        let runtime = &self.agent.services().runtime;
        let result = match command {
            Command::Wait { input_id } => {
                self.wait(id, input_id.0, false);
                return Ok(());
            }
            Command::Get { input_id } => runtime
                .task_result(input_id.0)
                .await
                .map(|r| r.as_ref().map_or(Value::Null, record)),
            Command::List {
                after_input_id,
                limit,
            } => {
                self.list(id, after_input_id.map(|i| i.0), limit.unwrap_or(50))
                    .await
            }
            Command::Cancel { op_id, input_id } => self.cancel(op_id, input_id).await,
            Command::Reconcile {} => runtime
                .reconcile_tasks()
                .await
                .map(|_| json!({"reconciled":true})),
            Command::ContextStatus {} => runtime.context_status().await,
            Command::ContextWindows {} => runtime.context_windows().await,
            Command::Context(cmd)
                if cmd.is_write() && (!self.active.is_empty() || !self.gates.is_empty()) =>
            {
                Err(anyhow::anyhow!("task or admission pending"))
            }
            Command::Context(cmd) => {
                if cmd.is_write() {
                    runtime.wait_until_idle().await;
                }
                runtime.task_context_command(cmd).await
            }
        };
        self.outgoing.push_back(command_frame(id, result)?);
        Ok(())
    }

    async fn owner(&self, sequence: u64) -> Result<u64> {
        for (&input_id, active) in &self.active {
            if let Some(task) = self.agent.services().runtime.task_result(input_id).await?
                && task.absorbed_by.is_none()
                && task.start_sequence.is_some_and(|start| start <= sequence)
                && task.end_sequence.is_none_or(|end| sequence <= end)
            {
                return Ok(active.op);
            }
        }
        Ok(0)
    }
}

pub(super) async fn run(
    agent: &AgentHandle,
    output: &mpsc::Sender<Vec<u8>>,
    mut commands: mpsc::Receiver<Control>,
    mut incoming: mpsc::Receiver<HostRequest>,
    hooks: Hooks,
) -> Result<()> {
    let runtime = &agent.services().runtime;
    let session = runtime.session();
    let mut sequence = session
        .tail_events(1)
        .await?
        .last()
        .context("missing initial event")?
        .sequence;
    let mut updates = session.subscribe();
    let mut replay = false;
    let mut owner = 0;
    let mut closing = false;
    let mut settled = Vec::<(u64, TaskRecord)>::new();
    let mut queue = Queue {
        agent,
        timeout: Duration::from_millis(hooks.timeout_ms),
        request: 0,
        gates: BTreeMap::new(),
        inputs: BTreeMap::new(),
        active: BTreeMap::new(),
        waits: JoinSet::new(),
        outgoing: VecDeque::new(),
    };
    loop {
        if queue.outgoing.is_empty()
            && let Some(index) = settled
                .iter()
                .position(|(_, task)| task.end_sequence.is_none_or(|end| end <= sequence))
        {
            let (id, task) = settled.remove(index);
            queue.gates.remove(&id);
            queue.active.remove(&task.input_id);
            if owner == id {
                owner = 0;
            }
            queue.send(Reply::Task {
                id,
                status: status(&task).context("nonterminal task")?,
                json: Some(record(&task).to_string()),
            })?;
        }
        if closing && queue.waits.is_empty() && settled.is_empty() && queue.outgoing.is_empty() {
            break;
        }
        let deadline = queue
            .gates
            .iter()
            .filter_map(|(&id, g)| g.deadline.map(|d| (d, id, g.request)))
            .min();
        tokio::select! {
            biased;
            _ = async { tokio::time::sleep_until(deadline.unwrap().0).await }, if deadline.is_some() => {
                let (_,id,request) = deadline.unwrap();
                queue.answer(id,request,Answer::Decision(false)).await?;
            }
            slot = output.reserve(), if !queue.outgoing.is_empty() => slot?.send(queue.outgoing.pop_front().unwrap()),
            command = commands.recv(), if !closing && queue.outgoing.len() < 16 => match command {
                Some(Control::Input { id, mode, content, output_schema, budget }) => {
                    let output_schema = if let Some(schema) = output_schema {
                        let Some(value) = serde_json::from_str(&schema).ok().filter(|v| compile_schema(v).is_ok()) else {
                            queue.reject(id, INVALID_SCHEMA)?;
                            continue;
                        };
                        Some(value)
                    } else { None };
                    let options = TaskOptions { output_schema, budget:budget.as_ref().map(Budget::task).transpose()? };
                    let input = Submission { prompt:AgentPrompt::from_content(content), kind:mode.unwrap_or(SubmitKind::Prompt), options };
                    if hooks.before_input {
                        let (kind,json) = HostAction::before_input(&input.prompt).payload(&mut 0);
                        queue.gate(id,kind,json,Pending::Admission(input))?;
                    } else { queue.admit(id,input).await?; }
                }
                Some(Control::Answer {id, request, answer}) => queue.answer(id,request,answer).await?,
                Some(Control::Command {id,command}) => queue.command(id,command).await?,
                Some(Control::Close) | None => {
                    closing = true;
                    for &task in queue.active.keys().rev() { runtime.cancel_task(task).await?; }
                    for (id,gate) in std::mem::take(&mut queue.gates) {
                        if matches!(gate.pending, Pending::Admission(_)) { queue.reject(id,CANCELLED)?; }
                    }
                }
                _ => anyhow::bail!("unexpected queue command"),
            },
            Some(result) = queue.waits.join_next(), if queue.outgoing.is_empty() => {
                let (id,submission,task) = result?;
                if submission { settled.push((id,task?.context("missing accepted task")?)); }
                else { queue.outgoing.push_back(command_frame(id, task.map(|t| t.as_ref().map_or(Value::Null, record)))?); }
            }
            update = async {
                if replay {
                    let live = session.subscribe();
                    if let Some(event) = session.events_after(sequence,1).await?.pop() {
                        return Ok::<_,anyhow::Error>((Some(SessionUpdate::Persisted(event)), None));
                    }
                    return Ok((None,Some(live)));
                }
                match updates.recv().await {
                    Ok(event) => Ok((Some(event),None)),
                    Err(broadcast::error::RecvError::Lagged(_)) => Ok((None,None)),
                    Err(error) => Err(error.into()),
                }
            }, if queue.outgoing.is_empty() => match update? {
                (Some(event),_) => {
                    if let SessionUpdate::Persisted(event) = &event {
                        if event.sequence <= sequence { continue; }
                        sequence = event.sequence;
                        owner = queue.owner(sequence).await?;
                    }
                    queue.send(Reply::Update { id:owner, json:serde_json::to_string(&event)? })?;
                }
                (None,Some(live)) => { updates = live; replay = false; }
                (None,None) => {
                    replay = true;
                    queue.send(Reply::Update { id:0,json:json!({"update":"gap","after":sequence}).to_string() })?;
                }
            },
            Some(HostRequest {task,action,reply}) = incoming.recv(), if !closing && !replay && queue.outgoing.is_empty() => {
                if reply.is_closed() { continue; }
                let active = queue.active.get_mut(&task.context("missing task context")?).context("unknown task context")?;
                let id = active.op;
                let (kind,json) = action.payload(&mut active.attempt);
                queue.gate(id,kind,json,Pending::Host(reply))?;
            }
        }
    }
    Ok(())
}
