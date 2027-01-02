//! Optional per-task model-call, reported-token, and cost budgets.

use crate::catalog::ModelCost;
use crate::session::EventKind;
use anyhow::{Result, bail};
use std::collections::VecDeque;
use std::fmt;

/// Prefix shared by budget-exceeded error strings in `TurnOutcome`, `anyhow`
/// errors from `run_turn`, and persisted `Error` events.
pub const BUDGET_EXCEEDED_MESSAGE_PREFIX: &str = "task budget exceeded";

pub(super) const MAX_BUDGET_REPORTS: usize = 64;

/// Returns whether `text` is a budget-exceeded message produced by this runtime.
pub fn is_budget_exceeded_message(text: &str) -> bool {
    text.trim_start()
        .starts_with(BUDGET_EXCEEDED_MESSAGE_PREFIX)
}

/// Model prices in per-million-token USD rates, used to evaluate cost budgets.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum ModelPricing {
    /// Infer rates from the active model's `ModelLimits.cost` when it has any
    /// non-zero rate or a tier; otherwise treat the price as unknown rather
    /// than free.
    #[default]
    Auto,
    /// Explicit catalog rates. `ModelCost::default()` is an explicit statement
    /// that the model is known to be free ($0).
    Known(ModelCost),
    /// Explicitly treat the model price as unknown, even if limits carry rates.
    Unknown,
}

impl ModelPricing {
    fn rates(&self, limits_cost: &ModelCost) -> Option<ModelCost> {
        match self {
            Self::Auto => limits_cost_has_rates(limits_cost).then(|| limits_cost.clone()),
            Self::Known(rates) => Some(rates.clone()),
            Self::Unknown => None,
        }
    }
}

fn limits_cost_has_rates(cost: &ModelCost) -> bool {
    cost.input != 0.0
        || cost.output != 0.0
        || cost.cache_read != 0.0
        || cost.cache_write != 0.0
        || !cost.tiers.is_empty()
}

/// Hard budget limits for one task (one newly started turn).
///
/// All limits default to `None` (unlimited). `Some(0)` on a limit permits no
/// model request for that dimension. `ModelCalls` is a strict cap on dispatched
/// requests; token and cost limits cap reported consumption and also refuse
/// further requests once reported consumption reaches the cap.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TaskBudget {
    /// Maximum number of model requests dispatched, including retries.
    pub max_model_calls: Option<u64>,
    /// Maximum reported tokens (input + cache read + cache write + output).
    pub max_tokens: Option<u64>,
    /// Maximum reported USD cost computed from catalog or `pricing` rates.
    pub max_cost_usd: Option<f64>,
    /// How model price is determined for `max_cost_usd`.
    pub pricing: ModelPricing,
}

impl TaskBudget {
    /// Whether no limit is set (the default). Unlimited budgets are not tracked.
    pub fn is_unlimited(&self) -> bool {
        self.max_model_calls.is_none() && self.max_tokens.is_none() && self.max_cost_usd.is_none()
    }

    /// Validate that cost limits and explicit rates are finite and non-negative.
    pub fn validate(&self) -> Result<()> {
        if let Some(limit) = self.max_cost_usd
            && (!limit.is_finite() || limit < 0.0)
        {
            bail!("max_cost_usd must be a finite non-negative number");
        }
        if let ModelPricing::Known(rates) = &self.pricing {
            validate_rates(
                [
                    rates.input,
                    rates.output,
                    rates.cache_read,
                    rates.cache_write,
                ]
                .into_iter()
                .chain(
                    rates.tiers.iter().flat_map(|tier| {
                        [tier.input, tier.output, tier.cache_read, tier.cache_write]
                    }),
                ),
            )?;
        }
        Ok(())
    }
}

fn validate_rates(rates: impl Iterator<Item = f64>) -> Result<()> {
    for rate in rates {
        if !rate.is_finite() || rate < 0.0 {
            bail!("model cost rates must be finite non-negative numbers");
        }
    }
    Ok(())
}

/// Provider-reported consumption accumulated during one turn.
///
/// Token and cost fields come from the same reports that produce `Usage`
/// session events. Requests that fail, are cancelled mid-flight, or return no
/// non-zero usage are reflected in `model_calls` and `unreported_calls()`, not
/// in token totals. `cost_usd` is incomplete when `unpriced_reports > 0`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BudgetConsumption {
    /// Model requests dispatched to the backend, including retries.
    pub model_calls: u64,
    /// Non-cache input tokens from reported usage (`Usage.input`).
    pub input_tokens: u64,
    /// Output tokens from reported usage (`Usage.output`), including reasoning.
    pub output_tokens: u64,
    /// Reasoning tokens from reported usage (`Usage.reasoning`), already a
    /// subset of `output_tokens`.
    pub reasoning_tokens: u64,
    /// Cache-read tokens from reported usage (`Usage.cache_read`).
    pub cache_read_tokens: u64,
    /// Cache-write tokens from reported usage (`Usage.cache_write`).
    pub cache_write_tokens: u64,
    /// Sum of `Usage.cost` values recorded for this turn.
    pub cost_usd: f64,
    /// Number of non-zero usage reports (`Usage` events) accounted for.
    pub usage_reports: u64,
    /// Number of accounted usage reports whose model price was unknown.
    pub unpriced_reports: u64,
}

impl BudgetConsumption {
    /// Total reported tokens: input + cache read + cache write + output.
    pub fn total_tokens(&self) -> u64 {
        self.input_tokens
            .saturating_add(self.output_tokens)
            .saturating_add(self.cache_read_tokens)
            .saturating_add(self.cache_write_tokens)
    }

    /// Dispatched model calls that did not produce a non-zero `Usage` report.
    pub fn unreported_calls(&self) -> u64 {
        self.model_calls.saturating_sub(self.usage_reports)
    }

    /// Whether no accounted usage report lacked a known model price. When
    /// `BudgetExceeded.kind` is `UnknownPrice`, the current model price is
    /// unknown regardless of earlier reports.
    pub fn price_known(&self) -> bool {
        self.unpriced_reports == 0
    }
}

/// Which budget constraint stopped a turn.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BudgetLimitKind {
    ModelCalls,
    Tokens,
    Cost,
    /// A cost budget is set but the model price is unknown, so further model
    /// requests are refused rather than priced at zero.
    UnknownPrice,
}

impl BudgetLimitKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ModelCalls => "model_calls",
            Self::Tokens => "tokens",
            Self::Cost => "cost",
            Self::UnknownPrice => "unknown_price",
        }
    }
}

/// Typed description of a turn stopped by a task budget.
#[derive(Clone, Debug, PartialEq)]
pub struct BudgetExceeded {
    pub kind: BudgetLimitKind,
    /// The configured hard limits that applied to this turn.
    pub budget: TaskBudget,
    /// Reported consumption when the turn stopped; never clamped to the cap.
    pub usage: BudgetConsumption,
}

impl fmt::Display for BudgetExceeded {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.kind {
            BudgetLimitKind::ModelCalls => write!(
                f,
                "{BUDGET_EXCEEDED_MESSAGE_PREFIX} (model_calls): {} model calls dispatched, max_model_calls={}",
                self.usage.model_calls,
                self.budget.max_model_calls.unwrap_or_default()
            ),
            BudgetLimitKind::Tokens => write!(
                f,
                "{BUDGET_EXCEEDED_MESSAGE_PREFIX} (tokens): reported total_tokens={}, max_tokens={}",
                self.usage.total_tokens(),
                self.budget.max_tokens.unwrap_or_default()
            ),
            BudgetLimitKind::Cost => write!(
                f,
                "{BUDGET_EXCEEDED_MESSAGE_PREFIX} (cost): reported cost_usd={}, max_cost_usd={}",
                self.usage.cost_usd,
                self.budget.max_cost_usd.unwrap_or_default()
            ),
            BudgetLimitKind::UnknownPrice => write!(
                f,
                "{BUDGET_EXCEEDED_MESSAGE_PREFIX} (unknown_price): model price is unknown, refusing model request with max_cost_usd={}, reported cost_usd={}",
                self.budget.max_cost_usd.unwrap_or_default(),
                self.usage.cost_usd
            ),
        }
    }
}

