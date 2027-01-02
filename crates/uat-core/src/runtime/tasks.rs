//! Optional SDK multi-task types, durable ledger conversion, and per-turn context.

use super::budget::{
    BudgetConsumption, BudgetExceeded, BudgetLimitKind, ModelPricing, TaskBudget, TaskBudgetReport,
};
use crate::catalog::{ModelCost, ModelCostTier};
use crate::model::ModelFailureKind;
use crate::session::RawTaskRecord;
use crate::types::SubmitKind;
use anyhow::{Result, anyhow, bail};
use serde_json::{Value, json};

pub(crate) const TASK_SESSION_MARKER: &str = "uat-core/task-session/v1";
pub const MAX_TASK_PAGE_SIZE: usize = 512;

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
    #[cfg(test)]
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
#[allow(dead_code)]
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

#[allow(dead_code)]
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

#[allow(dead_code)]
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
}
