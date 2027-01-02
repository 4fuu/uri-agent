//! Session hosts, model resolution, and the minimal simple-mode service graph.

mod builder;
pub use crate::runtime::{TurnOutcome, TurnResult};
pub use builder::AgentHostBuilder;
use tokio_util::sync::CancellationToken;

use crate::builtins::collaboration::CollaborationState;
use crate::builtins::context::ContextState;
use crate::catalog::{ModelCatalog, ModelLimits};
use crate::config::AgentEnvironment;
use crate::config::ConfigManager;
use crate::model::configured_backend;
use crate::plugin::{
    ModelToolRegistry, PluginHost, PluginRegistry, StartupContribution, ToolCatalog,
};
use crate::prompts::{PromptEntry, PromptModule};
use crate::remote::ControlPlane;
use crate::remote::tools::{RemoteTool, WORKSPACE_TOOLS};
use crate::runtime::{AgentRuntime, RuntimeInitializer};
use crate::session::{EventKind, Session, SessionContext};
pub(crate) use crate::types::image_media_type;
pub use crate::types::{
    AgentPrompt, AgentSpec, CapabilitySelection, PromptContent, ROOT_AGENT_DEPTH, SubmitKind,
    SystemPromptSelection,
};
use anyhow::Result;
use async_trait::async_trait;
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use tokio::sync::{Mutex, OwnedMutexGuard};