impl std::error::Error for BudgetExceeded {}

/// Budget limits and reported consumption for one finished turn.
#[derive(Clone, Debug, PartialEq)]
pub struct TaskBudgetReport {
    pub budget: TaskBudget,
    pub usage: BudgetConsumption,
    pub exceeded: Option<BudgetExceeded>,
}

impl TaskBudgetReport {
    pub fn is_exceeded(&self) -> bool {
        self.exceeded.is_some()
    }
}

#[derive(Default)]
pub(super) struct BudgetRuntimeState {
    pub active: Option<BudgetConsumption>,
    pub recent: VecDeque<(u64, TaskBudgetReport)>,
}

/// Per-turn budget state. Created once per started turn so absorbed steers
/// never reset consumption and each new turn starts from zero.
pub(super) struct TaskBudgetTracker {
    budget: TaskBudget,
    usage: BudgetConsumption,
    cost_rates_override: Option<ModelCost>,
}

impl TaskBudgetTracker {
    pub(super) fn new(budget: TaskBudget) -> Self {
        let cost_rates_override = match &budget.pricing {
            ModelPricing::Known(rates) => Some(rates.clone()),
            ModelPricing::Auto | ModelPricing::Unknown => None,
        };
        Self {
            budget,
            usage: BudgetConsumption::default(),
            cost_rates_override,
        }
    }

    pub(super) fn enabled(&self) -> bool {
        !self.budget.is_unlimited()
    }

    pub(super) fn usage(&self) -> &BudgetConsumption {
        &self.usage
    }

    pub(super) fn cost_rates_override(&self) -> Option<&ModelCost> {
        self.cost_rates_override.as_ref()
    }

    pub(super) fn note_call_dispatched(&mut self) {
        if self.enabled() {
            self.usage.model_calls = self.usage.model_calls.saturating_add(1);
        }
    }

    pub(super) fn record_usage_event(&mut self, event: &EventKind, limits_cost: &ModelCost) {
        if !self.enabled() {
            return;
        }
        if let EventKind::Usage {
            input,
            output,
            reasoning,
            cache_read,
            cache_write,
            cost,
            ..
        } = event
        {
            self.usage.input_tokens = self.usage.input_tokens.saturating_add(*input);
            self.usage.output_tokens = self.usage.output_tokens.saturating_add(*output);
            self.usage.reasoning_tokens = self.usage.reasoning_tokens.saturating_add(*reasoning);
            self.usage.cache_read_tokens = self.usage.cache_read_tokens.saturating_add(*cache_read);
            self.usage.cache_write_tokens =
                self.usage.cache_write_tokens.saturating_add(*cache_write);
            self.usage.cost_usd += *cost;
            self.usage.usage_reports = self.usage.usage_reports.saturating_add(1);
            if self.budget.pricing.rates(limits_cost).is_none() {
                self.usage.unpriced_reports = self.usage.unpriced_reports.saturating_add(1);
            }
        }
    }

    /// Gate immediately before dispatching a model request.
    pub(super) fn check_before_request(&self, limits_cost: &ModelCost) -> Option<BudgetExceeded> {
        if !self.enabled() {
            return None;
        }
        if let Some(max) = self.budget.max_model_calls
            && self.usage.model_calls >= max
        {
            return Some(self.exceeded(BudgetLimitKind::ModelCalls));
        }
        if let Some(max) = self.budget.max_tokens
            && self.usage.total_tokens() >= max
        {
            return Some(self.exceeded(BudgetLimitKind::Tokens));
        }
        if let Some(max) = self.budget.max_cost_usd {
            if self.budget.pricing.rates(limits_cost).is_none() {
                return Some(self.exceeded(BudgetLimitKind::UnknownPrice));
            }
            if self.usage.cost_usd >= max {
                return Some(self.exceeded(BudgetLimitKind::Cost));
            }
        }
        None
    }

    /// Gate after recording a response's usage and before executing its tools
    /// or requesting more model work. Consumption equal to a token/cost cap is
    /// not yet an overrun; `check_before_request` blocks further requests there.
    pub(super) fn check_after_response(&self, limits_cost: &ModelCost) -> Option<BudgetExceeded> {
        if !self.enabled() {
            return None;
        }
        if let Some(max) = self.budget.max_tokens
            && self.usage.total_tokens() > max
        {
            return Some(self.exceeded(BudgetLimitKind::Tokens));
        }
        if let Some(max) = self.budget.max_cost_usd
            && self.budget.pricing.rates(limits_cost).is_some()
            && self.usage.cost_usd > max
        {
            return Some(self.exceeded(BudgetLimitKind::Cost));
        }
        None
    }

    pub(super) fn report(&self, exceeded: Option<BudgetExceeded>) -> Option<TaskBudgetReport> {
        if !self.enabled() {
            return None;
        }
        Some(TaskBudgetReport {
            budget: self.budget.clone(),
            usage: self.usage.clone(),
            exceeded,
        })
    }

