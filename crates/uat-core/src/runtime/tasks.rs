//! Optional SDK multi-task types, durable ledger conversion, and per-turn context.

use super::budget::{
    BudgetConsumption, BudgetExceeded, BudgetLimitKind, ModelPricing, TaskBudget, TaskBudgetReport,
};
use crate::catalog::{ModelCost, ModelCostTier};
use crate::model::ModelFailureKind;
use crate::session::{RawTaskRecord, SeqSpec, TaskLedgerUpsert};
use crate::types::SubmitKind;
use anyhow::{Result, anyhow, bail};
use serde_json::{Value, json};

pub(crate) const TASK_SESSION_MARKER: &str = "uat-core/task-session/v1";
pub const MAX_TASK_PAGE_SIZE: usize = 512;

pub(crate) fn task_session_marker_value() -> Value {
    json!({"version": 1})
}

pub(crate) struct TaskWriteGuard<'a> {
    epoch: &'a std::sync::atomic::AtomicU64,
}

impl<'a> TaskWriteGuard<'a> {
    pub(crate) fn from_epoch(epoch: &'a std::sync::atomic::AtomicU64) -> Self {
        Self { epoch }
    }
}

impl Drop for TaskWriteGuard<'_> {
    fn drop(&mut self) {
        self.epoch.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    }
}

tokio::task_local! {
    static CURRENT_TASK_EXECUTION: TaskExecutionContext;
}

/// Per-turn execution context exposed to model hooks, approvals, and tools.
#[derive(Clone, Debug, PartialEq)]
pub struct TaskExecutionContext {
    /// Persistent main task ID (`pending_inputs.id`) for this turn.
    pub input_id: u64,
    /// Output schema bound to this task before its first model request.
    pub output_schema: Option<Value>,
}

impl TaskExecutionContext {
    pub(crate) fn scope<F: std::future::Future>(
        &self,
        future: F,
    ) -> impl std::future::Future<Output = F::Output> {
        CURRENT_TASK_EXECUTION.scope(self.clone(), future)
    }
}

/// Main task context of the model/tool future currently being polled, if any.
pub fn current_task_context() -> Option<TaskExecutionContext> {
    CURRENT_TASK_EXECUTION.try_with(Clone::clone).ok()
}

/// Per-task options supplied at `submit_task` time.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TaskOptions {
    pub budget: Option<TaskBudget>,
    pub output_schema: Option<Value>,
}

impl TaskOptions {
    pub fn validate(&self) -> Result<()> {
        if let Some(budget) = &self.budget {
            budget.validate()?;
        }
        if let Some(schema) = &self.output_schema
            && !schema.is_object()
        {
            bail!("task output_schema must be a JSON object");
        }
        Ok(())
    }
}

/// Lifecycle state of one durable task or absorbed input.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TaskState {
    Queued,
    Running,
    Absorbed,
    Completed,
    Failed,
    Cancelled,
    Unexecuted,
    Interrupted,
}

impl TaskState {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Failed | Self::Cancelled | Self::Unexecuted | Self::Interrupted
        )
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Absorbed => "absorbed",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Unexecuted => "unexecuted",
            Self::Interrupted => "interrupted",
        }
    }

    pub(crate) fn from_sql(text: &str) -> Result<Self> {
        match text {
            "queued" => Ok(Self::Queued),
            "running" => Ok(Self::Running),
            "absorbed" => Ok(Self::Absorbed),
            "completed" => Ok(Self::Completed),
            "failed" => Ok(Self::Failed),
            "cancelled" => Ok(Self::Cancelled),
            "unexecuted" => Ok(Self::Unexecuted),
            "interrupted" => Ok(Self::Interrupted),
            other => bail!("unknown task state {other:?}"),
        }
    }
}

/// Structured cause of a failed turn, persisted in `task_records.cause`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TaskFailureKind {
    BudgetExceeded,
    InvalidOutput,
    ModelHookRejected,
    ModelHookTimeout,
    ModelTimeout,
    Model,
    Other,
}

impl TaskFailureKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::BudgetExceeded => "budget_exceeded",
            Self::InvalidOutput => "invalid_output",
            Self::ModelHookRejected => "model_hook_rejected",
            Self::ModelHookTimeout => "model_hook_timeout",
            Self::ModelTimeout => "model_timeout",
            Self::Model => "model",
            Self::Other => "other",
        }
    }

    pub(crate) fn from_sql(text: &str) -> Self {
        match text {
            "budget_exceeded" => Self::BudgetExceeded,
            "invalid_output" => Self::InvalidOutput,
            "model_hook_rejected" => Self::ModelHookRejected,
            "model_hook_timeout" => Self::ModelHookTimeout,
            "model_timeout" => Self::ModelTimeout,
            "model" => Self::Model,
            _ => Self::Other,
        }
    }
}

/// Typed error hooks can return to classify terminal failure without string parsing.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TaskFailure {
    pub kind: TaskFailureKind,
    pub message: String,
}