#[derive(Clone, Debug, Default)]
pub struct AgentOpenOptions {
    pub extra_mcp: BTreeMap<String, serde_json::Value>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TaskOpenPolicy {
    None,
    Clean,
    Reconcile,
}

async fn has_task_session_marker(session: &Session) -> bool {
    session
        .private_record(crate::runtime::tasks::TASK_SESSION_MARKER)
        .await
        .as_ref()
        == Some(&crate::runtime::tasks::task_session_marker_value())
}

async fn is_clean_session_tail(session: &Session, skip_archive: bool) -> Result<bool> {
    let tail = if skip_archive {
        session.last_non_archive_event().await?
    } else {
        session.tail_events(1).await?.pop()
    };
    let Some(event) = tail else {
        return Ok(false);
    };
    Ok(match event.kind {
        EventKind::SessionContext { .. } | EventKind::TurnFinished => true,
        EventKind::Error { .. } => {
            session.private_record(CLEAN_CANCEL).await == Some(event.sequence.into())
        }
        _ => false,
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentStatus {
    Idle,
    Running,
    Closed,
}

pub struct AgentServices {
    pub runtime: Arc<AgentRuntime>,
    pub context_window: usize,
    pub model_ready: bool,
    plugins: Arc<PluginRegistry>,
}

const CLEAN_CANCEL: &str = "uat-core/bound-root/cancelled-before-delivery";

struct AgentInstance {
    services: AgentServices,
    bound: bool,
    closed: AtomicBool,
    cleanup_done: CancellationToken,
    state_lock: Mutex<()>,
}

#[derive(Clone)]
pub struct AgentHandle {
    host: AgentHost,
    instance: Arc<AgentInstance>,
}

impl AgentHandle {
    pub fn session_id(&self) -> &str {
        self.instance.services.runtime.session().id()
    }

    pub fn services(&self) -> &AgentServices {
        &self.instance.services
    }

    pub async fn spec(&self) -> AgentSpec {
        self.instance.services.runtime.session().spec().await
    }

    /// Wait for existing work to settle, then run one exclusive turn without printing.
    pub async fn run_turn(&self, prompt: impl Into<AgentPrompt>) -> Result<TurnResult> {
        self.run_turn_with_options(prompt, |_| {}, CancellationToken::new())
            .await
    }

    /// Report progress for this submission only. Cancellation waits for its durable terminal
    /// boundary and returns an error; cancelling while waiting leaves earlier work alone.
    pub async fn run_turn_with_options(
        &self,
        prompt: impl Into<AgentPrompt>,
        progress: impl FnMut(String) + Send,
        cancellation: CancellationToken,
    ) -> Result<TurnResult> {
        let runtime = &self.services().runtime;
        tokio::select! {
            biased;
            _ = cancellation.cancelled() => anyhow::bail!("the turn was cancelled"),
            _ = runtime.wait_until_idle() => {}
        }
        self.ensure_open().await?;
        crate::execute::drive_turn(
            runtime,
            prompt.into(),
            runtime.session().subscribe(),
            progress,
            cancellation,
        )
        .await
    }

    /// Submit exclusively, preserving the typed outcome even on failure or cancellation.
    /// The caller owns admission. Cancellation targets this submission after acceptance.
    pub async fn settle_turn(
        &self,
        prompt: impl Into<AgentPrompt>,
        cancellation: CancellationToken,
    ) -> Result<TurnResult> {
        let runtime = &self.services().runtime;
        self.ensure_open().await?;
        let session = runtime.session();
        let before = session.head_sequence().await;
        let (result, through) = crate::execute::settle_turn(
            runtime,
            prompt.into(),
            session.subscribe(),
            |_| {},
            cancellation,
        )
        .await?;
        runtime.wait_until_idle().await;
        if self.instance.bound {
            let tail = session.tail_events(1).await?;
            let event = tail
                .last()
                .ok_or_else(|| anyhow::anyhow!("missing turn boundary"))?;
            anyhow::ensure!(
                session.pending_inputs().await?.is_empty()
                    && through == Some(event.sequence)
                    && through > before,
                "submission has no clean durable boundary"
            );
            match event.kind {
                EventKind::TurnFinished => {}
                EventKind::Error { .. }
                    if result.outcome == TurnOutcome::Cancelled
                        && before.and_then(|n| n.checked_add(1)) == through =>
                {
                    session
                        .stage_private_record(CLEAN_CANCEL, event.sequence.into())
                        .await?;
                    session
                        .persist_private_records(&[CLEAN_CANCEL.to_owned()])
                        .await?;
                }
                _ => anyhow::bail!("submission ended without a terminal event"),
            }
        }
        Ok(result)
    }

    pub async fn submit(&self, text: impl Into<String>, kind: SubmitKind) -> Result<u64> {
        self.submit_prompt(AgentPrompt::text(text), kind).await
    }

    pub async fn submit_prompt(&self, prompt: AgentPrompt, kind: SubmitKind) -> Result<u64> {
        let _mutation = self.host.session_mutation_lock().await;
        let _state = self.instance.state_lock.lock().await;
        self.ensure_open().await?;
        Ok(self
            .instance
            .services
            .runtime
            .submit_prompt(prompt, kind)
            .await?
            .id)
    }

    pub async fn submit_prompt_exclusive(&self, prompt: AgentPrompt) -> Result<u64> {
        let _mutation = self.host.session_mutation_lock().await;
        let _state = self.instance.state_lock.lock().await;
        self.ensure_open().await?;
        Ok(self
            .instance
            .services
            .runtime
            .submit_prompt_exclusive(prompt)
            .await?
            .id)
    }

    async fn ensure_open(&self) -> Result<()> {
        if self.instance.closed.load(Ordering::Acquire) {
            anyhow::bail!("Agent handle is closed");
        }
        if self.instance.services.runtime.session().is_archived().await {
            anyhow::bail!("session is archived");
        }
        Ok(())
    }

    pub async fn is_archived(&self) -> bool {
        self.instance.services.runtime.session().is_archived().await
    }

    pub async fn set_archived(&self, archived: bool) -> Result<()> {
        let _mutation = self.host.session_mutation_lock().await;
        let _state = self.instance.state_lock.lock().await;
        if self.instance.closed.load(Ordering::Acquire) {
            anyhow::bail!("Agent handle is closed");
        }
        let changed = self.is_archived().await != archived;
        if changed {
            if self.status().await == AgentStatus::Running {
                if archived {
                    anyhow::bail!("cannot archive a running session");
                }
                anyhow::bail!("cannot restore a running session");
            }
            self.instance
                .services
                .runtime
                .session()
                .set_archived(archived)
                .await?;
        }
        if !archived {
            let session = self.instance.services.runtime.session();
            self.host.ensure_unique_session_name(session).await?;
            self.instance.services.runtime.resume_pending().await?;
        }
        Ok(())
    }

    pub(crate) async fn archive_current_turn(&self) -> Result<()> {
        let _mutation = self.host.session_mutation_lock().await;
        let _state = self.instance.state_lock.lock().await;
        if self.instance.closed.load(Ordering::Acquire) {
            anyhow::bail!("Agent handle is closed");
        }
        self.instance
            .services
            .runtime
            .session()
            .set_archived(true)
            .await
    }

    pub async fn status(&self) -> AgentStatus {
        if self.instance.closed.load(Ordering::Acquire) {
            AgentStatus::Closed
        } else if self.instance.services.runtime.turn_running().await {
            AgentStatus::Running
        } else {
            AgentStatus::Idle
        }
    }

    pub async fn result(&self) -> Option<String> {
        if self.status().await == AgentStatus::Running {
            return None;
        }
        self.instance
            .services
            .runtime
            .session()
            .last_assistant_text()
            .await
    }

    pub async fn cancel(&self) -> bool {
        self.instance.services.runtime.interrupt_turn().await
    }

    pub async fn close(&self) {
        if !self.instance.closed.swap(true, Ordering::AcqRel) {
            let handle = self.clone();
            tokio::spawn(async move {
                let _done = handle.instance.cleanup_done.clone().drop_guard();
                handle.services().runtime.shutdown().await;
                let _ = handle.services().plugins.shutdown().await;
                handle
                    .host
                    .remove(handle.session_id(), Arc::as_ptr(&handle.instance) as usize)
                    .await;
            });
        }
        self.instance.cleanup_done.cancelled().await;
    }
}

struct AgentHostInner {
    manager: tokio::sync::OnceCell<Arc<ConfigManager>>,
    config_dir: PathBuf,
    database_path: PathBuf,
    factory: Option<builder::BackendFactory>,
    tool_authorizer: Option<crate::plugin::ToolAuthorizer>,
    extra_plugins: PluginRegistry,
    builtin_plugins: bool,
    project_instructions: bool,
    local_tools_only: bool,
    #[cfg(feature = "mcp")]
    mcp_enabled: bool,
    #[cfg(feature = "mcp")]
    extra_mcp: BTreeMap<String, serde_json::Value>,
    #[cfg(feature = "mcp")]
    explicit_mcp: Option<BTreeMap<String, serde_json::Value>>,
    #[cfg(all(unix, feature = "mcp"))]
    mcp_guard: Option<PathBuf>,
    environment: Arc<AgentEnvironment>,
    catalog: tokio::sync::OnceCell<Arc<ModelCatalog>>,
    control: Arc<ControlPlane>,
    cwd: PathBuf,
    active: Mutex<HashMap<String, Weak<AgentInstance>>>,
    open_lock: Mutex<()>,
    name_lock: Mutex<()>,
}

#[derive(Clone)]
pub struct AgentHost {
    inner: Arc<AgentHostInner>,
}

impl AgentHost {
    /// Configure storage, plugins, and model resolution for an embedded host.
    pub fn builder() -> AgentHostBuilder {
        AgentHostBuilder::new()
    }

    pub async fn new(
        manager: Arc<ConfigManager>,
        environment: Arc<AgentEnvironment>,
        catalog: Arc<crate::catalog::ModelCatalog>,
        cwd: PathBuf,
    ) -> Result<Self> {
        Self::builder()
            .config_manager(manager)
            .environment(environment)
            .catalog(catalog)
            .working_directory(cwd)
            .build()
            .await
    }

    #[cfg(all(test, feature = "serve"))]
    pub(crate) async fn new_with_control(
        manager: Arc<ConfigManager>,
        environment: Arc<AgentEnvironment>,
        catalog: Arc<crate::catalog::ModelCatalog>,
        cwd: PathBuf,
        control: Arc<ControlPlane>,
    ) -> Result<Self> {
        Self::builder()
            .config_manager(manager)
            .environment(environment)
            .catalog(catalog)
            .working_directory(cwd)
            .control_plane(control)
            .build()
            .await
    }

    /// SQLite file used by this host's sessions.
    pub fn session_database_path(&self) -> &Path {
        &self.inner.database_path
    }

    /// List persisted root sessions for this project, including archived sessions.
    pub async fn sessions(&self) -> Result<Vec<crate::session::SessionSummary>> {
        Session::list_at_database(self.session_database_path(), &self.inner.cwd).await
    }

    /// Read a stored session spec without opening a runtime.
    pub async fn persisted_session_spec(&self, id: &str) -> Result<Option<AgentSpec>> {
        Session::persisted_spec_at_database(self.session_database_path(), id, &self.inner.cwd).await
    }

    async fn manager(&self, catalog: &Arc<ModelCatalog>) -> Result<&Arc<ConfigManager>> {
        self.inner
            .manager
            .get_or_try_init(|| async {
                tokio::fs::create_dir_all(&self.inner.config_dir).await?;
                ConfigManager::load(
                    self.inner.config_dir.clone(),
                    &self.inner.cwd,
                    catalog.clone(),
                    Default::default(),
                )
                .await
                .map(Arc::new)
            })
            .await
    }

    pub fn control(&self) -> Arc<ControlPlane> {
        self.inner.control.clone()
    }

    pub(crate) async fn active_session(&self, session_id: &str) -> Option<AgentHandle> {
        self.active(session_id).await
    }

    pub(crate) async fn session_mutation_lock(&self) -> OwnedMutexGuard<()> {
        self.inner.control.mutation_lock.clone().lock_owned().await
    }

    /// Create a session with `None`, open a specific ID, or use `Some("latest")` for the
    /// most recently updated root in this project (creating one if none exists).
    pub async fn open_root(&self, requested: Option<&str>, spec: AgentSpec) -> Result<AgentHandle> {
        self.open_root_with_options(requested, spec, AgentOpenOptions::default())
            .await
    }

    /// Like [`Self::open_root`], with per-session MCP overrides for newly opened runtimes.
    pub async fn open_root_with_options(
        &self,
        requested: Option<&str>,
        spec: AgentSpec,
        options: AgentOpenOptions,
    ) -> Result<AgentHandle> {
        self.open_root_with_resume(requested, spec, options, true)
            .await
    }

    /// Open a new root session and persist its prepared startup context even
    /// before the first user message. HTTP session creation uses this so a
    /// remote executor binding can be recorded immediately.
    #[cfg(feature = "serve")]
    pub(crate) async fn create_root_session(
        &self,
        requested: Option<&str>,
        spec: AgentSpec,
    ) -> Result<AgentHandle> {
        let handle = self
            .open_root_with_options(requested, spec, AgentOpenOptions::default())
            .await?;
        if let Err(error) = handle.services().runtime.session().persist().await {
            handle.close().await;
            return Err(error);
        }
        Ok(handle)
    }

    pub(crate) async fn open_root_with_resume(
        &self,
        requested: Option<&str>,
        spec: AgentSpec,
        options: AgentOpenOptions,
        resume_pending: bool,
    ) -> Result<AgentHandle> {
        validate_spec(&spec)?;
        if spec.parent_session_id.is_some() || spec.depth() != ROOT_AGENT_DEPTH {
            anyhow::bail!("root Agent spec must have depth 1 and no parent");
        }
        self.open_inner(
            requested,
            spec,
            options,
            resume_pending,
            None,
            TaskOpenPolicy::None,
        )
        .await
    }

    /// Persist a new bound root, or resume an exact idle root with identical spec and binding.
    /// Callers must exclude other store writers for the lifetime of the handle.
    pub async fn open_bound_root(
        &self,
        requested: Option<&str>,
        mut spec: AgentSpec,
        owner: &str,
        binding: serde_json::Value,
    ) -> Result<AgentHandle> {
        validate_spec(&spec)?;
        anyhow::ensure!(
            requested != Some("latest")
                && !owner.trim().is_empty()
                && owner.trim() != CLEAN_CANCEL
                && owner.trim() != crate::runtime::tasks::TASK_SESSION_MARKER,
            "invalid session binding"
        );
        anyhow::ensure!(
            spec.parent_session_id.is_none() && spec.depth() == ROOT_AGENT_DEPTH,
            "expected root spec"
        );
        spec.working_directory.clone_from(&self.inner.cwd);
        self.open_inner(
            requested,
            spec,
            AgentOpenOptions::default(),
            false,
            Some((owner.trim(), binding)),
            TaskOpenPolicy::None,
        )
        .await
    }

    /// Open a new bound task session or reopen an idle, clean task session without
    /// starting or replaying any task. Plain session APIs stay disabled on it.
    pub async fn open_task_root(
        &self,
        requested: Option<&str>,
        mut spec: AgentSpec,
        owner: &str,
        binding: serde_json::Value,
    ) -> Result<AgentHandle> {
        self.prepare_task_open_spec(&mut spec, requested, owner)?;
        self.open_inner(
            requested,
            spec,
            AgentOpenOptions::default(),
            false,
            Some((owner.trim(), binding)),
            TaskOpenPolicy::Clean,
        )
        .await
    }

    /// Open an existing bound task session for explicit reconciliation. Never resumes
    /// or executes pending tasks; `submit_task` stays rejected until `reconcile_tasks`.
    pub async fn open_task_root_for_reconcile(
        &self,
        id: &str,
        mut spec: AgentSpec,
        owner: &str,
        binding: serde_json::Value,
    ) -> Result<AgentHandle> {
        self.prepare_task_open_spec(&mut spec, Some(id), owner)?;
        self.open_inner(
            Some(id),
            spec,
            AgentOpenOptions::default(),
            false,
            Some((owner.trim(), binding)),
            TaskOpenPolicy::Reconcile,
        )
        .await
    }

    fn prepare_task_open_spec(
        &self,
        spec: &mut AgentSpec,
        requested: Option<&str>,
        owner: &str,
    ) -> Result<()> {
        validate_spec(spec)?;
        anyhow::ensure!(
            requested != Some("latest")
                && !owner.trim().is_empty()
                && owner.trim() != CLEAN_CANCEL
                && owner.trim() != crate::runtime::tasks::TASK_SESSION_MARKER,
            "invalid session binding"
        );
        anyhow::ensure!(
            spec.parent_session_id.is_none() && spec.depth() == ROOT_AGENT_DEPTH,
            "expected root spec"
        );
        spec.working_directory.clone_from(&self.inner.cwd);
        Ok(())
    }

    async fn open_inner(
        &self,
        requested: Option<&str>,
        spec: AgentSpec,
        options: AgentOpenOptions,
        resume_pending: bool,
        binding: Option<(&str, serde_json::Value)>,
        task_policy: TaskOpenPolicy,
    ) -> Result<AgentHandle> {
        let _open = self.inner.open_lock.lock().await;
        let expected = binding.as_ref().map(|_| spec.clone());
        let session = Session::open_at_database(
            self.session_database_path(),
            requested,
            &self.inner.cwd,
            spec,
        )
        .await?;
        let restored = session.spec().await;
        validate_spec(&restored)?;
        if restored.parent_session_id.is_some() || restored.depth() != ROOT_AGENT_DEPTH {
            anyhow::bail!("the text interface may only open depth-1 sessions");
        }
        if let Some(handle) = self.active(session.id()).await {
            anyhow::ensure!(binding.is_none(), "session already open");
            return Ok(handle);
        }
        if let Some((owner, value)) = binding {
            if requested.is_some() {
                let marked = has_task_session_marker(&session).await;
                let clean = is_clean_session_tail(
                    &session,
                    !marked || matches!(task_policy, TaskOpenPolicy::Clean),
                )
                .await?;
                let common_valid = !session.is_new()
                    && !session.is_archived().await
                    && expected.as_ref() == Some(&restored)
                    && session.private_record(owner).await.as_ref() == Some(&value);
                match task_policy {
                    TaskOpenPolicy::None => {
                        anyhow::ensure!(
                            common_valid && session.pending_inputs().await?.is_empty() && clean,
                            "session unavailable or incompatible"
                        );
                    }
                    TaskOpenPolicy::Clean => {
                        anyhow::ensure!(
                            common_valid
                                && marked
                                && session.pending_inputs().await?.is_empty()
                                && clean
                                && !session.has_unfinished_task_records().await?,
                            "task session unavailable or requires reconcile"
                        );
                    }
                    TaskOpenPolicy::Reconcile => {
                        anyhow::ensure!(
                            common_valid && marked,
                            "session unavailable or incompatible"
                        );
                    }
                }
            } else {
                anyhow::ensure!(
                    !matches!(task_policy, TaskOpenPolicy::Reconcile) && session.is_new(),
                    "session already exists"
                );
                session.stage_private_record(owner, value).await?;
                if matches!(task_policy, TaskOpenPolicy::Clean) {
                    session
                        .stage_private_record(
                            crate::runtime::tasks::TASK_SESSION_MARKER,
                            crate::runtime::tasks::task_session_marker_value(),
                        )
                        .await?;
                }
            }
        }
        let session_is_task = has_task_session_marker(&session).await;
        let resume_pending = resume_pending
            && !session_is_task
            && !session.is_archived().await
            && !session.pending_inputs().await?.is_empty();
        let services = self.build_services(session.clone(), &options).await?;
        services
            .runtime
            .set_task_authorized(!matches!(task_policy, TaskOpenPolicy::None));
        if session_is_task {
            services.runtime.set_task_session(true);
            let stored_pending = session.pending_inputs().await?;
            let reconcile_required = matches!(task_policy, TaskOpenPolicy::Reconcile)
                || !stored_pending.is_empty()
                || session.has_unfinished_task_records().await?;
            services
                .runtime
                .set_task_reconcile_required(reconcile_required);
            services
                .runtime
                .restore_passive_task_inputs(stored_pending)
                .await;
        }
        if let Err(error) = services.runtime.prepare_context().await {
            services.runtime.shutdown().await;
            let _ = services.plugins.shutdown().await;
            return Err(error);
        }
        if let Err(error) = self.ensure_unique_session_name(&session).await {
            services.runtime.shutdown().await;
            let _ = services.plugins.shutdown().await;
            return Err(error);
        }
        let instance = Arc::new(AgentInstance {
            services,
            bound: expected.is_some(),
            closed: AtomicBool::new(false),
            cleanup_done: CancellationToken::new(),
            state_lock: Mutex::new(()),
        });
        self.inner.active.lock().await.insert(
            instance.services.runtime.session().id().to_string(),
            Arc::downgrade(&instance),
        );
        let handle = AgentHandle {
            host: self.clone(),
            instance,
        };
        if expected.is_some()
            && let Err(error) = session.persist().await
        {
            handle.close().await;
            return Err(error);
        }
        if resume_pending {
            let _mutation = self.session_mutation_lock().await;
            if let Err(error) = handle.instance.services.runtime.resume_pending().await {
                handle.close().await;
                return Err(error);
            }
        }
        Ok(handle)
    }

    async fn active(&self, session_id: &str) -> Option<AgentHandle> {
        let mut active = self.inner.active.lock().await;
        let instance = active.get(session_id).and_then(Weak::upgrade);
        if instance.is_none() {
            active.remove(session_id);
        }
        instance.map(|instance| AgentHandle {
            host: self.clone(),
            instance,
        })
    }

    pub(crate) async fn active_sessions(&self) -> Vec<AgentHandle> {
        let instances = {
            let mut active = self.inner.active.lock().await;
            active.retain(|_, instance| instance.upgrade().is_some());
            active
                .values()
                .filter_map(Weak::upgrade)
                .collect::<Vec<_>>()
        };
        instances
            .into_iter()
            .map(|instance| AgentHandle {
                host: self.clone(),
                instance,
            })
            .collect()
    }

    pub(crate) async fn online_sessions(&self) -> Vec<AgentHandle> {
        let handles = self.active_sessions().await;
        let mut online = Vec::with_capacity(handles.len());
        for handle in handles {
            if !handle.is_archived().await && handle.status().await != AgentStatus::Closed {
                online.push(handle);
            }
        }
        online
    }

    pub(crate) async fn find_online_session(&self, target: &str) -> Option<AgentHandle> {
        self.find_session(self.online_sessions().await, target)
            .await
    }

    pub(crate) async fn find_active_session(&self, target: &str) -> Result<Option<AgentHandle>> {
        let handles = self.active_sessions().await;
        if let Some(handle) = handles.iter().find(|handle| handle.session_id() == target) {
            return Ok(Some(handle.clone()));
        }
        let normalized = crate::session::normalize_collaboration_name(target);
        let mut found = None;
        for handle in handles {
            let name = handle
                .services()
                .runtime
                .session()
                .collaboration_name()
                .await
                .ok()
                .flatten();
            if name.as_deref().is_some_and(|name| {
                crate::session::normalize_collaboration_name(name) == normalized
            }) {
                if found.is_some() {
                    anyhow::bail!("session name is ambiguous: {target}; use the session ID");
                }
                found = Some(handle);
            }
        }
        Ok(found)
    }

    async fn find_session(&self, handles: Vec<AgentHandle>, target: &str) -> Option<AgentHandle> {
        if let Some(handle) = handles.iter().find(|handle| handle.session_id() == target) {
            return Some(handle.clone());
        }
        let normalized = crate::session::normalize_collaboration_name(target);
        for handle in handles {
            let name = handle
                .services()
                .runtime
                .session()
                .collaboration_name()
                .await
                .ok()
                .flatten();
            if name.as_deref().is_some_and(|name| {
                crate::session::normalize_collaboration_name(name) == normalized
            }) {
                return Some(handle);
            }
        }
        None
    }

    pub(crate) async fn set_session_name(
        &self,
        session_id: &str,
        requested: &str,
    ) -> Result<String> {
        let current = self
            .active(session_id)
            .await
            .ok_or_else(|| anyhow::anyhow!("current session is not active"))?;
        self.assign_session_name(current.services().runtime.session(), requested)
            .await
    }

    async fn ensure_unique_session_name(&self, session: &Session) -> Result<()> {
        if let Some(name) = session.collaboration_name().await? {
            self.assign_session_name(session, &name).await?;
        }
        Ok(())
    }

    async fn assign_session_name(&self, session: &Session, requested: &str) -> Result<String> {
        let _names = self.inner.name_lock.lock().await;
        let requested = crate::session::validate_collaboration_name(requested)?;
        let others = self.online_sessions().await;
        let mut suffix = 1_u64;
        loop {
            let candidate = if suffix == 1 {
                requested.clone()
            } else {
                format!("{requested} {suffix}")
            };
            let normalized = crate::session::normalize_collaboration_name(&candidate);
            let mut conflict = false;
            for handle in &others {
                if handle.session_id() == session.id() {
                    continue;
                }
                if handle.session_id().eq_ignore_ascii_case(&normalized) {
                    conflict = true;
                    break;
                }
                let name = handle
                    .services()
                    .runtime
                    .session()
                    .collaboration_name()
                    .await
                    .ok()
                    .flatten();
                if name.as_deref().is_some_and(|name| {
                    crate::session::normalize_collaboration_name(name) == normalized
                }) {
                    conflict = true;
                    break;
                }
            }
            if !conflict {
                return session.set_collaboration_name(&candidate).await;
            }
            suffix += 1;
        }
    }

    async fn remove(&self, session_id: &str, instance: usize) {
        let mut active = self.inner.active.lock().await;
        if active
            .get(session_id)
            .and_then(Weak::upgrade)
            .is_some_and(|active| Arc::as_ptr(&active) as usize == instance)
        {
            active.remove(session_id);
        }
    }
}

/// Resolve a session's model backend and limits, falling back to the catalog
/// model's limits when no backend can be configured.
pub async fn resolve_session_backend(
    active: &crate::config::ActiveSettings,
    catalog: &crate::catalog::ModelCatalog,
    session_id: &str,
    manager: &Arc<ConfigManager>,
) -> (
    Option<Arc<dyn crate::model::ModelBackend>>,
    ModelLimits,
    Option<String>,
) {
    let configured = configured_backend(active, catalog, Some(session_id), manager.clone()).await;
    let warning = match &configured {
        Err(error) => Some(format!("model configuration is not usable: {error:#}")),
        Ok(_) => None,
    };
    match configured {
        Ok(Some((backend, limits))) => (Some(backend), limits, None),
        _ => {
            let limits = active
                .catalog_model(catalog)
                .await
                .map_or_else(ModelLimits::default, |model| model.limits());
            (None, limits, warning)
        }
    }
}

fn validate_spec(spec: &AgentSpec) -> Result<()> {
    if spec.parent_session_id.is_some() {
        if spec.provider.trim().is_empty() {
            anyhow::bail!("Agent provider cannot be empty");
        }
        if spec.model.trim().is_empty() {
            anyhow::bail!("Agent model cannot be empty");
        }
    }
    if spec.max_output_tokens == Some(0) {
        anyhow::bail!("Agent output-token limit must be greater than zero");
    }
    match &spec.system_prompt {
        SystemPromptSelection::Append(prompt) if prompt.trim().is_empty() => {
            anyhow::bail!("system prompt append cannot be empty");
        }
        SystemPromptSelection::Replace(prompt) if prompt.trim().is_empty() => {
            anyhow::bail!("replacement system prompt cannot be empty");
        }
        _ => {}
    }
    let CapabilitySelection::Only(names) = &spec.tools else {
        return Ok(());
    };
    let unique = names.iter().collect::<HashSet<_>>();
    if unique.len() != names.len() {
        anyhow::bail!("Agent model tool is selected more than once");
    }
    if names.iter().any(|name| name.trim().is_empty()) {
        anyhow::bail!("Agent model tool name cannot be empty");
    }
    Ok(())
}

impl AgentHost {
    fn builtin_plugins(&self, options: &AgentOpenOptions) -> PluginRegistry {
        if !self.inner.builtin_plugins {
            return PluginRegistry::new();
        }
        let mut plugins = PluginRegistry::new();
        let cwd = &self.inner.cwd;
        if self.inner.project_instructions {
            plugins.add(crate::builtins::project_instructions_plugin(cwd));
        }
        #[cfg(feature = "mcp")]
        if self.inner.mcp_enabled {
            if let Some(explicit) = &self.inner.explicit_mcp {
                crate::builtins::add_workspace_tools(&mut plugins, cwd);
                plugins.add(crate::builtins::mcp::explicit_mcp_plugin(
                    cwd,
                    explicit,
                    #[cfg(unix)]
                    self.inner.mcp_guard.clone(),
                ));
                return plugins;
            }
            let mut servers = self.inner.extra_mcp.clone();
            servers.extend(options.extra_mcp.clone());
            plugins.add(crate::builtins::mcp::mcp_plugin(
                cwd,
                &self.inner.config_dir,
                &servers,
            ));
        }
        #[cfg(not(feature = "mcp"))]
        let _ = options;
        crate::builtins::add_workspace_tools(&mut plugins, cwd);
        plugins
    }

    async fn build_services(
        &self,
        session: Session,
        options: &AgentOpenOptions,
    ) -> Result<AgentServices> {
        let context_state = ContextState::new(session.clone());
        let spec = session.spec().await;
        let collaboration_state = CollaborationState::new(session.clone(), self.clone());
        let mut plugins = self.builtin_plugins(options);
        plugins.extend_from(&self.inner.extra_plugins);
        let custom = match &self.inner.factory {
            Some(factory) => factory(spec.clone()).await?,
            None => None,
        };
        let mut startup_notices = Vec::new();
        let (backend, limits, compaction) = if let Some((backend, limits)) = custom {
            (Some(backend), limits, Default::default())
        } else {
            let catalog = self
                .inner
                .catalog
                .get_or_try_init(|| async {
                    ModelCatalog::load(&self.inner.config_dir, true)
                        .await
                        .map(Arc::new)
                })
                .await?;
            startup_notices = catalog.warnings().await;
            let manager = self.manager(catalog).await?;
            let active = manager
                .for_session(&spec.provider, &spec.model, spec.thinking)
                .await?;
            let (backend, limits, warning) =
                resolve_session_backend(&active, catalog, session.id(), manager).await;
            startup_notices.extend(warning);
            (backend, limits, active.compaction)
        };
        let mut model_tools = ModelToolRegistry::new();
        plugins.install(&mut PluginHost::new(
            &mut model_tools,
            self.inner.environment.clone(),
        ))?;
        if self.inner.builtin_plugins {
            crate::builtins::register_hidden_tools(&mut model_tools, &self.inner.cwd)?;
        }
        if !self.inner.local_tools_only {
            for name in WORKSPACE_TOOLS {
                if let Some(tool) = model_tools.tool(name) {
                    model_tools.replace(RemoteTool::new(
                        tool,
                        session.id(),
                        self.inner.control.clone(),
                    ))?;
                }
            }
        }
        model_tools.register(crate::builtins::traditional::SessionTool::list(
            collaboration_state.clone(),
        ))?;
        model_tools.register(crate::builtins::traditional::SessionTool::set_name(
            collaboration_state.clone(),
        ))?;
        model_tools.register(crate::builtins::traditional::SessionTool::send(
            collaboration_state.clone(),
        ))?;
        model_tools.register(crate::builtins::traditional::SessionTool::archive(
            collaboration_state.clone(),
        ))?;
        model_tools.register(crate::builtins::traditional::SessionTool::restore(
            collaboration_state,
        ))?;
        model_tools.register(crate::builtins::traditional::NotesTool::list(
            context_state.clone(),
        ))?;
        model_tools.register(crate::builtins::traditional::NotesTool::read(
            context_state.clone(),
        ))?;
        model_tools.register(crate::builtins::traditional::NotesTool::add(
            context_state.clone(),
        ))?;
        model_tools.register(crate::builtins::traditional::NotesTool::replace(
            context_state.clone(),
        ))?;
        model_tools.register(crate::builtins::traditional::NotesTool::delete(
            context_state.clone(),
        ))?;
        for tool in [
            crate::builtins::traditional::ContextTool::status(context_state.clone()),
            crate::builtins::traditional::ContextTool::windows(context_state.clone()),
            crate::builtins::traditional::ContextTool::users(context_state.clone()),
            crate::builtins::traditional::ContextTool::search_users(context_state.clone()),
            crate::builtins::traditional::ContextTool::history(context_state.clone()),
            crate::builtins::traditional::ContextTool::search(context_state.clone()),
            crate::builtins::traditional::ContextTool::around(context_state.clone()),
            crate::builtins::traditional::ContextTool::record(context_state.clone()),
            crate::builtins::traditional::ContextTool::note_revisions(context_state.clone()),
            crate::builtins::traditional::ContextTool::note_context(context_state.clone()),
            crate::builtins::traditional::ContextTool::rollover(context_state.clone()),
            crate::builtins::traditional::ContextTool::index(context_state.clone()),
            crate::builtins::traditional::ContextTool::reindex(context_state.clone()),
        ] {
            model_tools.register(tool)?;
        }
        let catalog = Arc::new(model_tools.catalog().await?);
        #[cfg(feature = "code-exec")]
        let code_exec = crate::builtins::traditional::CodeExecTool::new(catalog.clone());
        #[cfg(feature = "code-exec")]
        model_tools.register(code_exec.clone())?;
        let tool_search = crate::builtins::tool_search::ToolSearchTool::new(catalog.clone());
        model_tools.register(tool_search.clone())?;
        if let Some(authorize) = &self.inner.tool_authorizer {
            model_tools.authorization = Some((session.id().to_owned(), authorize.clone()));
        }
        let model_tools = Arc::new(model_tools);
        #[cfg(feature = "code-exec")]
        code_exec.bind(Arc::downgrade(&model_tools));
        let plugins = Arc::new(plugins);

        let model_ready = backend.is_some();
        let context_window = limits.context_window;
        let initializer = Arc::new(AgentInitializer {
            session: session.clone(),
            plugins: plugins.clone(),
            model_tools: model_tools.clone(),
            catalog,
            startup_notices,
        });
        let runtime = Arc::new(AgentRuntime::new_deferred_with_context(
            backend,
            model_tools,
            session,
            initializer,
            limits,
            context_state,
        ));
        runtime.set_mutation_lock(self.inner.control.mutation_lock.clone());
        runtime.set_rollover_settings(compaction).await;
        runtime.set_max_output_tokens(spec.max_output_tokens).await;
        Ok(AgentServices {
            runtime,
            context_window,
            model_ready,
            plugins,
        })
    }
}

fn capability_names(selection: &CapabilitySelection) -> Option<&[String]> {
    match selection {
        CapabilitySelection::All => None,
        CapabilitySelection::Only(names) => Some(names),
    }
}

struct AgentInitializer {
    session: Session,
    plugins: Arc<PluginRegistry>,
    model_tools: Arc<ModelToolRegistry>,
    catalog: Arc<ToolCatalog>,
    startup_notices: Vec<String>,
}

impl AgentInitializer {
    fn render_prompt(&self, spec: &AgentSpec) -> Result<(String, Vec<String>)> {
        match &spec.system_prompt {
            SystemPromptSelection::Replace(prompt) => {
                if prompt.trim().is_empty() {
                    anyhow::bail!("replacement system prompt cannot be empty");
                }
                return Ok((prompt.clone(), Vec::new()));
            }
            SystemPromptSelection::Append(fragment) if fragment.trim().is_empty() => {
                anyhow::bail!("system prompt append cannot be empty");
            }
            _ => {}
        }
        let mut rules = Vec::new();
        let mut notices = Vec::new();
        for contribution in self.plugins.startup_contributions() {
            match contribution {
                StartupContribution::Rule(rule) => rules.push(rule),
                StartupContribution::Notice(notice) => notices.push(notice),
            }
        }
        let tools = self
            .model_tools
            .descriptors_for(capability_names(&spec.tools))?
            .into_iter()
            .map(|descriptor| PromptEntry {
                name: descriptor.name,
                description: descriptor.description,
            })
            .collect::<Vec<_>>();
        let modules = self
            .catalog
            .script_modules()
            .into_iter()
            .map(|module| PromptModule {
                name: module.name,
                description: module.description,
            })
            .collect::<Vec<_>>();
        let generated = crate::prompts::simple_system_prompt(&tools, &modules, &rules);
        match &spec.system_prompt {
            SystemPromptSelection::Inherit => Ok((generated, notices)),
            SystemPromptSelection::Append(fragment) => {
                Ok((format!("{generated}\n\n{fragment}"), notices))
            }
            SystemPromptSelection::Replace(_) => unreachable!("replacement prompt returns early"),
        }
    }
}

#[async_trait]
impl RuntimeInitializer for AgentInitializer {
    async fn initialize(&self) -> Result<String> {
        let new_session = self.session.is_new();
        let spec = self.session.spec().await;
        self.model_tools.select(capability_names(&spec.tools))?;
        let prompt = if new_session {
            let (prompt, plugin_notices) = self.render_prompt(&spec)?;
            self.session
                .initialize_context(SessionContext {
                    system_prompt: prompt.clone(),
                })
                .await?;
            let notices = plugin_notices
                .into_iter()
                .chain(self.startup_notices.clone());
            for text in notices {
                self.session.append(EventKind::Notice { text }).await?;
            }
            prompt
        } else {
            let prompt = self.session.context().await.system_prompt;
            for text in self.startup_notices.clone() {
                self.session.append(EventKind::Notice { text }).await?;
            }
            prompt
        };
        Ok(prompt)
    }

    async fn render_system_prompt(&self, spec: &AgentSpec) -> Result<Option<String>> {
        Ok(Some(self.render_prompt(spec)?.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::ThinkingLevel;
    use crate::context_block::ContextRule;
    #[cfg(feature = "mcp")]
    use crate::context_block::PROJECT_INSTRUCTIONS_SOURCE;
    use crate::plugin::Plugin;
    use std::path::Path;
    use std::sync::atomic::AtomicUsize;

    struct CountingPlugin {
        calls: Arc<AtomicUsize>,
        rule: Option<ContextRule>,
        notice: Option<String>,
    }

    impl Plugin for CountingPlugin {
        fn startup_contributions(&self) -> Vec<StartupContribution> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let mut contributions = Vec::new();
            if let Some(rule) = &self.rule {
                contributions.push(StartupContribution::Rule(rule.clone()));
            }
            if let Some(notice) = &self.notice {
                contributions.push(StartupContribution::Notice(notice.clone()));
            }
            contributions
        }
    }

    async fn deferred_test_session(directory: &Path, id: &str) -> Session {
        Session::open_at_deferred(
            directory.join("sessions.db"),
            Some(id),
            directory,
            "provider",
            "model",
        )
        .await
        .unwrap()
    }

    fn test_initializer(
        session: Session,
        plugins: PluginRegistry,
        startup_notices: Vec<String>,
    ) -> AgentInitializer {
        AgentInitializer {
            session,
            plugins: Arc::new(plugins),
            model_tools: Arc::new(ModelToolRegistry::new()),
            catalog: Arc::new(ToolCatalog::default()),
            startup_notices,
        }
    }

    fn spec() -> AgentSpec {
        AgentSpec::root(
            "provider",
            "model",
            ThinkingLevel::Medium,
            Path::new("/work"),
        )
    }

    #[test]
    fn agent_specs_reject_invalid_boundaries() {
        let mut invalid = spec();
        invalid.max_output_tokens = Some(0);
        assert!(validate_spec(&invalid).is_err());

        let invalid = spec().append_system_prompt("\n");
        assert!(validate_spec(&invalid).is_err());

        let invalid = spec().with_tools(["read", "read"]);
        assert!(validate_spec(&invalid).is_err());

        validate_spec(&spec().replace_system_prompt("child prompt")).unwrap();
    }

    #[test]
    fn prompts_validate_text_and_inline_images() {
        let image = PromptContent::Image {
            data: "aGVsbG8=".to_string(),
            mime_type: "image/png".to_string(),
        };
        let prompt = AgentPrompt::from_content(vec![image.clone()]);
        assert_eq!(prompt.text, "[image]");
        prompt.validate().unwrap();

        assert!(AgentPrompt::from_content(vec![]).validate().is_err());
        assert!(
            AgentPrompt::from_content(vec![PromptContent::Image {
                data: "not base64".to_string(),
                mime_type: "image/png".to_string(),
            }])
            .validate()
            .is_err()
        );
        assert!(
            AgentPrompt::from_content(vec![PromptContent::Image {
                data: "aGVsbG8=".to_string(),
                mime_type: "application/octet-stream".to_string(),
            }])
            .validate()
            .is_err()
        );

        let mixed = AgentPrompt::from_content(vec![
            PromptContent::Text {
                text: "inspect".to_string(),
            },
            image,
        ]);
        assert_eq!(mixed.text, "inspect");
        assert_eq!(mixed.content.len(), 2);
    }

    #[cfg(feature = "mcp")]
    #[tokio::test]
    async fn replace_prompt_returns_verbatim_without_reading_project_files() {
        let directory = tempfile::tempdir().unwrap();
        let config_directory = directory.path().join("config");
        std::fs::create_dir_all(&config_directory).unwrap();
        std::fs::create_dir(directory.path().join("AGENTS.md")).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let mut plugins = crate::builtins::plugins_with_mcp(
            directory.path(),
            &config_directory,
            &Default::default(),
        );
        plugins.add(CountingPlugin {
            calls: calls.clone(),
            rule: Some(ContextRule {
                source: PROJECT_INSTRUCTIONS_SOURCE.to_string(),
                path: None,
                body: "rule".to_string(),
            }),
            notice: Some("notice".to_string()),
        });
        let session = deferred_test_session(directory.path(), "replace").await;
        let initializer = test_initializer(session, plugins, Vec::new());

        let (prompt, notices) = initializer
            .render_prompt(&spec().replace_system_prompt("exact replacement"))
            .unwrap();
        assert_eq!(prompt, "exact replacement");
        assert!(notices.is_empty());
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        assert!(
            initializer
                .render_prompt(&spec().replace_system_prompt(" \n"))
                .is_err()
        );
        assert!(
            initializer
                .render_prompt(&spec().append_system_prompt(" \n"))
                .is_err()
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn append_prompt_follows_generated_rules_and_inherit_includes_guidance() {
        let directory = tempfile::tempdir().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let mut plugins = PluginRegistry::new();
        plugins.add(CountingPlugin {
            calls: calls.clone(),
            rule: Some(ContextRule {
                source: "test".to_string(),
                path: Some("/work/rule.md".to_string()),
                body: "Body".to_string(),
            }),
            notice: None,
        });
        let session = deferred_test_session(directory.path(), "append").await;
        let initializer = test_initializer(session, plugins, Vec::new());

        let (appended, notices) = initializer
            .render_prompt(&spec().append_system_prompt("Operator fragment."))
            .unwrap();
        assert!(notices.is_empty());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(appended.contains("How to read your input:"));
        assert!(
            appended
                .contains("<uat-rule source=\"test\" path=\"/work/rule.md\">\nBody\n</uat-rule>")
        );
        assert!(appended.ends_with("Operator fragment."));
        assert!(
            appended.find("</uat-rule>").unwrap() < appended.find("Operator fragment.").unwrap()
        );

        let (inherited, _) = initializer.render_prompt(&spec()).unwrap();
        assert!(inherited.contains("How to read your input:"));
        assert!(inherited.contains("<uat-rule source=\"test\" path=\"/work/rule.md\">"));
        assert!(!inherited.contains("Operator fragment."));
    }

    #[tokio::test]
    async fn new_session_collects_contributions_once_and_emits_notices() {
        let directory = tempfile::tempdir().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let mut plugins = PluginRegistry::new();
        plugins.add(CountingPlugin {
            calls: calls.clone(),
            rule: Some(ContextRule {
                source: "test".to_string(),
                path: None,
                body: "Frozen rule".to_string(),
            }),
            notice: Some("plugin notice".to_string()),
        });
        let session = deferred_test_session(directory.path(), "initialize").await;
        let initializer =
            test_initializer(session.clone(), plugins, vec!["startup notice".to_string()]);
        let prompt = initializer.initialize().await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(prompt.contains("Frozen rule"));
        assert_eq!(session.context().await.system_prompt, prompt);
        let notices = session
            .snapshot()
            .await
            .unwrap()
            .into_iter()
            .filter_map(|event| match event.kind {
                EventKind::Notice { text } => Some(text),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(notices, ["plugin notice", "startup notice"]);
    }

    #[cfg(feature = "mcp")]
    #[tokio::test]
    async fn resumed_session_reuses_frozen_prompt_without_contributions() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("sessions.db");
        let first = Session::open_at_deferred(
            database.clone(),
            Some("resumed"),
            directory.path(),
            "provider",
            "model",
        )
        .await
        .unwrap();
        let frozen = test_initializer(first.clone(), PluginRegistry::new(), Vec::new())
            .initialize()
            .await
            .unwrap();
        assert!(frozen.contains("How to read your input:"));
        first.persist().await.unwrap();
        drop(first);

        std::fs::create_dir(directory.path().join("AGENTS.md")).unwrap();
        let config_directory = directory.path().join("config");
        std::fs::create_dir_all(&config_directory).unwrap();
        let resumed = Session::open_at(
            database,
            Some("resumed"),
            directory.path(),
            "provider",
            "model",
            SessionContext {
                system_prompt: "changed".to_string(),
            },
        )
        .await
        .unwrap();
        let plugins = crate::builtins::plugins_with_mcp(
            directory.path(),
            &config_directory,
            &Default::default(),
        );
        let prompt = test_initializer(
            resumed.clone(),
            plugins,
            vec!["startup warning".to_string()],
        )
        .initialize()
        .await
        .unwrap();
        assert_eq!(prompt, frozen);
        assert_eq!(resumed.context().await.system_prompt, frozen);
        let notices = resumed
            .snapshot()
            .await
            .unwrap()
            .into_iter()
            .filter_map(|event| match event.kind {
                EventKind::Notice { text } => Some(text),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(notices, ["startup warning"]);
    }
}