    fn exceeded(&self, kind: BudgetLimitKind) -> BudgetExceeded {
        BudgetExceeded {
            kind,
            budget: self.budget.clone(),
            usage: self.usage.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{AgentHandle, AgentHost, AgentSpec};
    use crate::catalog::ModelLimits;
    use crate::context_meter::RolloverSettings;
    use crate::model::{ModelBackend, ModelFailure, ModelFailureKind, ModelRequest, ModelResponse};
    use crate::plugin::{ModelTool, ModelToolDescriptor, ModelToolOutput, Plugin, PluginHost};
    use crate::runtime::{AgentRuntime, SubmitKind, TurnOutcome};
    use crate::session::EventKind;
    use async_trait::async_trait;
    use rig::completion::{FinishReason, Usage};
    use rig::message::{AssistantContent, ToolCall, ToolCallId, ToolFunction, UserContent};
    use serde_json::{Value, json};
    use std::collections::VecDeque;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::{Mutex, Notify};
    use tokio::time::{Duration, timeout};
    use tokio_util::sync::CancellationToken;

    const TIMEOUT: Duration = Duration::from_secs(15);

    struct ScriptedBackend {
        responses: Mutex<VecDeque<Result<ModelResponse>>>,
        requests: Mutex<Vec<ModelRequest>>,
        hang_first: bool,
    }

    impl ScriptedBackend {
        fn new(responses: Vec<Result<ModelResponse>>) -> Arc<Self> {
            Arc::new(Self {
                responses: Mutex::new(responses.into()),
                requests: Mutex::new(Vec::new()),
                hang_first: false,
            })
        }

        async fn request_count(&self) -> usize {
            self.requests.lock().await.len()
        }
    }

    #[async_trait]
    impl ModelBackend for ScriptedBackend {
        async fn complete(
            &self,
            request: ModelRequest,
            _deltas: tokio::sync::mpsc::UnboundedSender<crate::model::ModelDelta>,
        ) -> Result<ModelResponse> {
            self.requests.lock().await.push(request);
            if self.hang_first && self.requests.lock().await.len() == 1 {
                return std::future::pending().await;
            }
            self.responses
                .lock()
                .await
                .pop_front()
                .expect("scripted backend ran out of responses")
        }
    }

    #[derive(Clone)]
    struct ProbeTool {
        calls: Arc<AtomicUsize>,
        started: Option<Arc<Notify>>,
        release: Option<Arc<Notify>>,
    }

    #[async_trait]
    impl ModelTool for ProbeTool {
        fn descriptor(&self) -> ModelToolDescriptor {
            ModelToolDescriptor {
                name: "probe".to_string(),
                description: "test probe".to_string(),
                parameters: json!({"type":"object","properties":{},"required":[],"additionalProperties":false}),
            }
        }

        async fn execute(&self, _: &Value) -> Result<ModelToolOutput> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if let Some(started) = &self.started {
                started.notify_one();
            }
            if let Some(release) = &self.release {
                release.notified().await;
            }
            Ok("probe ok".to_string().into())
        }
    }

    struct ProbePlugin(ProbeTool);

    #[async_trait]
    impl Plugin for ProbePlugin {
        fn model_tool_descriptors(&self) -> Vec<ModelToolDescriptor> {
            vec![self.0.descriptor()]
        }

        fn register(&self, host: &mut PluginHost<'_>) -> Result<()> {
            host.model_tools.register(self.0.clone())
        }
    }

    struct Fixture {
        host: AgentHost,
        handle: AgentHandle,
        spec: AgentSpec,
        backend: Arc<ScriptedBackend>,
        probe_calls: Arc<AtomicUsize>,
        started: Option<Arc<Notify>>,
        _dir: tempfile::TempDir,
    }

    impl Fixture {
        fn runtime(&self) -> &Arc<AgentRuntime> {
            &self.handle.services().runtime
        }

        async fn reopen_bound(&self) -> Result<AgentHandle> {
            self.host
                .open_bound_root(
                    Some(self.handle.session_id()),
                    self.spec.clone(),
                    "budget-test",
                    json!({"owner": "budget-test"}),
                )
                .await
        }
    }

    async fn fixture(
        limits: ModelLimits,
        responses: Vec<Result<ModelResponse>>,
        probe_release: Option<Arc<Notify>>,
    ) -> Result<Fixture> {
        fixture_with_hang(limits, responses, probe_release, false).await
    }

    async fn fixture_with_hang(
        limits: ModelLimits,
        responses: Vec<Result<ModelResponse>>,
        probe_release: Option<Arc<Notify>>,
        hang_first: bool,
    ) -> Result<Fixture> {
        let dir = tempfile::tempdir()?;
        let mut backend = ScriptedBackend::new(responses);
        Arc::get_mut(&mut backend)
            .expect("fresh backend")
            .hang_first = hang_first;
        let probe_calls = Arc::new(AtomicUsize::new(0));
        let started = probe_release.as_ref().map(|_| Arc::new(Notify::new()));
        let plugin = ProbePlugin(ProbeTool {
            calls: probe_calls.clone(),
            started: started.clone(),
            release: probe_release,
        });
        let host = AgentHost::builder()
            .working_directory(dir.path())
            .data_directory(dir.path())
            .builtin_plugins(false)
            .local_tools_only(true)
            .model_backend(backend.clone(), limits)
            .plugin(plugin)
            .build()
            .await?;
        let spec = AgentSpec::root("fake", "fake-model", Default::default(), dir.path());
        let handle = host
            .open_bound_root(
                None,
                spec.clone(),
                "budget-test",
                json!({"owner": "budget-test"}),
            )
            .await?;
        Ok(Fixture {
            host,
            handle,
            spec,
            backend,
            probe_calls,
            started,
            _dir: dir,
        })
    }

    fn priced_limits() -> ModelLimits {
        ModelLimits {
            cost: ModelCost {
                input: 2.0,
                output: 4.0,
                cache_read: 0.5,
                cache_write: 1.0,
                tiers: Vec::new(),
            },
            ..ModelLimits::default()
        }
    }

    fn usage(
        input: u64,
        output: u64,
        cache_read: u64,
        cache_write: u64,
        reasoning: u64,
    ) -> Option<Usage> {
        Some(Usage {
            input_tokens: input,
            output_tokens: output,
            cached_input_tokens: cache_read,
            cache_creation_input_tokens: cache_write,
            reasoning_tokens: reasoning,
            ..Usage::new()
        })
    }

    fn tool_response(call_id: &str, name: &str, usage: Option<Usage>) -> ModelResponse {
        ModelResponse {
            content: vec![AssistantContent::ToolCall(ToolCall::new(
                ToolCallId::new(call_id).unwrap(),
                ToolFunction::new(name.to_string(), json!({})),
            ))],
            usage,
            context_tokens: None,
            finish_reason: Some(FinishReason::ToolCalls),
        }
    }

    fn text_response(text: &str, usage: Option<Usage>) -> ModelResponse {
        ModelResponse {
            content: vec![AssistantContent::text(text)],
            usage,
            context_tokens: None,
            finish_reason: Some(FinishReason::Stop),
        }
    }

    fn budget_of(result: &crate::runtime::TurnResult) -> &TaskBudgetReport {
        result.budget.as_ref().expect("budgeted turn has a report")
    }

    fn exceeded_of(result: &crate::runtime::TurnResult) -> &BudgetExceeded {
        budget_of(result)
            .exceeded
            .as_ref()
            .expect("turn exceeded its budget")
    }

    fn assert_budget_failed(outcome: &TurnOutcome) -> &str {
        match outcome {
            TurnOutcome::Failed(message) if is_budget_exceeded_message(message) => message,
            other => panic!("expected budget-exceeded Failed outcome, got {other:?}"),
        }
    }

    async fn assert_paired_history(runtime: &AgentRuntime) {
        let history = runtime.session().model_history().await;
        let mut calls = Vec::new();
        let mut results = Vec::new();
        for message in &history {
            match message {
                rig::message::Message::Assistant { content, .. } => {
                    for part in content {
                        if let AssistantContent::ToolCall(call) = part {
                            calls.push(call.id.to_string());
                        }
                    }
                }
                rig::message::Message::User { content } => {
                    for part in content {
                        if let UserContent::ToolResult(result) = part {
                            results.push(result.call.to_string());
                        }
                    }
                }
                _ => {}
            }
        }
        calls.sort();
        results.sort();
        assert_eq!(calls, results, "every tool call has one tool result");
    }

    fn assert_terminal_boundary(events: &[crate::session::SessionEvent]) -> &str {
        assert!(
            matches!(
                events.last().map(|event| &event.kind),
                Some(EventKind::TurnFinished)
            ),
            "last event must be TurnFinished: {:?}",
            events.last().map(|event| &event.kind)
        );
        match &events[events.len() - 2].kind {
            EventKind::Error { text } if is_budget_exceeded_message(text) => text,
            other => panic!("expected budget Error before TurnFinished, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn default_is_unlimited_and_preserves_usage_and_outcomes() -> Result<()> {
        let limits = priced_limits();
        let expected_cost = limits.cost.total(20, 5, 0, 0);
        let fx = fixture(
            limits,
            vec![
                Ok(tool_response("c1", "probe", usage(10, 4, 2, 3, 1))),
                Ok(text_response("done", usage(20, 5, 0, 0, 0))),
            ],
            None,
        )
        .await?;
        let runtime = &fx.handle.services().runtime;
        assert!(runtime.task_budget().is_unlimited());
        runtime.set_task_budget(TaskBudget::default())?;
        let result = fx
            .handle
            .settle_turn("go", CancellationToken::new())
            .await?;
        assert_eq!(result.outcome, TurnOutcome::Completed);
        assert_eq!(result.text.as_deref(), Some("done"));
        assert!(result.budget.is_none());
        assert_eq!(runtime.active_task_budget_usage(), None);
        assert_eq!(runtime.turn_budget_report(result.submission_id), None);
        assert_eq!(fx.probe_calls.load(Ordering::SeqCst), 1);
        let usage_costs = fx
            .handle
            .services()
            .runtime
            .session()
            .snapshot()
            .await?
            .into_iter()
            .filter_map(|event| match event.kind {
                EventKind::Usage { cost, .. } => Some(cost),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(usage_costs.len(), 2);
        assert_eq!(usage_costs[1], expected_cost);
        fx.handle.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn model_call_budget_hard_boundaries_and_next_task_reset() -> Result<()> {
        // max_model_calls = 0 sends nothing and fails closed with traceable terminal events.
        let fx = fixture(
            ModelLimits::default(),
            vec![Ok(text_response("next ok", None))],
            None,
        )
        .await?;
        let runtime = fx.handle.services().runtime.clone();
        let mut completions = runtime.subscribe_turn_completions();
        runtime.set_task_budget(TaskBudget {
            max_model_calls: Some(0),
            ..TaskBudget::default()
        })?;
        let result = fx
            .handle
            .settle_turn("first", CancellationToken::new())
            .await?;
        let message = assert_budget_failed(&result.outcome);
        let exceeded = exceeded_of(&result);
        assert_eq!(exceeded.kind, BudgetLimitKind::ModelCalls);
        assert_eq!(exceeded.budget.max_model_calls, Some(0));
        assert_eq!(exceeded.usage.model_calls, 0);
        assert_eq!(exceeded.usage.total_tokens(), 0);
        assert_eq!(message, exceeded.to_string());
        assert_eq!(fx.backend.request_count().await, 0);
        assert!(
            fx.handle
                .services()
                .runtime
                .session()
                .pending_inputs()
                .await?
                .is_empty()
        );
        let events = runtime.session().snapshot().await?;
        assert_eq!(assert_terminal_boundary(&events), message);
        assert!(
            !events
                .iter()
                .any(|e| matches!(e.kind, EventKind::Usage { .. }))
        );

        let completion = completions.recv().await.unwrap();
        assert_eq!(completion.submission_id, result.submission_id);
        assert_eq!(&completion.outcome, &result.outcome);
        assert_eq!(
            runtime.turn_budget_report(result.submission_id),
            result.budget
        );
        assert_eq!(runtime.active_task_budget_usage(), None);

        // run_turn (drive_turn path) also surfaces a recognizable error without sending.
        let err = fx.handle.run_turn("zero again").await.unwrap_err();
        assert!(is_budget_exceeded_message(&err.to_string()));
        assert_eq!(fx.backend.request_count().await, 0);

        // Next task with its own allowance is independent of the failed task.
        runtime.set_task_budget(TaskBudget {
            max_model_calls: Some(1),
            ..TaskBudget::default()
        })?;
        let second = fx
            .handle
            .settle_turn("second", CancellationToken::new())
            .await?;
        assert_eq!(second.outcome, TurnOutcome::Completed);
        assert_eq!(second.text.as_deref(), Some("next ok"));
        let usage = &budget_of(&second).usage;
        assert_eq!(usage.model_calls, 1);
        assert_eq!(budget_of(&second).budget.max_model_calls, Some(1));
        assert_eq!(fx.backend.request_count().await, 1);
        fx.handle.close().await;

        // Exact max_model_calls = 1 boundary: tool call uses 1 call, 2nd model call never sent.
        let fx = fixture(
            ModelLimits::default(),
            vec![
                Ok(tool_response("c1", "probe", None)),
                Ok(text_response("unreached", None)),
            ],
            None,
        )
        .await?;
        fx.handle.services().runtime.set_task_budget(TaskBudget {
            max_model_calls: Some(1),
            ..TaskBudget::default()
        })?;
        let stopped = fx
            .handle
            .settle_turn("loop", CancellationToken::new())
            .await?;
        assert_eq!(exceeded_of(&stopped).kind, BudgetLimitKind::ModelCalls);
        assert_eq!(exceeded_of(&stopped).usage.model_calls, 1);
        assert_eq!(fx.backend.request_count().await, 1);
        assert_eq!(fx.probe_calls.load(Ordering::SeqCst), 1);
        assert_eq!(stopped.text, None);
        assert_paired_history(&fx.handle.services().runtime).await;

        // max_model_calls = 1 with an immediate final answer completes within the hard cap.
        let fx2 = fixture(
            ModelLimits::default(),
            vec![Ok(text_response("done in one", None))],
            None,
        )
        .await?;
        fx2.handle.services().runtime.set_task_budget(TaskBudget {
            max_model_calls: Some(1),
            ..TaskBudget::default()
        })?;
        let done = fx2.handle.run_turn("answer now").await?;
        assert_eq!(done.outcome, TurnOutcome::Completed);
        assert_eq!(done.text.as_deref(), Some("done in one"));
        assert_eq!(budget_of(&done).usage.model_calls, 1);
        assert_eq!(fx2.backend.request_count().await, 1);
        fx.handle.close().await;
        fx2.handle.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn token_budget_boundaries_include_cache_without_double_counting_reasoning() -> Result<()>
    {
        // 100 + 40 + 10 + 50 = 200 total tokens; reasoning=30 is inside output=50.
        let fx = fixture(
            ModelLimits::default(),
            vec![
                Ok(tool_response("c1", "probe", usage(100, 50, 40, 10, 30))),
                Ok(text_response("unreached", None)),
            ],
            None,
        )
        .await?;
        fx.handle.services().runtime.set_task_budget(TaskBudget {
            max_tokens: Some(200),
            ..TaskBudget::default()
        })?;
        let stopped = fx
            .handle
            .settle_turn("tokens", CancellationToken::new())
            .await?;
        let exceeded = exceeded_of(&stopped);
        assert_eq!(exceeded.kind, BudgetLimitKind::Tokens);
        assert_eq!(exceeded.budget.max_tokens, Some(200));
        assert_eq!(exceeded.usage.total_tokens(), 200);
        assert_eq!(exceeded.usage.input_tokens, 100);
        assert_eq!(exceeded.usage.output_tokens, 50);
        assert_eq!(exceeded.usage.reasoning_tokens, 30);
        assert_eq!(exceeded.usage.cache_read_tokens, 40);
        assert_eq!(exceeded.usage.cache_write_tokens, 10);
        assert_eq!(fx.backend.request_count().await, 1);
        assert_eq!(fx.probe_calls.load(Ordering::SeqCst), 1);
        assert_paired_history(&fx.handle.services().runtime).await;
        fx.handle.close().await;

        // Exact equality on a final answer is within budget and completes.
        let exact = fixture(
            ModelLimits::default(),
            vec![Ok(text_response("exact", usage(100, 50, 40, 10, 30)))],
            None,
        )
        .await?;
        exact
            .handle
            .services()
            .runtime
            .set_task_budget(TaskBudget {
                max_tokens: Some(200),
                ..TaskBudget::default()
            })?;
        let done = exact.handle.run_turn("go").await?;
        assert_eq!(done.outcome, TurnOutcome::Completed);
        assert_eq!(budget_of(&done).usage.total_tokens(), 200);
        assert!(budget_of(&done).exceeded.is_none());
        exact.handle.close().await;

        // Overrun (201 > 200) stops before executing ANY tool of the response, pairs both,
        // and does not clamp reported consumption to the cap.
        let over = fixture(
            ModelLimits::default(),
            vec![Ok(ModelResponse {
                content: vec![tool_call_content("a1"), tool_call_content("a2")],
                usage: usage(101, 50, 40, 10, 30),
                context_tokens: None,
                finish_reason: Some(FinishReason::ToolCalls),
            })],
            None,
        )
        .await?;
        over.handle.services().runtime.set_task_budget(TaskBudget {
            max_tokens: Some(200),
            ..TaskBudget::default()
        })?;
        let result = over
            .handle
            .settle_turn("overrun", CancellationToken::new())
            .await?;
        let exceeded = exceeded_of(&result);
        assert_eq!(exceeded.kind, BudgetLimitKind::Tokens);
        assert_eq!(exceeded.usage.total_tokens(), 201);
        assert_eq!(exceeded.budget.max_tokens, Some(200));
        assert_eq!(over.probe_calls.load(Ordering::SeqCst), 0);
        assert_eq!(over.backend.request_count().await, 1);
        let events = over.handle.services().runtime.session().snapshot().await?;
        assert_terminal_boundary(&events);
        let failed_results = events
            .iter()
            .filter_map(|event| match &event.kind {
                EventKind::ToolResult {
                    call_id,
                    failed: true,
                    output,
                    ..
                } => Some((call_id.as_str(), output.as_str())),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(failed_results.len(), 2);
        for (_, output) in &failed_results {
            assert!(is_budget_exceeded_message(
                output.strip_prefix("Error: ").unwrap_or(output)
            ));
        }
        assert_paired_history(&over.handle.services().runtime).await;
        // Usage event was persisted for the over-budget response.
        assert!(events.iter().any(|event| matches!(
            &event.kind,
            EventKind::Usage {
                input: 101,
                output: 50,
                ..
            }
        )));
        over.handle.close().await;
        Ok(())
    }

    fn tool_call_content(id: &str) -> AssistantContent {
        AssistantContent::ToolCall(ToolCall::new(
            ToolCallId::new(id).unwrap(),
            ToolFunction::new("probe".to_string(), json!({})),
        ))
    }

    #[tokio::test]
    async fn cost_budget_boundaries_and_pricing_modes() -> Result<()> {
        // 125k*2 + 31.25k*4 + 125k*0.5 + 125k*1 per 1M = 0.25 + 0.125 + 0.0625 + 0.125 = 0.5625 exact.
        let sample = || usage(125_000, 31_250, 125_000, 125_000, 0);

        // Exact equality on tool response: tools run, no further model request.
        let fx = fixture(
            priced_limits(),
            vec![Ok(tool_response("c1", "probe", sample()))],
            None,
        )
        .await?;
        fx.handle.services().runtime.set_task_budget(TaskBudget {
            max_cost_usd: Some(0.5625),
            ..TaskBudget::default()
        })?;
        let stopped = fx.handle.run_turn("cost").await.unwrap_err();
        assert!(is_budget_exceeded_message(&stopped.to_string()));
        assert_eq!(fx.backend.request_count().await, 1);
        assert_eq!(fx.probe_calls.load(Ordering::SeqCst), 1);
        assert_paired_history(&fx.handle.services().runtime).await;
        fx.handle.close().await;

        // Overrun 0.5625 > 0.5: no tools run, unclamped cost reported, next request not sent.
        let fx = fixture(
            priced_limits(),
            vec![
                Ok(tool_response("c1", "probe", sample())),
                Ok(text_response("unreached", None)),
            ],
            None,
        )
        .await?;
        fx.handle.services().runtime.set_task_budget(TaskBudget {
            max_cost_usd: Some(0.5),
            ..TaskBudget::default()
        })?;
        let result = fx
            .handle
            .settle_turn("cost overrun", CancellationToken::new())
            .await?;
        let exceeded = exceeded_of(&result);
        assert_eq!(exceeded.kind, BudgetLimitKind::Cost);
        assert_eq!(exceeded.usage.cost_usd, 0.5625);
        assert_eq!(exceeded.budget.max_cost_usd, Some(0.5));
        assert!(exceeded.usage.price_known());
        assert_eq!(fx.probe_calls.load(Ordering::SeqCst), 0);
        assert_eq!(fx.backend.request_count().await, 1);
        let usage_cost = fx
            .handle
            .services()
            .runtime
            .session()
            .snapshot()
            .await?
            .into_iter()
            .find_map(|event| match event.kind {
                EventKind::Usage { cost, .. } => Some(cost),
                _ => None,
            });
        assert_eq!(usage_cost, Some(0.5625));
        assert_paired_history(&fx.handle.services().runtime).await;
        fx.handle.close().await;

        // Explicit Known rates price both the budget and Usage events when limits have zero cost.
        let explicit = fixture(
            ModelLimits::default(),
            vec![Ok(text_response(
                "priced by caller",
                usage(300_000, 0, 0, 0, 0),
            ))],
            None,
        )
        .await?;
        let rates = ModelCost {
            input: 2.0,
            ..ModelCost::default()
        };
        explicit
            .handle
            .services()
            .runtime
            .set_task_budget(TaskBudget {
                max_cost_usd: Some(0.5),
                pricing: ModelPricing::Known(rates),
                ..TaskBudget::default()
            })?;
        let result = explicit
            .handle
            .settle_turn("explicit rates", CancellationToken::new())
            .await?;
        let exceeded = exceeded_of(&result);
        assert_eq!(exceeded.kind, BudgetLimitKind::Cost);
        assert_eq!(exceeded.usage.cost_usd, 0.6);
        assert!(exceeded.usage.price_known());
        assert_eq!(explicit.backend.request_count().await, 1);
        let usage_cost = explicit
            .handle
            .services()
            .runtime
            .session()
            .snapshot()
            .await?
            .into_iter()
            .find_map(|event| match event.kind {
                EventKind::Usage { cost, .. } => Some(cost),
                _ => None,
            });
        assert_eq!(usage_cost, Some(0.6));
        explicit.handle.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn unknown_price_never_treated_as_free_and_bound_session_reopens() -> Result<()> {
        let fx = fixture(
            ModelLimits::default(),
            vec![
                Ok(text_response("must not be called", usage(5, 5, 0, 0, 0))),
                Ok(text_response("known free ok", usage(5, 5, 0, 0, 0))),
            ],
            None,
        )
        .await?;
        let runtime = fx.runtime().clone();
        runtime.set_task_budget(TaskBudget {
            max_cost_usd: Some(1.0),
            ..TaskBudget::default()
        })?;
        let result = fx
            .handle
            .settle_turn("cost on unpriced model", CancellationToken::new())
            .await?;
        let exceeded = exceeded_of(&result);
        assert_eq!(exceeded.kind, BudgetLimitKind::UnknownPrice);
        assert_eq!(exceeded.usage.model_calls, 0);
        assert_eq!(exceeded.usage.cost_usd, 0.0);
        assert_eq!(exceeded.budget.max_cost_usd, Some(1.0));
        assert_eq!(fx.backend.request_count().await, 0);
        // Neither scripted response was consumed by the blocked turn.
        assert_eq!(fx.backend.responses.lock().await.len(), 2);
        assert_terminal_boundary(&runtime.session().snapshot().await?);
        assert!(runtime.session().pending_inputs().await?.is_empty());
        // Drop the intentionally unreached prompt script so the next turn gets the free-model script.
        fx.backend.responses.lock().await.pop_front();
        fx.handle.close().await;

        // Bound-root reopen accepts the TurnFinished tail with no pending input,
        // and budget configuration is fresh (unlimited) until the host sets it.
        let reopened = fx.reopen_bound().await?;
        assert!(reopened.services().runtime.task_budget().is_unlimited());
        // Explicit known-free pricing lets the same cost budget run and complete.
        reopened.services().runtime.set_task_budget(TaskBudget {
            max_cost_usd: Some(1.0),
            pricing: ModelPricing::Known(ModelCost::default()),
            ..TaskBudget::default()
        })?;
        let ok = reopened
            .settle_turn("known free", CancellationToken::new())
            .await?;
        assert_eq!(ok.outcome, TurnOutcome::Completed);
        assert_eq!(ok.text.as_deref(), Some("known free ok"));
        assert_eq!(budget_of(&ok).usage.cost_usd, 0.0);
        assert!(budget_of(&ok).usage.price_known());
        assert_eq!(fx.backend.request_count().await, 1);
        reopened.close().await;

        // Explicit Unknown pricing also refuses even when limits carry non-zero rates.
        let forced = fixture(
            priced_limits(),
            vec![Ok(text_response("unreached", None))],
            None,
        )
        .await?;
        forced.runtime().set_task_budget(TaskBudget {
            max_cost_usd: Some(10.0),
            pricing: ModelPricing::Unknown,
            ..TaskBudget::default()
        })?;
        let blocked = forced
            .handle
            .settle_turn("forced unknown", CancellationToken::new())
            .await?;
        assert_eq!(exceeded_of(&blocked).kind, BudgetLimitKind::UnknownPrice);
        assert_eq!(forced.backend.request_count().await, 0);
        forced.handle.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn unpriced_and_unreported_consumption_are_not_hidden_as_verified_spend() -> Result<()> {
        // Token budget only, unknown price: requests run, but unpriced reports are counted.
        let fx = fixture(
            ModelLimits::default(),
            vec![
                Ok(tool_response("c1", "probe", None)),
                Ok(text_response("done without usage", None)),
            ],
            None,
        )
        .await?;
        fx.runtime().set_task_budget(TaskBudget {
            max_model_calls: Some(5),
            max_tokens: Some(1_000),
            ..TaskBudget::default()
        })?;
        let missing = fx
            .handle
            .settle_turn("missing usage", CancellationToken::new())
            .await?;
        assert_eq!(missing.outcome, TurnOutcome::Completed);
        let reported = &budget_of(&missing).usage;
        assert_eq!(reported.model_calls, 2);
        assert_eq!(reported.usage_reports, 0);
        assert_eq!(reported.unreported_calls(), 2);
        assert_eq!(reported.total_tokens(), 0);
        fx.handle.close().await;

        // Non-zero reported usage with all-zero ModelLimits.cost: unpriced_reports flags it.
        let unpriced = fixture(
            ModelLimits::default(),
            vec![Ok(text_response("ok", usage(10, 5, 0, 0, 0)))],
            None,
        )
        .await?;
        unpriced.runtime().set_task_budget(TaskBudget {
            max_tokens: Some(1_000),
            ..TaskBudget::default()
        })?;
        let result = unpriced
            .handle
            .settle_turn("unpriced tokens", CancellationToken::new())
            .await?;
        assert_eq!(result.outcome, TurnOutcome::Completed);
        let usage = &budget_of(&result).usage;
        assert_eq!(usage.total_tokens(), 15);
        assert_eq!(usage.unreported_calls(), 0);
        assert_eq!(usage.unpriced_reports, 1);
        assert!(!usage.price_known());
        assert_eq!(usage.cost_usd, 0.0);
        unpriced.handle.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn token_budget_accumulates_across_tool_iterations() -> Result<()> {
        // Request 1 reports 60 tokens + tool call; request 2 reports 40 tokens + final text -> 100 exact.
        let fx = fixture(
            ModelLimits::default(),
            vec![
                Ok(tool_response("c1", "probe", usage(40, 20, 0, 0, 0))),
                Ok(text_response("finished at cap", usage(30, 10, 0, 0, 0))),
                Ok(text_response("unreached", None)),
            ],
            None,
        )
        .await?;
        fx.runtime().set_task_budget(TaskBudget {
            max_tokens: Some(100),
            ..TaskBudget::default()
        })?;
        let done = fx
            .handle
            .settle_turn("two iterations", CancellationToken::new())
            .await?;
        assert_eq!(done.outcome, TurnOutcome::Completed);
        assert_eq!(done.text.as_deref(), Some("finished at cap"));
        assert_eq!(budget_of(&done).usage.total_tokens(), 100);
        assert_eq!(budget_of(&done).usage.usage_reports, 2);
        assert_eq!(fx.backend.request_count().await, 2);

        // Now same 60-token first response followed by a 40-token TOOL response: remaining 0 blocks #3.
        let fx2 = fixture(
            ModelLimits::default(),
            vec![
                Ok(tool_response("c1", "probe", usage(40, 20, 0, 0, 0))),
                Ok(tool_response("c2", "probe", usage(30, 10, 0, 0, 0))),
                Ok(text_response("unreached", None)),
            ],
            None,
        )
        .await?;
        fx2.runtime().set_task_budget(TaskBudget {
            max_tokens: Some(100),
            ..TaskBudget::default()
        })?;
        let stopped = fx2
            .handle
            .settle_turn("three wanted", CancellationToken::new())
            .await?;
        assert_eq!(exceeded_of(&stopped).kind, BudgetLimitKind::Tokens);
        assert_eq!(exceeded_of(&stopped).usage.total_tokens(), 100);
        assert_eq!(fx2.backend.request_count().await, 2);
        assert_eq!(fx2.probe_calls.load(Ordering::SeqCst), 2);
        assert_paired_history(fx2.runtime()).await;
        fx.handle.close().await;
        fx2.handle.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn retries_cannot_bypass_model_call_cap() -> Result<()> {
        let fx = fixture(
            ModelLimits::default(),
            vec![
                Err(anyhow::Error::new(ModelFailure::new(
                    ModelFailureKind::RateLimit,
                    "slow down",
                ))),
                Err(anyhow::Error::new(ModelFailure::new(
                    ModelFailureKind::RateLimit,
                    "slow down again",
                ))),
                Ok(text_response("third attempt must not be sent", None)),
            ],
            None,
        )
        .await?;
        fx.runtime().set_task_budget(TaskBudget {
            max_model_calls: Some(2),
            ..TaskBudget::default()
        })?;
        let result = timeout(
            TIMEOUT,
            fx.handle
                .settle_turn("retry budget", CancellationToken::new()),
        )
        .await??;
        assert_eq!(exceeded_of(&result).kind, BudgetLimitKind::ModelCalls);
        assert_eq!(exceeded_of(&result).usage.model_calls, 2);
        assert_eq!(exceeded_of(&result).usage.unreported_calls(), 2);
        assert_eq!(fx.backend.request_count().await, 2);
        // Only the first retry was scheduled; no retry delay or ModelRetry for the blocked 3rd call.
        let retries = fx
            .runtime()
            .session()
            .snapshot()
            .await?
            .into_iter()
            .filter(|event| matches!(event.kind, EventKind::ModelRetry { .. }))
            .count();
        assert_eq!(retries, 1);
        assert_paired_history(fx.runtime()).await;
        fx.handle.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn overflow_recovery_retry_respects_model_call_cap() -> Result<()> {
        let fx = fixture(
            ModelLimits::default(),
            vec![
                Err(anyhow::Error::new(ModelFailure::new(
                    ModelFailureKind::ContextOverflow,
                    "context length exceeded",
                ))),
                Ok(text_response("must not be sent", None)),
            ],
            None,
        )
        .await?;
        fx.runtime()
            .set_rollover_settings(RolloverSettings::default())
            .await;
        fx.runtime()
            .session()
            .append_batch(vec![
                EventKind::ModelMessage {
                    message: rig::message::Message::user("prior"),
                },
                EventKind::ModelMessage {
                    message: rig::message::Message::assistant("prior answer"),
                },
            ])
            .await?;
        fx.runtime().set_task_budget(TaskBudget {
            max_model_calls: Some(1),
            ..TaskBudget::default()
        })?;
        let result = timeout(
            TIMEOUT,
            fx.handle.settle_turn("overflow", CancellationToken::new()),
        )
        .await??;
        assert_eq!(exceeded_of(&result).kind, BudgetLimitKind::ModelCalls);
        assert_eq!(fx.backend.request_count().await, 1);
        assert_terminal_boundary(&fx.runtime().session().snapshot().await?);
        fx.handle.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn absorbed_steer_keeps_turn_budget_and_queued_task_starts_fresh() -> Result<()> {
        let release = Arc::new(Notify::new());
        let fx = fixture(
            ModelLimits::default(),
            vec![
                Ok(tool_response("c1", "probe", None)),
                Ok(text_response("task2 answer", None)),
                Ok(text_response("unreached", None)),
            ],
            Some(release.clone()),
        )
        .await?;
        let runtime = fx.runtime().clone();
        let mut completions = runtime.subscribe_turn_completions();
        runtime.set_task_budget(TaskBudget {
            max_model_calls: Some(1),
            ..TaskBudget::default()
        })?;

        let first = runtime
            .submit("task1".to_string(), SubmitKind::Prompt)
            .await?;
        let started = fx.started.as_ref().unwrap().clone();
        timeout(TIMEOUT, started.notified()).await?;

        let steer = runtime
            .submit("steer direction".to_string(), SubmitKind::Steer)
            .await?;
        let queued = runtime
            .submit("task2 queued".to_string(), SubmitKind::Prompt)
            .await?;
        release.notify_one();

        timeout(TIMEOUT, runtime.wait_until_idle()).await?;
        // Turn 1 made 1 model call; after absorbing the steer it needed a 2nd, which was NOT sent.
        assert_eq!(fx.backend.request_count().await, 1);
        let completion = completions.recv().await.unwrap();
        assert_eq!(completion.submission_id, first.id);
        assert_budget_failed(&completion.outcome);
        // Steer absorbed into turn 1 gets no separate turn completion; failed turn stops queue drain.
        assert!(completions.try_recv().is_err());
        assert_eq!(runtime.turn_budget_report(steer.id), None);
        assert!(runtime.turn_budget_report(queued.id).is_none());
        let pending = runtime.session().pending_inputs().await?;
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].id as u64, queued.id);

        // Steer text is in turn 1's transcript history (absorbed by current turn).
        let history_text = serde_json::to_string(&runtime.session().model_history().await)?;
        assert!(history_text.contains("steer direction"));

        // Starting the queued prompt runs a new turn with a fresh allowance for the same budget.
        assert!(runtime.resume_pending().await?);
        timeout(TIMEOUT, runtime.wait_until_idle()).await?;
        let second_completion = completions.recv().await.unwrap();
        assert_eq!(second_completion.submission_id, queued.id);
        assert_eq!(second_completion.outcome, TurnOutcome::Completed);
        assert!(completions.try_recv().is_err());
        assert_eq!(fx.backend.request_count().await, 2);
        let second_report = runtime.turn_budget_report(queued.id).expect("task2 report");
        assert_eq!(second_report.usage.model_calls, 1);
        assert!(second_report.exceeded.is_none());
        assert_eq!(fx.handle.result().await.as_deref(), Some("task2 answer"));
        fx.handle.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn per_submission_budget_overrides_and_never_leaks() -> Result<()> {
        let fx = fixture(
            ModelLimits::default(),
            vec![
                Ok(text_response("after zero", None)),
                Ok(text_response("custom ok", None)),
            ],
            None,
        )
        .await?;
        let runtime = fx.runtime().clone();
        let mut completions = runtime.subscribe_turn_completions();
        assert!(runtime.task_budget().is_unlimited());

        let zero = runtime
            .submit_exclusive_with_budget(
                "no calls".to_string(),
                TaskBudget {
                    max_model_calls: Some(0),
                    ..TaskBudget::default()
                },
            )
            .await?;
        let completion = timeout(TIMEOUT, completions.recv()).await?.unwrap();
        assert_eq!(completion.submission_id, zero.id);
        assert_budget_failed(&completion.outcome);
        assert_eq!(fx.backend.request_count().await, 0);
        assert!(runtime.task_budget().is_unlimited());
        assert_eq!(
            runtime
                .turn_budget_report(zero.id)
                .unwrap()
                .exceeded
                .unwrap()
                .kind,
            BudgetLimitKind::ModelCalls
        );

        // Next task without an explicit budget is unlimited again.
        let normal = fx
            .handle
            .settle_turn("normal", CancellationToken::new())
            .await?;
        assert_eq!(normal.outcome, TurnOutcome::Completed);
        assert_eq!(normal.text.as_deref(), Some("after zero"));
        assert!(normal.budget.is_none());
        assert_eq!(fx.backend.request_count().await, 1);

        // Explicit budget overrides a restrictive runtime default, then default returns.
        runtime.set_task_budget(TaskBudget {
            max_model_calls: Some(0),
            ..TaskBudget::default()
        })?;
        let custom = runtime
            .submit_prompt_with_budget(
                crate::agent::AgentPrompt::text("custom"),
                SubmitKind::Prompt,
                TaskBudget {
                    max_model_calls: Some(2),
                    ..TaskBudget::default()
                },
            )
            .await?;
        let done = timeout(TIMEOUT, async {
            loop {
                let completion = completions.recv().await.unwrap();
                if completion.submission_id == custom.id {
                    break completion;
                }
            }
        })
        .await?;
        assert_eq!(done.outcome, TurnOutcome::Completed);
        let report = runtime.turn_budget_report(custom.id).unwrap();
        assert_eq!(report.budget.max_model_calls, Some(2));
        assert_eq!(report.usage.model_calls, 1);
        fx.handle.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn cancellation_under_budget_is_not_budget_exceeded_and_next_task_runs() -> Result<()> {
        let fx = fixture_with_hang(ModelLimits::default(), vec![], None, true).await?;
        let runtime = fx.runtime().clone();
        runtime.set_task_budget(TaskBudget {
            max_model_calls: Some(5),
            max_tokens: Some(50_000),
            ..TaskBudget::default()
        })?;
        let token = CancellationToken::new();
        let handle = fx.handle.clone();
        let run_token = token.clone();
        let run = tokio::spawn(async move { handle.settle_turn("hang", run_token).await });
        timeout(TIMEOUT, async {
            while fx.backend.request_count().await == 0 {
                tokio::task::yield_now().await;
            }
            while runtime
                .active_task_budget_usage()
                .is_none_or(|usage| usage.model_calls == 0)
            {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        assert_eq!(
            runtime
                .active_task_budget_usage()
                .map(|usage| usage.model_calls),
            Some(1)
        );
        token.cancel();
        let result = timeout(TIMEOUT, run).await???;
        assert_eq!(result.outcome, TurnOutcome::Cancelled);
        let report = budget_of(&result);
        assert!(report.exceeded.is_none());
        assert_eq!(report.usage.model_calls, 1);
        assert_eq!(report.usage.unreported_calls(), 1);
        assert_eq!(runtime.active_task_budget_usage(), None);

        // Feed the next task a response (backend hang only applied to first call) and run it.
        assert_eq!(fx.backend.request_count().await, 1);
        fx.backend
            .responses
            .lock()
            .await
            .push_back(Ok(text_response("fresh after cancel", None)));
        let next = fx
            .handle
            .settle_turn("next", CancellationToken::new())
            .await?;
        assert_eq!(next.outcome, TurnOutcome::Completed);
        assert_eq!(next.text.as_deref(), Some("fresh after cancel"));
        assert_eq!(budget_of(&next).usage.model_calls, 1);
        assert!(budget_of(&next).exceeded.is_none());
        fx.handle.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn active_budget_usage_updates_live() -> Result<()> {
        let release = Arc::new(Notify::new());
        let fx = fixture(
            ModelLimits::default(),
            vec![
                Ok(tool_response("c1", "probe", usage(40, 10, 0, 0, 0))),
                Ok(text_response("live done", None)),
            ],
            Some(release.clone()),
        )
        .await?;
        fx.runtime().set_task_budget(TaskBudget {
            max_model_calls: Some(4),
            ..TaskBudget::default()
        })?;
        let handle = fx.handle.clone();
        let run = tokio::spawn(async move {
            handle
                .settle_turn("live usage", CancellationToken::new())
                .await
        });
        timeout(TIMEOUT, fx.started.as_ref().unwrap().notified()).await?;
        let live = fx
            .runtime()
            .active_task_budget_usage()
            .expect("active budget usage");
        assert_eq!(live.model_calls, 1);
        assert_eq!(live.input_tokens, 40);
        assert_eq!(live.output_tokens, 10);
        assert_eq!(live.usage_reports, 1);
        release.notify_one();
        let result = timeout(TIMEOUT, run).await???;
        assert_eq!(result.outcome, TurnOutcome::Completed);
        assert_eq!(fx.runtime().active_task_budget_usage(), None);
        fx.handle.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn invalid_budget_values_are_rejected_before_persisting_input() -> Result<()> {
        let fx = fixture(ModelLimits::default(), vec![], None).await?;
        let runtime = fx.runtime().clone();
        for bad_cost in [-0.01, f64::NAN, f64::INFINITY] {
            let budget = TaskBudget {
                max_cost_usd: Some(bad_cost),
                ..TaskBudget::default()
            };
            assert!(runtime.set_task_budget(budget.clone()).is_err());
            assert!(
                runtime
                    .submit_prompt_with_budget(
                        crate::agent::AgentPrompt::text("invalid"),
                        SubmitKind::Prompt,
                        budget,
                    )
                    .await
                    .is_err()
            );
        }
        let bad_rate = TaskBudget {
            max_cost_usd: Some(1.0),
            pricing: ModelPricing::Known(ModelCost {
                input: -1.0,
                ..ModelCost::default()
            }),
            ..TaskBudget::default()
        };
        assert!(runtime.set_task_budget(bad_rate).is_err());
        assert!(runtime.task_budget().is_unlimited());
        assert!(runtime.session().pending_inputs().await?.is_empty());
        assert_eq!(fx.backend.request_count().await, 0);
        assert!(
            !runtime
                .session()
                .snapshot()
                .await?
                .iter()
                .any(|event| matches!(event.kind, EventKind::User { .. }))
        );
        fx.handle.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn cancel_during_first_call_at_call_cap_stays_cancelled() -> Result<()> {
        let fx = fixture_with_hang(ModelLimits::default(), vec![], None, true).await?;
        fx.runtime().set_task_budget(TaskBudget {
            max_model_calls: Some(1),
            ..TaskBudget::default()
        })?;
        let token = CancellationToken::new();
        let handle = fx.handle.clone();
        let run_token = token.clone();
        let run = tokio::spawn(async move { handle.settle_turn("cancel me", run_token).await });
        timeout(TIMEOUT, async {
            while fx.backend.request_count().await == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        token.cancel();
        let result = timeout(TIMEOUT, run).await???;
        assert_eq!(result.outcome, TurnOutcome::Cancelled);
        let report = budget_of(&result);
        assert!(
            report.exceeded.is_none(),
            "cancel must not become budget exceeded: {report:?}"
        );
        assert_eq!(report.usage.model_calls, 1);
        assert_eq!(fx.backend.request_count().await, 1);
        fx.handle.close().await;

        let fx2 = fixture_with_hang(ModelLimits::default(), vec![], None, true).await?;
        fx2.runtime().set_task_budget(TaskBudget {
            max_model_calls: Some(1),
            ..TaskBudget::default()
        })?;
        let runtime = fx2.runtime().clone();
        let submitted = runtime
            .submit_exclusive("cancel via interrupt".to_string())
            .await?;
        timeout(TIMEOUT, async {
            while fx2.backend.request_count().await == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        assert!(runtime.interrupt_turn().await);
        timeout(TIMEOUT, runtime.wait_until_idle()).await?;
        let report = runtime
            .turn_budget_report(submitted.id)
            .expect("budget report recorded for cancelled turn");
        assert!(
            report.exceeded.is_none(),
            "interrupt must not become budget exceeded: {report:?}"
        );
        assert_eq!(report.usage.model_calls, 1);
        assert_eq!(fx2.backend.request_count().await, 1);
        fx2.handle.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn non_retryable_failure_at_call_cap_keeps_original_error() -> Result<()> {
        let cases: Vec<(&str, anyhow::Error)> = vec![
            ("plain failure", anyhow::anyhow!("model failed plain")),
            (
                "quota failure",
                anyhow::Error::new(ModelFailure::new(
                    ModelFailureKind::Quota,
                    "insufficient quota",
                )),
            ),
            (
                "context overflow without rollover",
                anyhow::Error::new(ModelFailure::new(
                    ModelFailureKind::ContextOverflow,
                    "context length exceeded",
                )),
            ),
        ];
        for (label, error) in cases {
            let expected = format!("{error:#}");
            let fx = fixture(ModelLimits::default(), vec![Err(error)], None).await?;
            if label == "context overflow without rollover" {
                fx.runtime()
                    .set_rollover_settings(RolloverSettings {
                        enabled: false,
                        ..RolloverSettings::default()
                    })
                    .await;
            }
            fx.runtime().set_task_budget(TaskBudget {
                max_model_calls: Some(1),
                ..TaskBudget::default()
            })?;
            let result = fx
                .handle
                .settle_turn("fail", CancellationToken::new())
                .await?;
            match &result.outcome {
                TurnOutcome::Failed(message) => {
                    assert_eq!(message, &expected, "case {label}: original error preserved");
                    assert!(!is_budget_exceeded_message(message));
                }
                other => panic!("case {label}: expected Failed, got {other:?}"),
            }
            let report = budget_of(&result);
            assert!(report.exceeded.is_none(), "case {label}: {report:?}");
            assert_eq!(report.usage.model_calls, 1);
            assert_eq!(report.usage.unreported_calls(), 1);
            assert_eq!(fx.backend.request_count().await, 1);
            let events = fx.runtime().session().snapshot().await?;
            assert!(matches!(
                events.last().map(|event| &event.kind),
                Some(EventKind::TurnFinished)
            ));
            assert!(matches!(
                events[events.len() - 2].kind,
                EventKind::Error { ref text } if text == &expected
            ));
            fx.handle.close().await;
        }
        Ok(())
    }

    #[tokio::test]
    async fn retryable_failure_within_call_budget_still_recovers() -> Result<()> {
        let fx = fixture(
            ModelLimits::default(),
            vec![
                Err(anyhow::Error::new(ModelFailure::new(
                    ModelFailureKind::RateLimit,
                    "rate limited once",
                ))),
                Ok(text_response(
                    "recovered within budget",
                    usage(10, 5, 0, 0, 0),
                )),
            ],
            None,
        )
        .await?;
        fx.runtime().set_task_budget(TaskBudget {
            max_model_calls: Some(2),
            ..TaskBudget::default()
        })?;
        let result = timeout(
            TIMEOUT,
            fx.handle
                .settle_turn("retry once", CancellationToken::new()),
        )
        .await??;
        assert_eq!(result.outcome, TurnOutcome::Completed);
        assert_eq!(result.text.as_deref(), Some("recovered within budget"));
        let report = budget_of(&result);
        assert!(report.exceeded.is_none());
        assert_eq!(report.usage.model_calls, 2);
        assert_eq!(report.usage.unreported_calls(), 1);
        assert_eq!(fx.backend.request_count().await, 2);
        let retries = fx
            .runtime()
            .session()
            .snapshot()
            .await?
            .into_iter()
            .filter(|event| matches!(event.kind, EventKind::ModelRetry { .. }))
            .count();
        assert_eq!(retries, 1);
        fx.handle.close().await;
        Ok(())
    }
}