impl TaskFailure {
    pub fn new(kind: TaskFailureKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for TaskFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for TaskFailure {}

/// Synchronous validator run on managed `Completed` turns before terminal commit.
pub trait TaskOutputValidator: Send + Sync {
    fn validate(
        &self,
        input_id: u64,
        schema: Option<&Value>,
        text: Option<&str>,
    ) -> std::result::Result<(), String>;
}

/// Self-contained persisted view of one task input.
#[derive(Clone, Debug, PartialEq)]
pub struct TaskRecord {
    pub input_id: u64,
    pub kind: SubmitKind,
    pub state: TaskState,
    pub absorbed_by: Option<u64>,
    pub text: Option<String>,
    pub reason: Option<String>,
    pub budget: Option<TaskBudgetReport>,
    pub output_schema: Option<Value>,
    pub cause: Option<TaskFailureKind>,
    pub start_sequence: Option<u64>,
    pub end_sequence: Option<u64>,
    pub orphaned: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TaskPage {
    pub tasks: Vec<TaskRecord>,
    pub next_after: Option<u64>,
    pub has_more: bool,
}

pub(crate) fn task_record_from_raw(raw: RawTaskRecord, orphaned: bool) -> Result<TaskRecord> {
    let budget = raw
        .budget_json
        .as_deref()
        .map(|text| serde_json::from_str::<Value>(text).map_err(|e| anyhow!(e)))
        .transpose()?
        .as_ref()
        .map(budget_report_from_json)
        .transpose()?;
    let output_schema = raw
        .output_schema_json
        .as_deref()
        .map(|text| serde_json::from_str::<Value>(text).map_err(|e| anyhow!(e)))
        .transpose()?;
    let input_id = u64::try_from(raw.input_id).map_err(|_| anyhow!("negative task input_id"))?;
    let kind = match raw.kind.as_str() {
        "prompt" => SubmitKind::Prompt,
        "steer" => SubmitKind::Steer,
        other => bail!("unknown task kind {other:?}"),
    };
    Ok(TaskRecord {
        input_id,
        kind,
        state: TaskState::from_sql(&raw.state)?,
        absorbed_by: raw
            .absorbed_by
            .map(|id| u64::try_from(id).map_err(|_| anyhow!("negative absorbed_by")))
            .transpose()?,
        text: raw.result_text,
        reason: raw.reason,
        budget,
        output_schema,
        cause: raw.cause.as_deref().map(TaskFailureKind::from_sql),
        start_sequence: raw
            .start_sequence
            .map(|seq| u64::try_from(seq).map_err(|_| anyhow!("negative start_sequence")))
            .transpose()?,
        end_sequence: raw
            .end_sequence
            .map(|seq| u64::try_from(seq).map_err(|_| anyhow!("negative end_sequence")))
            .transpose()?,
        orphaned,
    })
}

/// Classify a failed turn's cause via typed errors only (never message strings).
pub(crate) fn task_failure_cause(
    error: &anyhow::Error,
    budget_exceeded: Option<&BudgetExceeded>,
) -> TaskFailureKind {
    if let Some(failure) = error.chain().find_map(|c| c.downcast_ref::<TaskFailure>()) {
        return failure.kind;
    }
    if budget_exceeded.is_some()
        || error
            .chain()
            .any(|c| c.downcast_ref::<BudgetExceeded>().is_some())
    {
        return TaskFailureKind::BudgetExceeded;
    }
    if let Some(kind) = crate::model::model_failure_kind(error) {
        return match kind {
            ModelFailureKind::Timeout => TaskFailureKind::ModelTimeout,
            _ => TaskFailureKind::Model,
        };
    }
    TaskFailureKind::Other
}

pub(crate) fn budget_report_to_json(report: &TaskBudgetReport) -> Value {
    let budget = &report.budget;
    let usage = &report.usage;
    json!({
        "budget": {
            "max_model_calls": budget.max_model_calls,
            "max_tokens": budget.max_tokens,
            "max_cost_usd": budget.max_cost_usd,
            "pricing": model_pricing_to_json(&budget.pricing),
        },
        "usage": {
            "model_calls": usage.model_calls,
            "input_tokens": usage.input_tokens,
            "output_tokens": usage.output_tokens,
            "reasoning_tokens": usage.reasoning_tokens,
            "cache_read_tokens": usage.cache_read_tokens,
            "cache_write_tokens": usage.cache_write_tokens,
            "cost_usd": usage.cost_usd,
            "usage_reports": usage.usage_reports,
            "unpriced_reports": usage.unpriced_reports,
        },
        "exceeded_kind": report.exceeded.as_ref().map(|e| e.kind.as_str()),
    })
}

fn model_pricing_to_json(pricing: &ModelPricing) -> Value {
    match pricing {
        ModelPricing::Auto => Value::String("auto".to_string()),
        ModelPricing::Unknown => Value::String("unknown".to_string()),
        ModelPricing::Known(cost) => {
            let tiers = cost
                .tiers
                .iter()
                .map(|tier| {
                    json!({
                        "input_tokens_above": tier.input_tokens_above,
                        "input": tier.input,
                        "output": tier.output,
                        "cache_read": tier.cache_read,
                        "cache_write": tier.cache_write,
                    })
                })
                .collect::<Vec<_>>();
            json!({
                "known": {
                    "input": cost.input,
                    "output": cost.output,
                    "cache_read": cost.cache_read,
                    "cache_write": cost.cache_write,
                    "tiers": tiers,
                }
            })
        }
    }
}

fn model_pricing_from_json(value: &Value) -> Result<ModelPricing> {
    if let Some(tag) = value.as_str() {
        return match tag {
            "auto" => Ok(ModelPricing::Auto),
            "unknown" => Ok(ModelPricing::Unknown),
            other => bail!("unknown pricing tag {other:?}"),
        };
    }
    let rates = value
        .get("known")
        .ok_or_else(|| anyhow!("pricing object missing known field"))?;
    let tiers = rates
        .get("tiers")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|tier| {
            Ok(ModelCostTier {
                input_tokens_above: req_u64(tier, "input_tokens_above")?,
                input: req_f64(tier, "input")?,
                output: req_f64(tier, "output")?,
                cache_read: req_f64(tier, "cache_read")?,
                cache_write: req_f64(tier, "cache_write")?,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(ModelPricing::Known(ModelCost {
        input: req_f64(rates, "input")?,
        output: req_f64(rates, "output")?,
        cache_read: req_f64(rates, "cache_read")?,
        cache_write: req_f64(rates, "cache_write")?,
        tiers,
    }))
}

fn budget_limit_kind_from_str(text: &str) -> Result<BudgetLimitKind> {
    match text {
        "model_calls" => Ok(BudgetLimitKind::ModelCalls),
        "tokens" => Ok(BudgetLimitKind::Tokens),
        "cost" => Ok(BudgetLimitKind::Cost),
        "unknown_price" => Ok(BudgetLimitKind::UnknownPrice),
        other => bail!("unknown budget limit kind {other:?}"),
    }
}

pub(crate) fn budget_report_from_json(value: &Value) -> Result<TaskBudgetReport> {
    let budget_value = value
        .get("budget")
        .ok_or_else(|| anyhow!("budget report missing budget"))?;
    let usage_value = value
        .get("usage")
        .ok_or_else(|| anyhow!("budget report missing usage"))?;
    let budget = TaskBudget {
        max_model_calls: budget_value.get("max_model_calls").and_then(Value::as_u64),
        max_tokens: budget_value.get("max_tokens").and_then(Value::as_u64),
        max_cost_usd: budget_value.get("max_cost_usd").and_then(Value::as_f64),
        pricing: budget_value
            .get("pricing")
            .map(model_pricing_from_json)
            .transpose()?
            .unwrap_or_default(),
    };
    let usage = BudgetConsumption {
        model_calls: req_u64(usage_value, "model_calls")?,
        input_tokens: req_u64(usage_value, "input_tokens")?,
        output_tokens: req_u64(usage_value, "output_tokens")?,
        reasoning_tokens: req_u64(usage_value, "reasoning_tokens")?,
        cache_read_tokens: req_u64(usage_value, "cache_read_tokens")?,
        cache_write_tokens: req_u64(usage_value, "cache_write_tokens")?,
        cost_usd: req_f64(usage_value, "cost_usd")?,
        usage_reports: req_u64(usage_value, "usage_reports")?,
        unpriced_reports: req_u64(usage_value, "unpriced_reports")?,
    };
    let exceeded = value
        .get("exceeded_kind")
        .and_then(Value::as_str)
        .map(budget_limit_kind_from_str)
        .transpose()?
        .map(|kind| BudgetExceeded {
            kind,
            budget: budget.clone(),
            usage: usage.clone(),
        });
    Ok(TaskBudgetReport {
        budget,
        usage,
        exceeded,
    })
}

fn req_u64(value: &Value, key: &str) -> Result<u64> {
    value
        .get(key)
        .and_then(Value::as_u64)
        .ok_or_else(|| anyhow!("missing u64 field {key}"))
}

fn req_f64(value: &Value, key: &str) -> Result<f64> {
    value
        .get(key)
        .and_then(Value::as_f64)
        .ok_or_else(|| anyhow!("missing f64 field {key}"))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TaskReceipt {
    pub input_id: u64,
    pub kind: SubmitKind,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TaskCancelResult {
    CancelledQueued,
    CancellationRequested,
    Absorbed { main_input_id: u64 },
    AlreadySettled,
    NotFound,
    Orphaned,
}

impl super::AgentRuntime {
    pub async fn submit_task(
        self: &std::sync::Arc<Self>,
        prompt: crate::agent::AgentPrompt,
        kind: SubmitKind,
        options: TaskOptions,
    ) -> Result<TaskReceipt> {
        use super::{PendingMessage, PendingMessageEntry};
        if !self.task_session() || !self.task_authorized() {
            bail!("submit_task requires a task session opened via open_task_root");
        }
        if self.task_reconcile_required() {
            bail!("task session requires reconcile_tasks before submitting new tasks");
        }
        options.validate()?;
        if options.output_schema.is_some() && self.task_output_validator().is_none() {
            bail!("task output_schema requires a task output validator");
        }
        let (prompt, content) = self.prepared_submission(prompt).await?;
        let entry_budget = Some(options.budget.clone().unwrap_or_default());
        let mut task_row = TaskLedgerUpsert::insert(0, kind, TaskState::Queued.as_str());
        task_row.output_schema_json = options
            .output_schema
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        let (id, admitted_kind) = {
            let _active = self.active_turn.lock().await;
            let mut pending = self.pending.lock().await;
            if self
                .shutting_down
                .load(std::sync::atomic::Ordering::Acquire)
            {
                bail!("Agent runtime is shutting down");
            }
            let admitted_kind = match kind {
                SubmitKind::Steer if !pending.accepting => SubmitKind::Prompt,
                k => k,
            };
            task_row.kind = admitted_kind;
            let _guard = self.task_write_guard();
            let persistent_id = self
                .session
                .add_pending_task_input(admitted_kind, &prompt, &content, true, task_row)
                .await?;
            let id = u64::try_from(persistent_id).map_err(|_| anyhow!("invalid task input id"))?;
            let entry = PendingMessageEntry {
                persistent_id: Some(persistent_id),
                message: PendingMessage {
                    id,
                    text: prompt.clone(),
                    kind: Self::pending_message_kind(admitted_kind),
                },
                content,
                visible: true,
                budget: entry_budget,
                managed: true,
                output_schema: options.output_schema,
            };
            pending.messages.push_back(entry);
            self.mark_task_live(id, true);
            self.publish_pending(&pending);
            drop(_guard);
            (id, admitted_kind)
        };
        self.notify_task_change();
        if admitted_kind == SubmitKind::Prompt {
            self.start_accepted_prompt().await?;
        }
        Ok(TaskReceipt {
            input_id: id,
            kind: admitted_kind,
        })
    }

    pub async fn cancel_task(&self, input_id: u64) -> Result<TaskCancelResult> {
        if !self.task_session() {
            return Ok(TaskCancelResult::NotFound);
        }
        let id_i64 = i64::try_from(input_id).map_err(|_| anyhow!("invalid task input_id"))?;
        if let Some(record) = self.task_result(input_id).await?
            && let Some(main) = record.absorbed_by
        {
            return Ok(TaskCancelResult::Absorbed {
                main_input_id: main,
            });
        }

        let removed_from_queue = {
            let _active = self.active_turn.lock().await;
            let mut pending = self.pending.lock().await;
            if let Some(index) = pending
                .messages
                .iter()
                .position(|entry| entry.managed && entry.message.id == input_id)
            {
                let entry_kind = super::submit_kind_of(pending.messages[index].message.kind);
                let mut update =
                    TaskLedgerUpsert::update(id_i64, entry_kind, TaskState::Cancelled.as_str());
                update.reason = Some("cancelled before delivery".to_string());
                update.end_sequence = SeqSpec::None;
                {
                    let _guard = self.task_write_guard();
                    self.session
                        .append_batch_with_tasks(vec![], vec![id_i64], vec![update])
                        .await?;
                    self.mark_task_live(input_id, false);
                }
                pending.messages.remove(index);
                self.publish_pending(&pending);
                true
            } else {
                false
            }
        };
        if removed_from_queue {
            self.notify_task_change();
            return Ok(TaskCancelResult::CancelledQueued);
        }

        let sent_active = {
            let active = self.active_turn.lock().await;
            if let Some(turn) = active.as_ref()
                && !turn.handle.is_finished()
                && turn.submission_id == input_id
            {
                turn.cancel
                    .send(Some(super::TurnCancellation::User))
                    .is_ok()
            } else {
                false
            }
        };
        if sent_active {
            return Ok(TaskCancelResult::CancellationRequested);
        }

        if let Some(record) = self.task_result(input_id).await? {
            if let Some(main) = record.absorbed_by {
                return Ok(TaskCancelResult::Absorbed {
                    main_input_id: main,
                });
            }
            if record.state.is_terminal() {
                return Ok(TaskCancelResult::AlreadySettled);
            }
            if record.orphaned {
                return Ok(TaskCancelResult::Orphaned);
            }
            return Ok(TaskCancelResult::CancellationRequested);
        }
        Ok(TaskCancelResult::NotFound)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{AgentHost, AgentSpec};
    use crate::model::{ModelBackend, ModelDelta, ModelFailure, ModelRequest, ModelResponse};
    use crate::runtime::{AgentRuntime, TaskBudget, TurnOutcome};
    use crate::session::{EventKind, SeqSpec, TaskLedgerUpsert};
    use anyhow::Result;
    use async_trait::async_trait;
    use rig::completion::FinishReason;
    use serde_json::json;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use tokio::sync::mpsc;
    use tokio::time::{Duration, timeout};

    const TIMEOUT: Duration = Duration::from_secs(10);

    struct NoopBackend {
        calls: AtomicUsize,
        responses: Mutex<VecDeque<ModelResponse>>,
    }

    #[async_trait]
    impl ModelBackend for NoopBackend {
        async fn complete(
            &self,
            _request: ModelRequest,
            _deltas: mpsc::UnboundedSender<ModelDelta>,
        ) -> Result<ModelResponse> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(self
                .responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| ModelResponse {
                    content: vec![rig::message::AssistantContent::text("unexpected")],
                    usage: None,
                    context_tokens: None,
                    finish_reason: Some(FinishReason::Stop),
                }))
        }
    }

    fn text_model_response(text: &str) -> ModelResponse {
        ModelResponse {
            content: vec![rig::message::AssistantContent::text(text)],
            usage: None,
            context_tokens: None,
            finish_reason: Some(FinishReason::Stop),
        }
    }

    async fn task_host(
        root: &std::path::Path,
        responses: Vec<ModelResponse>,
    ) -> Result<(AgentHost, AgentSpec, Arc<NoopBackend>)> {
        let backend = Arc::new(NoopBackend {
            calls: AtomicUsize::new(0),
            responses: Mutex::new(responses.into()),
        });
        let host = AgentHost::builder()
            .working_directory(root)
            .data_directory(root)
            .builtin_plugins(false)
            .local_tools_only(true)
            .model_backend(backend.clone(), Default::default())
            .build()
            .await?;
        let spec = AgentSpec::root("fake", "fake-model", Default::default(), root);
        Ok((host, spec, backend))
    }

    struct RecordingValidator;

    impl TaskOutputValidator for RecordingValidator {
        fn validate(
            &self,
            _input_id: u64,
            _schema: Option<&Value>,
            _text: Option<&str>,
        ) -> std::result::Result<(), String> {
            Ok(())
        }
    }

    #[test]
    fn task_options_and_failure_classification_and_context() -> Result<()> {
        assert!(
            TaskOptions {
                output_schema: Some(json!("not-object")),
                ..TaskOptions::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            TaskOptions {
                output_schema: Some(json!({"type": "object"})),
                ..TaskOptions::default()
            }
            .validate()
            .is_ok()
        );

        let hook_timeout = anyhow::Error::new(TaskFailure::new(
            TaskFailureKind::ModelHookTimeout,
            "hook deadline",
        ));
        assert_eq!(
            task_failure_cause(&hook_timeout, None),
            TaskFailureKind::ModelHookTimeout
        );
        let hook_reject = anyhow::Error::new(TaskFailure::new(
            TaskFailureKind::ModelHookRejected,
            "hook denied",
        ))
        .context("outer wrapper");
        assert_eq!(
            task_failure_cause(&hook_reject, None),
            TaskFailureKind::ModelHookRejected
        );
        let provider_timeout = anyhow::Error::new(ModelFailure::new(
            ModelFailureKind::Timeout,
            "provider timed out",
        ));
        assert_eq!(
            task_failure_cause(&provider_timeout, None),
            TaskFailureKind::ModelTimeout
        );
        let provider_other = anyhow::Error::new(ModelFailure::new(
            ModelFailureKind::RateLimit,
            "rate limited",
        ));
        assert_eq!(
            task_failure_cause(&provider_other, None),
            TaskFailureKind::Model
        );
        assert_eq!(
            task_failure_cause(&anyhow::anyhow!("other failure"), None),
            TaskFailureKind::Other
        );

        // Budget JSON roundtrip is lossless.
        let report = TaskBudgetReport {
            budget: TaskBudget {
                max_model_calls: Some(3),
                max_tokens: Some(500),
                max_cost_usd: Some(0.25),
                pricing: ModelPricing::Known(ModelCost {
                    input: 2.0,
                    output: 4.0,
                    cache_read: 0.5,
                    cache_write: 1.0,
                    tiers: vec![ModelCostTier {
                        input_tokens_above: 100_000,
                        input: 3.0,
                        output: 5.0,
                        cache_read: 0.25,
                        cache_write: 2.0,
                    }],
                }),
            },
            usage: BudgetConsumption {
                model_calls: 2,
                input_tokens: 100,
                output_tokens: 50,
                reasoning_tokens: 10,
                cache_read_tokens: 20,
                cache_write_tokens: 5,
                cost_usd: 0.125,
                usage_reports: 2,
                unpriced_reports: 0,
            },
            exceeded: Some(BudgetExceeded {
                kind: BudgetLimitKind::Tokens,
                budget: TaskBudget::default(),
                usage: BudgetConsumption::default(),
            }),
        };
        let encoded = budget_report_to_json(&report);
        let decoded = budget_report_from_json(&encoded)?;
        let mut expected = report.clone();
        expected.exceeded = expected.exceeded.as_ref().map(|e| BudgetExceeded {
            kind: e.kind,
            budget: report.budget.clone(),
            usage: report.usage.clone(),
        });
        assert_eq!(decoded, expected);
        Ok(())
    }

    #[tokio::test]
    async fn task_execution_context_is_isolated_across_concurrent_tasks() {
        let ctx_a = TaskExecutionContext {
            input_id: 101,
            output_schema: Some(json!({"title": "a"})),
        };
        let ctx_b = TaskExecutionContext {
            input_id: 202,
            output_schema: Some(json!({"title": "b"})),
        };
        assert!(current_task_context().is_none());
        let (seen_a, seen_b) = tokio::join!(
            ctx_a.scope(async {
                assert_eq!(current_task_context(), Some(ctx_a.clone()));
                tokio::task::yield_now().await;
                tokio::task::yield_now().await;
                current_task_context()
            }),
            ctx_b.scope(async {
                assert_eq!(current_task_context(), Some(ctx_b.clone()));
                tokio::task::yield_now().await;
                current_task_context()
            }),
        );
        assert_eq!(seen_a, Some(ctx_a));
        assert_eq!(seen_b, Some(ctx_b));
        assert!(current_task_context().is_none());
    }

    #[tokio::test]
    async fn ledger_queries_paginate_resolve_absorbed_and_wait_by_id() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (host, spec, _backend) = task_host(dir.path(), vec![]).await?;
        let handle = host
            .open_task_root(None, spec, "task-owner", json!({"id": 1}))
            .await?;
        let runtime = &handle.services().runtime;
        assert!(runtime.task_session());
        assert!(!runtime.task_reconcile_required());
        assert!(runtime.session().is_persisted().await);

        // Validator is set-once: same Arc is idempotent, replacement or clearing fails.
        let validator: Arc<dyn TaskOutputValidator> = Arc::new(RecordingValidator);
        let other_validator: Arc<dyn TaskOutputValidator> = Arc::new(RecordingValidator);
        runtime.set_task_output_validator(None).await?;
        runtime
            .set_task_output_validator(Some(validator.clone()))
            .await?;
        runtime
            .set_task_output_validator(Some(validator.clone()))
            .await?;
        assert!(
            runtime
                .set_task_output_validator(Some(other_validator))
                .await
                .is_err()
        );
        assert!(runtime.set_task_output_validator(None).await.is_err());

        // Default session API works and writes zero task rows.
        let default_dir = tempfile::tempdir()?;
        let (default_host, default_spec, _) =
            task_host(default_dir.path(), vec![text_model_response("plain ok")]).await?;
        let default_handle = default_host.open_root(None, default_spec.clone()).await?;
        let plain = default_handle
            .settle_turn("hello", Default::default())
            .await?;
        assert_eq!(plain.outcome, TurnOutcome::Completed);
        assert!(
            default_handle
                .services()
                .runtime
                .session()
                .load_task_records_page(0, 512)
                .await?
                .is_empty()
        );
        default_handle.close().await;
        let reopened_plain = default_host
            .open_root(Some(default_handle.session_id()), default_spec)
            .await?;
        reopened_plain.close().await;

        // Seed 5 task rows for pagination plus a main/absorbed pair.
        for id in 10..15_i64 {
            runtime
                .session()
                .append_batch_with_tasks(
                    vec![],
                    vec![],
                    vec![TaskLedgerUpsert::insert(
                        id,
                        SubmitKind::Prompt,
                        TaskState::Completed.as_str(),
                    )],
                )
                .await?;
        }
        assert!(runtime.task_results(None, 0).await.is_err());
        assert!(
            runtime
                .task_results(None, MAX_TASK_PAGE_SIZE + 1)
                .await
                .is_err()
        );

        let page1 = runtime.task_results(None, 2).await?;
        assert_eq!(page1.tasks.len(), 2);
        assert_eq!(page1.tasks[0].input_id, 10);
        assert_eq!(page1.tasks[1].input_id, 11);
        assert!(page1.has_more);
        let page2 = runtime.task_results(page1.next_after, 2).await?;
        assert_eq!(page2.tasks.len(), 2);
        assert_eq!(page2.tasks[0].input_id, 12);
        assert!(page2.has_more);
        let page3 = runtime.task_results(page2.next_after, 2).await?;
        assert_eq!(page3.tasks.len(), 1);
        assert_eq!(page3.tasks[0].input_id, 14);
        assert!(!page3.has_more);
        assert_eq!(page3.next_after, None);

        let mut main = TaskLedgerUpsert::insert(20, SubmitKind::Prompt, "completed");
        main.result_text = Some("shared answer".to_string());
        let budget_report = TaskBudgetReport {
            budget: TaskBudget::default(),
            usage: BudgetConsumption {
                model_calls: 1,
                ..BudgetConsumption::default()
            },
            exceeded: None,
        };
        main.budget_json = Some(serde_json::to_string(&budget_report_to_json(
            &budget_report,
        ))?);
        main.cause = Some("model_timeout".to_string());
        main.end_sequence = SeqSpec::Value(77);
        let mut absorbed = TaskLedgerUpsert::insert(21, SubmitKind::Steer, "completed");
        absorbed.absorbed_by = Some(20);
        runtime
            .session()
            .append_batch_with_tasks(vec![], vec![], vec![main, absorbed])
            .await?;
        let absorbed_view = runtime.task_result(21).await?.unwrap();
        assert_eq!(absorbed_view.absorbed_by, Some(20));
        assert_eq!(absorbed_view.text.as_deref(), Some("shared answer"));
        assert_eq!(absorbed_view.budget, Some(budget_report));
        assert_eq!(absorbed_view.cause, Some(TaskFailureKind::ModelTimeout));

        // Orphan and unknown waits return immediately.
        let mut orphan = TaskLedgerUpsert::insert(30, SubmitKind::Prompt, "running");
        orphan.start_sequence = SeqSpec::Value(5);
        runtime
            .session()
            .append_batch_with_tasks(vec![], vec![], vec![orphan])
            .await?;
        let orphan_wait = timeout(Duration::from_millis(300), runtime.wait_for_task(30)).await??;
        assert!(orphan_wait.is_some_and(|r| r.state == TaskState::Running && r.orphaned));
        assert!(
            timeout(Duration::from_millis(300), runtime.wait_for_task(99999))
                .await??
                .is_none()
        );

        // Live task waits until terminal transaction commits and notify fires; all waiters wake.
        let mut live = TaskLedgerUpsert::insert(40, SubmitKind::Prompt, "running");
        live.start_sequence = SeqSpec::Value(10);
        runtime
            .session()
            .append_batch_with_tasks(vec![], vec![], vec![live])
            .await?;
        runtime.mark_task_live(40, true);
        let live_view = runtime.task_result(40).await?.unwrap();
        assert!(!live_view.orphaned);

        let r = runtime.clone();
        let mut waiters = Vec::new();
        for _ in 0..3 {
            let r = r.clone();
            waiters.push(tokio::spawn(async move { r.wait_for_task(40).await }));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        for w in &waiters {
            assert!(
                !w.is_finished(),
                "live waiter must block while task is non-terminal"
            );
        }

        let mut done = TaskLedgerUpsert::update(40, SubmitKind::Prompt, "completed");
        done.result_text = Some("live answer".to_string());
        done.end_sequence = SeqSpec::BatchEnd;
        let events = runtime
            .session()
            .append_batch_with_tasks(vec![EventKind::TurnFinished], vec![], vec![done])
            .await?;
        runtime.mark_task_live(40, false);
        runtime.notify_task_change();

        for w in waiters {
            let got = timeout(TIMEOUT, w).await???.unwrap();
            assert_eq!(got.state, TaskState::Completed);
            assert_eq!(got.text.as_deref(), Some("live answer"));
            assert!(!got.orphaned);
            assert_eq!(got.end_sequence, events.last().map(|e| e.sequence));
        }

        // Commit before subscribing: wait_for_task still reads committed SQLite row.
        assert!(runtime.wait_for_task(40).await?.is_some());

        handle.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn task_open_paths_isolate_managed_leftovers_and_never_replay() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (host, spec, backend) = task_host(dir.path(), vec![]).await?;
        let handle = host
            .open_task_root(None, spec.clone(), "owner", json!({"k": "v"}))
            .await?;
        let session_id = handle.session_id().to_string();
        let session = handle.services().runtime.session().clone();

        // Simulate interrupted state: a queued managed input, an unfinished ledger row,
        // and a dirty tail without TurnFinished.
        let pending_id = session
            .add_pending_input(SubmitKind::Prompt, "leftover B", &[], true)
            .await?;
        session
            .append_batch(vec![EventKind::User {
                text: "prior".to_string(),
            }])
            .await?;
        session
            .append_batch(vec![EventKind::Error {
                text: "crashed mid-turn".to_string(),
            }])
            .await?;
        session
            .append_batch_with_tasks(
                vec![],
                vec![],
                vec![TaskLedgerUpsert::insert(
                    pending_id,
                    SubmitKind::Prompt,
                    TaskState::Queued.as_str(),
                )],
            )
            .await?;
        assert_eq!(session.pending_inputs().await?.len(), 1);
        handle.close().await;

        // Ordinary open_root (auto-resume on normal sessions) must not run task leftovers.
        let plain_open = host.open_root(Some(&session_id), spec.clone()).await?;
        let plain_runtime = plain_open.services().runtime.clone();
        assert!(plain_runtime.task_session());
        assert!(plain_runtime.task_reconcile_required());
        assert_eq!(backend.calls.load(Ordering::SeqCst), 0);
        assert!(!plain_runtime.resume_pending().await?);
        assert!(
            plain_open
                .submit("plain", SubmitKind::Prompt)
                .await
                .is_err()
        );
        assert!(
            plain_open
                .settle_turn("plain", Default::default())
                .await
                .is_err()
        );
        assert_eq!(backend.calls.load(Ordering::SeqCst), 0);
        plain_open.close().await;

        // Clean-only task open rejects dirty/unreconciled session without running work.
        assert!(
            host.open_task_root(Some(&session_id), spec.clone(), "owner", json!({"k": "v"}))
                .await
                .is_err()
        );
        assert_eq!(backend.calls.load(Ordering::SeqCst), 0);

        // Reconcile open succeeds without replay and keeps pending rows intact.
        let reconcile = host
            .open_task_root_for_reconcile(&session_id, spec.clone(), "owner", json!({"k": "v"}))
            .await?;
        let runtime: &Arc<AgentRuntime> = &reconcile.services().runtime;
        assert!(runtime.task_session());
        assert!(runtime.task_reconcile_required());
        assert_eq!(backend.calls.load(Ordering::SeqCst), 0);
        assert_eq!(runtime.session().pending_inputs().await?.len(), 1);
        assert!(!runtime.resume_pending().await?);
        assert_eq!(backend.calls.load(Ordering::SeqCst), 0);

        let leftover_id = u64::try_from(pending_id).unwrap();
        let record = runtime.task_result(leftover_id).await?.unwrap();
        assert_eq!(record.state, TaskState::Queued);
        assert!(record.orphaned);
        let waited = timeout(
            Duration::from_millis(300),
            runtime.wait_for_task(leftover_id),
        )
        .await??;
        assert!(waited.is_some_and(|r| r.orphaned));

        // Wrong owner binding is rejected and starts nothing.
        reconcile.close().await;
        assert!(
            host.open_task_root_for_reconcile(
                &session_id,
                spec.clone(),
                "owner",
                json!({"wrong": true})
            )
            .await
            .is_err()
        );
        assert_eq!(backend.calls.load(Ordering::SeqCst), 0);
        Ok(())
    }

    #[tokio::test]
    async fn task_session_archive_unarchive_boundaries() -> Result<()> {
        use rig::message::{AssistantContent, Message, ToolCall, ToolCallId, ToolFunction};

        let dir = tempfile::tempdir()?;
        let (host, spec, backend) = task_host(dir.path(), vec![]).await?;
        let handle = host
            .open_task_root(None, spec.clone(), "owner", json!({"k": "v"}))
            .await?;
        let session_id = handle.session_id().to_string();

        for _ in 0..2 {
            handle.set_archived(true).await?;
            handle.set_archived(false).await?;
        }
        assert!(!handle.is_archived().await);
        handle.close().await;

        assert!(
            host.open_bound_root(Some(&session_id), spec.clone(), "owner", json!({"k": "v"}))
                .await
                .is_err()
        );
        let clean = host
            .open_task_root(Some(&session_id), spec.clone(), "owner", json!({"k": "v"}))
            .await?;
        assert!(!clean.services().runtime.task_reconcile_required());
        assert_eq!(backend.calls.load(Ordering::SeqCst), 0);

        let runtime = clean.services().runtime.clone();
        runtime
            .session()
            .append_batch_with_tasks(
                vec![EventKind::ModelMessage {
                    message: Message::Assistant {
                        id: None,
                        content: vec![AssistantContent::ToolCall(ToolCall::new(
                            ToolCallId::new("dangling-1").unwrap(),
                            ToolFunction::new("write".to_string(), json!({"path": "x"})),
                        ))],
                    },
                }],
                vec![],
                vec![TaskLedgerUpsert::insert(
                    500,
                    SubmitKind::Prompt,
                    TaskState::Running.as_str(),
                )],
            )
            .await?;
        clean.set_archived(true).await?;
        clean.set_archived(false).await?;
        assert!(!clean.is_archived().await);
        clean.close().await;

        assert!(
            host.open_task_root(Some(&session_id), spec.clone(), "owner", json!({"k": "v"}))
                .await
                .is_err()
        );
        let reconcile = host
            .open_task_root_for_reconcile(&session_id, spec.clone(), "owner", json!({"k": "v"}))
            .await?;
        let r = &reconcile.services().runtime;
        assert!(r.task_reconcile_required());
        assert_eq!(backend.calls.load(Ordering::SeqCst), 0);
        let history = r.session().model_history().await;
        let tool_calls = history
            .iter()
            .map(|m| match m {
                Message::Assistant { content, .. } => content
                    .iter()
                    .filter(|c| matches!(c, AssistantContent::ToolCall(_)))
                    .count(),
                _ => 0,
            })
            .sum::<usize>();
        assert_eq!(tool_calls, 1);
        let rec = r.task_result(500).await?.unwrap();
        assert_eq!(rec.state, TaskState::Running);
        assert!(rec.orphaned);
        reconcile.close().await;

        let archived_session = host
            .open_task_root(None, spec.clone(), "owner", json!({"k": "v"}))
            .await?;
        let archived_id = archived_session.session_id().to_string();
        archived_session.set_archived(true).await?;
        archived_session.close().await;
        assert!(
            host.open_task_root(Some(&archived_id), spec.clone(), "owner", json!({"k": "v"}))
                .await
                .is_err()
        );
        assert!(
            host.open_task_root_for_reconcile(&archived_id, spec, "owner", json!({"k": "v"}))
                .await
                .is_err()
        );
        assert_eq!(backend.calls.load(Ordering::SeqCst), 0);
        Ok(())
    }

    struct ControlledBackend {
        responses: std::sync::Mutex<VecDeque<Result<ModelResponse>>>,
        requests: std::sync::Mutex<Vec<ModelRequest>>,
        context_log: Arc<std::sync::Mutex<Vec<Option<TaskExecutionContext>>>>,
        pause_prepare: std::sync::atomic::AtomicBool,
        prepare_started: tokio::sync::Notify,
        prepare_release: tokio::sync::Notify,
        pause_second_request: std::sync::atomic::AtomicBool,
        second_request_started: tokio::sync::Notify,
        second_request_release: tokio::sync::Notify,
    }

    impl ControlledBackend {
        fn new(responses: Vec<Result<ModelResponse>>) -> Arc<Self> {
            Arc::new(Self {
                responses: std::sync::Mutex::new(responses.into()),
                requests: std::sync::Mutex::new(Vec::new()),
                context_log: Arc::new(std::sync::Mutex::new(Vec::new())),
                pause_prepare: std::sync::atomic::AtomicBool::new(false),
                prepare_started: tokio::sync::Notify::new(),
                prepare_release: tokio::sync::Notify::new(),
                pause_second_request: std::sync::atomic::AtomicBool::new(false),
                second_request_started: tokio::sync::Notify::new(),
                second_request_release: tokio::sync::Notify::new(),
            })
        }

        fn request_count(&self) -> usize {
            self.requests.lock().unwrap().len()
        }
    }

    #[async_trait]
    impl ModelBackend for ControlledBackend {
        async fn prepare(&self) -> Result<()> {
            if self.pause_prepare.load(Ordering::SeqCst) {
                self.prepare_started.notify_one();
                self.prepare_release.notified().await;
            }
            Ok(())
        }

        async fn complete(
            &self,
            request: ModelRequest,
            _deltas: mpsc::UnboundedSender<ModelDelta>,
        ) -> Result<ModelResponse> {
            let req_no = {
                let mut reqs = self.requests.lock().unwrap();
                reqs.push(request);
                reqs.len()
            };
            if self.pause_second_request.load(Ordering::SeqCst) && req_no == 2 {
                self.second_request_started.notify_one();
                self.second_request_release.notified().await;
            }
            self.context_log
                .lock()
                .unwrap()
                .push(current_task_context());
            tokio::task::yield_now().await;
            self.context_log
                .lock()
                .unwrap()
                .push(current_task_context());
            self.responses
                .lock()
                .unwrap()
                .pop_front()
                .expect("scripted backend exhausted")
        }
    }

    #[derive(Clone)]
    struct GateTool {
        calls: Arc<AtomicUsize>,
        started: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
        approval_log: Arc<std::sync::Mutex<Vec<Option<TaskExecutionContext>>>>,
        tool_log: Arc<std::sync::Mutex<Vec<Option<TaskExecutionContext>>>>,
    }

    #[async_trait]
    impl crate::plugin::ModelTool for GateTool {
        fn descriptor(&self) -> crate::plugin::ModelToolDescriptor {
            crate::plugin::ModelToolDescriptor {
                name: "gate_tool".to_string(),
                description: "test gate".to_string(),
                parameters: json!({"type":"object","properties":{},"required":[],"additionalProperties":false}),
            }
        }

        async fn execute(&self, _args: &Value) -> Result<crate::plugin::ModelToolOutput> {
            tokio::task::yield_now().await;
            self.approval_log
                .lock()
                .unwrap()
                .push(current_task_context());
            let prev = self.calls.fetch_add(1, Ordering::SeqCst);
            if prev == 0 {
                self.started.notify_one();
                self.release.notified().await;
            }
            self.tool_log.lock().unwrap().push(current_task_context());
            Ok("tool ok".to_string().into())
        }
    }

    #[derive(Clone)]
    struct GateToolPlugin(GateTool);

    #[async_trait]
    impl crate::plugin::Plugin for GateToolPlugin {
        fn model_tool_descriptors(&self) -> Vec<crate::plugin::ModelToolDescriptor> {
            vec![crate::plugin::ModelTool::descriptor(&self.0)]
        }

        fn register(&self, host: &mut crate::plugin::PluginHost<'_>) -> Result<()> {
            host.model_tools.register(self.0.clone())?;
            Ok(())
        }
    }

    fn tool_call_response(call_id: &str, name: &str) -> ModelResponse {
        use rig::message::{AssistantContent, ToolCall, ToolCallId, ToolFunction};
        ModelResponse {
            content: vec![AssistantContent::ToolCall(ToolCall::new(
                ToolCallId::new(call_id).unwrap(),
                ToolFunction::new(name.to_string(), json!({})),
            ))],
            usage: None,
            context_tokens: None,
            finish_reason: Some(FinishReason::ToolCalls),
        }
    }

    fn prompt_text(s: &str) -> crate::agent::AgentPrompt {
        crate::agent::AgentPrompt::text(s)
    }

    struct CtxHost {
        host: AgentHost,
        handle: crate::agent::AgentHandle,
        backend: Arc<ControlledBackend>,
        tool_calls: Arc<AtomicUsize>,
        tool_started: Arc<tokio::sync::Notify>,
        tool_release: Arc<tokio::sync::Notify>,
        approval_log: Arc<std::sync::Mutex<Vec<Option<TaskExecutionContext>>>>,
        tool_log: Arc<std::sync::Mutex<Vec<Option<TaskExecutionContext>>>>,
        _dir: tempfile::TempDir,
        spec: AgentSpec,
    }

    async fn ctx_host(
        responses: Vec<Result<ModelResponse>>,
        limits: crate::catalog::ModelLimits,
    ) -> Result<CtxHost> {
        let dir = tempfile::tempdir()?;
        let backend = ControlledBackend::new(responses);
        let tool_calls = Arc::new(AtomicUsize::new(0));
        let tool_started = Arc::new(tokio::sync::Notify::new());
        let tool_release = Arc::new(tokio::sync::Notify::new());
        let approval_log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let tool_log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let tool = GateTool {
            calls: tool_calls.clone(),
            started: tool_started.clone(),
            release: tool_release.clone(),
            approval_log: approval_log.clone(),
            tool_log: tool_log.clone(),
        };
        let host = AgentHost::builder()
            .working_directory(dir.path())
            .data_directory(dir.path())
            .builtin_plugins(false)
            .local_tools_only(true)
            .model_backend(backend.clone(), limits)
            .plugin(GateToolPlugin(tool))
            .build()
            .await?;
        let spec = AgentSpec::root("fake", "fake-model", Default::default(), dir.path());
        let handle = host
            .open_task_root(
                None,
                spec.clone(),
                "task-owner",
                json!({"owner": "task-owner"}),
            )
            .await?;
        Ok(CtxHost {
            host,
            handle,
            backend,
            tool_calls,
            tool_started,
            tool_release,
            approval_log,
            tool_log,
            _dir: dir,
            spec,
        })
    }

    #[tokio::test]
    async fn submit_admission_receipts_and_rejected_submissions_persist_nothing() -> Result<()> {
        let fx = ctx_host(
            vec![
                Ok(text_model_response("first ok")),
                Ok(text_model_response("second ok")),
            ],
            Default::default(),
        )
        .await?;
        let runtime = fx.handle.services().runtime.clone();

        assert!(
            runtime
                .submit_task(
                    prompt_text("needs schema"),
                    SubmitKind::Prompt,
                    TaskOptions {
                        output_schema: Some(json!({"type": "object"})),
                        ..TaskOptions::default()
                    },
                )
                .await
                .is_err()
        );
        assert!(runtime.task_results(None, 512).await?.tasks.is_empty());
        assert!(runtime.session().pending_inputs().await?.is_empty());

        runtime.set_task_reconcile_required(true);
        assert!(
            runtime
                .submit_task(
                    prompt_text("blocked"),
                    SubmitKind::Prompt,
                    TaskOptions::default()
                )
                .await
                .is_err()
        );
        assert!(runtime.task_results(None, 512).await?.tasks.is_empty());
        assert!(runtime.session().pending_inputs().await?.is_empty());
        runtime.set_task_reconcile_required(false);

        let a = runtime
            .submit_task(prompt_text("A"), SubmitKind::Prompt, TaskOptions::default())
            .await?;
        assert_eq!(a.kind, SubmitKind::Prompt);
        let a_done = timeout(TIMEOUT, runtime.wait_for_task(a.input_id))
            .await??
            .unwrap();
        assert_eq!(a_done.state, TaskState::Completed);
        assert_eq!(a_done.text.as_deref(), Some("first ok"));
        assert_eq!(a_done.input_id, a.input_id);

        let s = runtime
            .submit_task(
                prompt_text("idle steer"),
                SubmitKind::Steer,
                TaskOptions::default(),
            )
            .await?;
        assert_eq!(s.kind, SubmitKind::Prompt);
        assert_ne!(s.input_id, a.input_id);
        let s_done = timeout(TIMEOUT, runtime.wait_for_task(s.input_id))
            .await??
            .unwrap();
        assert_eq!(s_done.state, TaskState::Completed);
        assert_eq!(s_done.text.as_deref(), Some("second ok"));
        assert_eq!(s_done.absorbed_by, None);
        fx.handle.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn open_root_on_task_session_cannot_authorize_task_submission() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (host, spec, backend) = task_host(dir.path(), vec![]).await?;
        let task = host
            .open_task_root(
                None,
                spec.clone(),
                "task-owner",
                json!({"owner": "task-owner"}),
            )
            .await?;
        let session_id = task.session_id().to_string();
        assert!(task.services().runtime.task_authorized());
        task.close().await;

        let plain = host.open_root(Some(&session_id), spec).await?;
        assert!(plain.services().runtime.task_session());
        assert!(!plain.services().runtime.task_authorized());
        assert!(
            plain
                .services()
                .runtime
                .submit_task(
                    prompt_text("unauthorized"),
                    SubmitKind::Prompt,
                    TaskOptions::default(),
                )
                .await
                .is_err()
        );
        assert_eq!(backend.calls.load(Ordering::SeqCst), 0);
        plain.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn reserved_task_marker_key_cannot_be_used_as_owner() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (host, spec, _backend) = task_host(dir.path(), vec![]).await?;
        let marker_key = crate::runtime::tasks::TASK_SESSION_MARKER;

        assert!(
            host.open_bound_root(None, spec.clone(), marker_key, json!({"spoof": 1}))
                .await
                .is_err()
        );
        assert!(
            host.open_task_root(None, spec.clone(), marker_key, json!({"spoof": 1}))
                .await
                .is_err()
        );

        let plain = host.open_root(None, spec.clone()).await?;
        let plain_id = plain.session_id().to_string();
        assert!(!plain.services().runtime.task_session());
        assert!(
            plain
                .services()
                .runtime
                .session()
                .private_record(marker_key)
                .await
                .is_none()
        );
        plain.close().await;

        assert!(
            host.open_task_root(
                Some(&plain_id),
                spec.clone(),
                "someone",
                json!({"owner": "x"}),
            )
            .await
            .is_err()
        );
        let reopened = host.open_root(Some(&plain_id), spec).await?;
        assert!(!reopened.services().runtime.task_session());
        reopened.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn cancel_queued_tasks_never_execute_and_late_cancel_is_idempotent() -> Result<()> {
        let fx = ctx_host(
            vec![
                Ok(tool_call_response("c1", "gate_tool")),
                Ok(text_model_response("A done")),
                Ok(text_model_response("B unreached")),
            ],
            Default::default(),
        )
        .await?;
        let runtime = fx.handle.services().runtime.clone();
        let a = runtime
            .submit_task(
                prompt_text("task A"),
                SubmitKind::Prompt,
                TaskOptions::default(),
            )
            .await?;
        timeout(TIMEOUT, fx.tool_started.notified()).await?;

        let b = runtime
            .submit_task(
                prompt_text("UNIQUE_B_TEXT_12345"),
                SubmitKind::Prompt,
                TaskOptions::default(),
            )
            .await?;
        let s = runtime
            .submit_task(
                prompt_text("UNIQUE_S_TEXT_67890"),
                SubmitKind::Steer,
                TaskOptions::default(),
            )
            .await?;
        assert_eq!(s.kind, SubmitKind::Steer);

        assert_eq!(
            runtime.cancel_task(s.input_id).await?,
            TaskCancelResult::CancelledQueued
        );
        assert_eq!(
            runtime.cancel_task(b.input_id).await?,
            TaskCancelResult::CancelledQueued
        );
        assert!(runtime.session().pending_inputs().await?.is_empty());
        for id in [b.input_id, s.input_id] {
            let r = runtime.task_result(id).await?.unwrap();
            assert_eq!(r.state, TaskState::Cancelled);
            assert!(!r.orphaned);
            assert_eq!(r.start_sequence, None);
            assert_eq!(r.end_sequence, None);
        }

        fx.tool_release.notify_one();
        let a_done = timeout(TIMEOUT, runtime.wait_for_task(a.input_id))
            .await??
            .unwrap();
        assert_eq!(a_done.state, TaskState::Completed);
        assert_eq!(a_done.text.as_deref(), Some("A done"));
        timeout(TIMEOUT, runtime.wait_until_idle()).await?;
        assert_eq!(fx.backend.request_count(), 2);
        let req_json = serde_json::to_string(
            &fx.backend
                .requests
                .lock()
                .unwrap()
                .iter()
                .map(|r| &r.history)
                .collect::<Vec<_>>(),
        )?;
        assert!(!req_json.contains("UNIQUE_B_TEXT_12345"));
        assert!(!req_json.contains("UNIQUE_S_TEXT_67890"));

        assert_eq!(
            runtime.cancel_task(b.input_id).await?,
            TaskCancelResult::AlreadySettled
        );
        assert_eq!(
            runtime.cancel_task(a.input_id).await?,
            TaskCancelResult::AlreadySettled
        );
        assert_eq!(
            runtime.cancel_task(999_999).await?,
            TaskCancelResult::NotFound
        );
        assert_eq!(
            runtime
                .task_result(a.input_id)
                .await?
                .unwrap()
                .text
                .as_deref(),
            Some("A done")
        );

        // Reopen and verify cancelled inputs never resurrect and never run.
        let session_id = fx.handle.session_id().to_string();
        let host = fx.host.clone();
        fx.handle.close().await;
        let reopened = host
            .open_task_root(
                Some(&session_id),
                fx.spec.clone(),
                "task-owner",
                json!({"owner": "task-owner"}),
            )
            .await?;
        assert_eq!(
            reopened
                .services()
                .runtime
                .task_result(b.input_id)
                .await?
                .unwrap()
                .state,
            TaskState::Cancelled
        );
        assert_eq!(fx.backend.request_count(), 2);
        let events = reopened.services().runtime.session().snapshot().await?;
        let users = events
            .iter()
            .filter(|e| matches!(e.kind, EventKind::User { .. }))
            .count();
        assert_eq!(users, 1, "only A ever produced a User event");
        reopened.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn cancel_before_delivery_in_prepare_never_resurrects_and_reopens_clean() -> Result<()> {
        let fx = ctx_host(
            vec![
                Ok(text_model_response("prev ok")),
                Ok(text_model_response("should never run")),
                Ok(text_model_response("next task ok")),
            ],
            Default::default(),
        )
        .await?;
        let runtime = fx.handle.services().runtime.clone();
        let p = runtime
            .submit_task(
                prompt_text("prev task"),
                SubmitKind::Prompt,
                TaskOptions::default(),
            )
            .await?;
        let p_done = timeout(TIMEOUT, runtime.wait_for_task(p.input_id))
            .await??
            .unwrap();
        let (p_start, p_end) = (p_done.start_sequence.unwrap(), p_done.end_sequence.unwrap());
        fx.backend.pause_prepare.store(true, Ordering::SeqCst);
        let calls_before_a = fx.backend.request_count();
        let a = runtime
            .submit_task(
                prompt_text("cancel in prepare"),
                SubmitKind::Prompt,
                TaskOptions::default(),
            )
            .await?;
        timeout(TIMEOUT, fx.backend.prepare_started.notified()).await?;
        assert_eq!(fx.backend.request_count(), calls_before_a);

        assert_eq!(
            runtime.cancel_task(a.input_id).await?,
            TaskCancelResult::CancellationRequested
        );
        fx.backend.prepare_release.notify_one();

        let rec = timeout(TIMEOUT, runtime.wait_for_task(a.input_id))
            .await??
            .unwrap();
        assert_eq!(rec.state, TaskState::Cancelled);
        assert!(rec.state.is_terminal());
        let a_start = rec.start_sequence.unwrap();
        assert_eq!(
            rec.end_sequence.unwrap(),
            a_start + 1,
            "exact [Error, TurnFinished] pair"
        );
        let events = runtime.session().snapshot().await?;
        assert!(matches!(
            events.last().map(|e| &e.kind),
            Some(EventKind::TurnFinished)
        ));
        assert_eq!(rec.end_sequence, events.last().map(|e| e.sequence));
        assert!(runtime.session().pending_inputs().await?.is_empty());
        assert!(runtime.pending_messages().await.is_empty());
        let user_texts = events
            .iter()
            .filter_map(|e| match &e.kind {
                EventKind::User { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            user_texts,
            ["prev task"],
            "cancelled A emitted no User event"
        );
        assert_eq!(
            runtime.cancel_task(a.input_id).await?,
            TaskCancelResult::AlreadySettled
        );
        fx.backend.responses.lock().unwrap().pop_front();

        let session_id = fx.handle.session_id().to_string();
        let host = fx.host.clone();
        fx.handle.close().await;
        let reopened = host
            .open_task_root(
                Some(&session_id),
                fx.spec.clone(),
                "task-owner",
                json!({"owner": "task-owner"}),
            )
            .await?;
        assert_eq!(
            reopened
                .services()
                .runtime
                .task_result(a.input_id)
                .await?
                .unwrap()
                .state,
            TaskState::Cancelled
        );
        assert_eq!(fx.backend.request_count(), calls_before_a);
        let a_end = rec.end_sequence.unwrap();
        assert_eq!(a_start, p_end + 1, "adjacent to prior turn without overlap");
        assert!(p_start <= p_end && p_end < a_start && a_end < u64::MAX);

        // Next task runs independently and succeeds.
        let b = reopened
            .services()
            .runtime
            .submit_task(
                prompt_text("fresh"),
                SubmitKind::Prompt,
                TaskOptions::default(),
            )
            .await?;
        let b_done = timeout(
            TIMEOUT,
            reopened.services().runtime.wait_for_task(b.input_id),
        )
        .await??
        .unwrap();
        assert_eq!(b_done.text.as_deref(), Some("next task ok"));
        assert_eq!(fx.backend.request_count(), calls_before_a + 1);
        let b_start = b_done.start_sequence.unwrap();
        let b_end = b_done.end_sequence.unwrap();
        assert!(
            a_end < b_start && b_start <= b_end,
            "intervals never overlap"
        );
        let all_events = reopened.services().runtime.session().snapshot().await?;
        let a_slice = all_events
            .iter()
            .filter(|e| e.sequence >= a_start && e.sequence <= a_end)
            .collect::<Vec<_>>();
        assert_eq!(a_slice.len(), 2, "A interval replays exactly its 2 events");
        assert!(matches!(a_slice[0].kind, EventKind::Error { .. }));
        assert!(matches!(a_slice[1].kind, EventKind::TurnFinished));
        let p_slice = all_events
            .iter()
            .filter(|e| e.sequence >= p_start && e.sequence <= p_end)
            .collect::<Vec<_>>();
        assert!(matches!(
            p_slice.last().map(|e| &e.kind),
            Some(EventKind::TurnFinished)
        ));
        assert!(!p_slice.iter().any(|e| e.sequence >= a_start));
        reopened.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn cancel_vs_dequeue_race_stays_consistent_over_many_rounds() -> Result<()> {
        let mut script = Vec::new();
        for i in 0..120 {
            script.push(Ok(text_model_response(&format!("reply {i}"))));
        }
        let fx = ctx_host(script, Default::default()).await?;
        let runtime = fx.handle.services().runtime.clone();
        let mut queued_cancelled = Vec::new();

        for round in 0..40 {
            let a_text = format!("race A {round}");
            let b_text = format!("UNIQUE_RACE_B_{round}");
            let a = runtime
                .submit_task(
                    prompt_text(&a_text),
                    SubmitKind::Prompt,
                    TaskOptions::default(),
                )
                .await?;
            let b = runtime
                .submit_task(
                    prompt_text(&b_text),
                    SubmitKind::Prompt,
                    TaskOptions::default(),
                )
                .await?;
            let outcome = timeout(TIMEOUT, runtime.cancel_task(b.input_id)).await??;
            match outcome {
                TaskCancelResult::CancelledQueued => {
                    queued_cancelled.push(b_text.clone());
                    assert_eq!(
                        runtime.task_result(b.input_id).await?.unwrap().state,
                        TaskState::Cancelled
                    );
                }
                TaskCancelResult::CancellationRequested | TaskCancelResult::AlreadySettled => {}
                other => panic!("unexpected cancel outcome {other:?} for round {round}"),
            }
            // Let each round settle cleanly before next admission burst where possible,
            // while still overlapping cancellation with dequeue.
            let _ = a;
        }
        timeout(TIMEOUT, runtime.wait_until_idle()).await?;
        // Drain any parked items from non-completed turns by cancelling them by ID or settling.
        let pending = runtime.session().pending_inputs().await?;
        for item in &pending {
            let _ = runtime.cancel_task(u64::try_from(item.id).unwrap()).await?;
        }
        assert!(runtime.session().pending_inputs().await?.is_empty());
        assert!(runtime.pending_messages().await.is_empty());

        let events = runtime.session().snapshot().await?;
        for b_text in &queued_cancelled {
            let found = events
                .iter()
                .any(|e| matches!(&e.kind, EventKind::User { text } if text == b_text));
            assert!(
                !found,
                "cancelled-queued input {b_text} must never have a User event"
            );
        }
        // No ledger row with StatementChangedRows failure caused by cancel/delete race:
        let page = runtime.task_results(None, 512).await?;
        for r in page.tasks {
            if r.state == TaskState::Failed {
                let reason = r.reason.unwrap_or_default();
                assert!(
                    !reason.contains("cannot persist"),
                    "delivery race failure: {reason}"
                );
            }
        }
        fx.handle.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn absorbed_steer_links_main_and_keeps_budget_without_interrupt_on_cancel() -> Result<()>
    {
        let fx = ctx_host(
            vec![
                Ok(tool_call_response("c1", "gate_tool")),
                Ok(tool_call_response("c2", "gate_tool")),
                Ok(text_model_response("third must not run")),
            ],
            Default::default(),
        )
        .await?;
        let runtime = fx.handle.services().runtime.clone();
        fx.backend
            .pause_second_request
            .store(true, Ordering::SeqCst);

        let a = runtime
            .submit_task(
                prompt_text("main budget 2"),
                SubmitKind::Prompt,
                TaskOptions {
                    budget: Some(TaskBudget {
                        max_model_calls: Some(2),
                        ..TaskBudget::default()
                    }),
                    output_schema: None,
                },
            )
            .await?;
        timeout(TIMEOUT, fx.tool_started.notified()).await?;

        // Steer carries a different generous budget of its own; main must NOT adopt it.
        let s = runtime
            .submit_task(
                prompt_text("steer with own budget 99"),
                SubmitKind::Steer,
                TaskOptions {
                    budget: Some(TaskBudget {
                        max_model_calls: Some(99),
                        ..TaskBudget::default()
                    }),
                    output_schema: None,
                },
            )
            .await?;
        assert_eq!(s.kind, SubmitKind::Steer);
        fx.tool_release.notify_one();

        // Wait until request 2 is dispatched (S already absorbed) and paused there.
        timeout(TIMEOUT, fx.backend.second_request_started.notified()).await?;
        let s_mid = runtime.task_result(s.input_id).await?.unwrap();
        assert_eq!(s_mid.state, TaskState::Absorbed);
        assert_eq!(s_mid.absorbed_by, Some(a.input_id));

        // Cancelling an absorbed steer reports main ID and does not interrupt main task.
        assert_eq!(
            runtime.cancel_task(s.input_id).await?,
            TaskCancelResult::Absorbed {
                main_input_id: a.input_id
            }
        );
        assert_eq!(
            runtime.task_result(s.input_id).await?.unwrap().state,
            TaskState::Absorbed
        );

        fx.backend.second_request_release.notify_one();
        let a_final = timeout(TIMEOUT, runtime.wait_for_task(a.input_id))
            .await??
            .unwrap();
        assert_eq!(a_final.state, TaskState::Failed);
        assert_eq!(a_final.cause, Some(TaskFailureKind::BudgetExceeded));
        let budget = a_final.budget.clone().expect("main budget report");
        assert_eq!(
            budget.exceeded.as_ref().map(|e| e.kind),
            Some(crate::runtime::BudgetLimitKind::ModelCalls)
        );
        // Still 2 model calls despite absorbing steer with max_model_calls=99: budget not reset.
        assert_eq!(budget.usage.model_calls, 2);
        assert_eq!(fx.backend.request_count(), 2);

        let s_final = runtime.task_result(s.input_id).await?.unwrap();
        assert_eq!(s_final.state, TaskState::Failed);
        assert_eq!(s_final.absorbed_by, Some(a.input_id));
        assert_eq!(s_final.end_sequence, a_final.end_sequence);
        assert_eq!(s_final.budget, Some(budget));
        assert_eq!(
            runtime.cancel_task(s.input_id).await?,
            TaskCancelResult::Absorbed {
                main_input_id: a.input_id
            }
        );
        fx.handle.close().await;

        // Self-contained text resolution on Completed main + absorbed steer.
        let fx2 = ctx_host(
            vec![
                Ok(tool_call_response("d1", "gate_tool")),
                Ok(text_model_response("main shared answer")),
            ],
            Default::default(),
        )
        .await?;
        fx2.tool_release.notify_one();
        let r2 = fx2.handle.services().runtime.clone();
        let a2 = r2
            .submit_task(prompt_text("m"), SubmitKind::Prompt, TaskOptions::default())
            .await?;
        timeout(TIMEOUT, fx2.tool_started.notified()).await?;
        let s2 = r2
            .submit_task(prompt_text("st"), SubmitKind::Steer, TaskOptions::default())
            .await?;
        let a2_done = timeout(TIMEOUT, r2.wait_for_task(a2.input_id))
            .await??
            .unwrap();
        assert_eq!(a2_done.text.as_deref(), Some("main shared answer"));
        let s2_done = timeout(TIMEOUT, r2.wait_for_task(s2.input_id))
            .await??
            .unwrap();
        assert_eq!(s2_done.state, TaskState::Completed);
        assert_eq!(s2_done.absorbed_by, Some(a2.input_id));
        assert_eq!(s2_done.text.as_deref(), Some("main shared answer"));
        assert_eq!(fx2.backend.request_count(), 2);
        fx2.handle.close().await;
        Ok(())
    }

    struct PrefixValidator;

    impl TaskOutputValidator for PrefixValidator {
        fn validate(
            &self,
            input_id: u64,
            schema: Option<&Value>,
            text: Option<&str>,
        ) -> std::result::Result<(), String> {
            if text.is_some_and(|t| t.starts_with("BAD")) {
                return Err(format!("invalid_output for input {input_id}"));
            }
            if schema.is_some() && !text.is_some_and(|t| t.starts_with('{')) {
                return Err("expected json object text".to_string());
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn validator_invalid_output_and_typed_causes_are_persisted_distinctly() -> Result<()> {
        let fx = ctx_host(
            vec![
                Ok(text_model_response("BAD candidate answer")),
                Ok(text_model_response("{\"ok\":true}")),
                Err(anyhow::Error::new(TaskFailure::new(
                    TaskFailureKind::ModelHookRejected,
                    "model hook refused request",
                ))),
                Err(anyhow::Error::new(TaskFailure::new(
                    TaskFailureKind::ModelHookTimeout,
                    "model hook timed out",
                ))),
            ],
            Default::default(),
        )
        .await?;
        let runtime = fx.handle.services().runtime.clone();
        runtime
            .set_task_output_validator(Some(Arc::new(PrefixValidator)))
            .await?;

        let schema = json!({"type": "object", "properties": {"ok": {"type": "boolean"}}});
        let t1 = runtime
            .submit_task(
                prompt_text("bad one"),
                SubmitKind::Prompt,
                TaskOptions {
                    output_schema: Some(schema.clone()),
                    ..TaskOptions::default()
                },
            )
            .await?;
        let r1 = timeout(TIMEOUT, runtime.wait_for_task(t1.input_id))
            .await??
            .unwrap();
        assert_eq!(r1.state, TaskState::Failed);
        assert_eq!(r1.cause, Some(TaskFailureKind::InvalidOutput));
        assert_eq!(r1.text, None, "rejected text must not be exposed as answer");
        assert_eq!(
            r1.reason.as_deref(),
            Some(format!("invalid_output for input {}", t1.input_id).as_str())
        );
        assert!(r1.budget.as_ref().is_none_or(|b| b.exceeded.is_none()));
        let events = runtime.session().snapshot().await?;
        assert!(matches!(
            events.last().map(|e| &e.kind),
            Some(EventKind::TurnFinished)
        ));
        assert_eq!(r1.end_sequence, events.last().map(|e| e.sequence));

        let t2 = runtime
            .submit_task(
                prompt_text("good one"),
                SubmitKind::Prompt,
                TaskOptions {
                    output_schema: Some(schema),
                    ..TaskOptions::default()
                },
            )
            .await?;
        let r2 = timeout(TIMEOUT, runtime.wait_for_task(t2.input_id))
            .await??
            .unwrap();
        assert_eq!(r2.state, TaskState::Completed);
        assert_eq!(r2.text.as_deref(), Some("{\"ok\":true}"));
        assert_eq!(r2.cause, None);

        for (kind, expected_cause, expected_reason) in [
            (
                TaskFailureKind::ModelHookRejected,
                TaskFailureKind::ModelHookRejected,
                "model hook refused request",
            ),
            (
                TaskFailureKind::ModelHookTimeout,
                TaskFailureKind::ModelHookTimeout,
                "model hook timed out",
            ),
        ] {
            let _ = kind;
            let before = fx.backend.request_count();
            let t = runtime
                .submit_task(
                    prompt_text("hook case"),
                    SubmitKind::Prompt,
                    TaskOptions::default(),
                )
                .await?;
            let r = timeout(TIMEOUT, runtime.wait_for_task(t.input_id))
                .await??
                .unwrap();
            assert_eq!(r.state, TaskState::Failed);
            assert_eq!(r.cause, Some(expected_cause));
            assert_eq!(r.reason.as_deref(), Some(expected_reason));
            assert_eq!(
                fx.backend.request_count() - before,
                1,
                "hook failure not retried"
            );
        }
        fx.handle.close().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn task_context_spans_model_approval_and_tools_across_awaits_in_parallel_sessions()
    -> Result<()> {
        let schema_a = json!({"type": "object", "title": "SchemaA"});
        let schema_b = json!({"type": "object", "title": "SchemaB"});

        let fx_a = ctx_host(
            vec![
                Ok(tool_call_response("a1", "gate_tool")),
                Ok(text_model_response("{\"who\":\"a\"}")),
            ],
            Default::default(),
        )
        .await?;
        let fx_b = ctx_host(
            vec![
                Ok(tool_call_response("b1", "gate_tool")),
                Ok(text_model_response("{\"who\":\"b\"}")),
            ],
            Default::default(),
        )
        .await?;
        fx_a.handle
            .services()
            .runtime
            .set_task_output_validator(Some(Arc::new(PrefixValidator)))
            .await?;
        fx_b.handle
            .services()
            .runtime
            .set_task_output_validator(Some(Arc::new(PrefixValidator)))
            .await?;
        // Release the first tool gate immediately on both sessions so they overlap freely.
        fx_a.tool_release.notify_one();
        fx_b.tool_release.notify_one();

        assert!(current_task_context().is_none());
        let (ra, rb) = tokio::join!(
            async {
                let runtime = &fx_a.handle.services().runtime;
                let rec = runtime
                    .submit_task(
                        prompt_text("session A"),
                        SubmitKind::Prompt,
                        TaskOptions {
                            output_schema: Some(schema_a.clone()),
                            ..TaskOptions::default()
                        },
                    )
                    .await
                    .unwrap();
                let done = timeout(TIMEOUT, runtime.wait_for_task(rec.input_id))
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap();
                (rec.input_id, done)
            },
            async {
                let runtime = &fx_b.handle.services().runtime;
                let rec = runtime
                    .submit_task(
                        prompt_text("session B"),
                        SubmitKind::Prompt,
                        TaskOptions {
                            output_schema: Some(schema_b.clone()),
                            ..TaskOptions::default()
                        },
                    )
                    .await
                    .unwrap();
                let done = timeout(TIMEOUT, runtime.wait_for_task(rec.input_id))
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap();
                (rec.input_id, done)
            },
        );

        assert_eq!(ra.1.state, TaskState::Completed);
        assert_eq!(rb.1.state, TaskState::Completed);

        let expected_a = Some(TaskExecutionContext {
            input_id: ra.0,
            output_schema: Some(schema_a),
        });
        let expected_b = Some(TaskExecutionContext {
            input_id: rb.0,
            output_schema: Some(schema_b),
        });

        for log in [
            &fx_a.backend.context_log,
            &fx_a.approval_log,
            &fx_a.tool_log,
        ] {
            let entries = log.lock().unwrap();
            assert!(!entries.is_empty(), "context log must be non-empty");
            for entry in entries.iter() {
                assert_eq!(entry, &expected_a, "session A context leaked or missing");
            }
        }
        assert_eq!(fx_a.backend.context_log.lock().unwrap().len(), 4);
        assert!(!fx_a.approval_log.lock().unwrap().is_empty());
        assert!(!fx_a.tool_log.lock().unwrap().is_empty());

        for log in [
            &fx_b.backend.context_log,
            &fx_b.approval_log,
            &fx_b.tool_log,
        ] {
            let entries = log.lock().unwrap();
            assert!(!entries.is_empty(), "context log must be non-empty");
            for entry in entries.iter() {
                assert_eq!(entry, &expected_b, "session B context leaked or missing");
            }
        }
        assert_eq!(fx_a.tool_calls.load(Ordering::SeqCst), 1);
        assert_eq!(fx_b.tool_calls.load(Ordering::SeqCst), 1);
        assert!(current_task_context().is_none());

        fx_a.handle.close().await;
        fx_b.handle.close().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_completion_and_exit_never_report_live_task_as_orphan() -> Result<()> {
        let script = (0..80)
            .map(|i| Ok(text_model_response(&format!("answer-{i}"))))
            .collect::<Vec<_>>();
        let fx = ctx_host(script, Default::default()).await?;
        let runtime = fx.handle.services().runtime.clone();

        for i in 0..80 {
            let expected = format!("answer-{i}");
            let receipt = runtime
                .submit_task(
                    prompt_text(&format!("task {i}")),
                    SubmitKind::Prompt,
                    TaskOptions::default(),
                )
                .await?;
            let id = receipt.input_id;

            let mut pollers = Vec::new();
            for _ in 0..4 {
                let r = runtime.clone();
                let exp = expected.clone();
                pollers.push(tokio::spawn(async move {
                    for _ in 0..15 {
                        if let Some(rec) = r.task_result(id).await.unwrap() {
                            assert!(
                                !rec.orphaned,
                                "live task {id} wrongly marked orphan: {rec:?}"
                            );
                            if rec.state.is_terminal() {
                                assert_eq!(rec.text.as_deref(), Some(exp.as_str()));
                            }
                        }
                        tokio::task::yield_now().await;
                    }
                }));
            }
            let mut waiters = Vec::new();
            for _ in 0..4 {
                let r = runtime.clone();
                waiters.push(tokio::spawn(async move {
                    timeout(TIMEOUT, r.wait_for_task(id))
                        .await
                        .unwrap()
                        .unwrap()
                        .unwrap()
                }));
            }
            for p in pollers {
                p.await.unwrap();
            }
            for w in waiters {
                let rec = timeout(TIMEOUT, w).await??;
                assert_eq!(rec.state, TaskState::Completed);
                assert_eq!(rec.text.as_deref(), Some(expected.as_str()));
                assert!(!rec.orphaned);
            }
        }
        assert_eq!(fx.backend.request_count(), 80);
        fx.handle.close().await;
        Ok(())
    }
}
