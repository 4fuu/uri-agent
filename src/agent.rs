//! Session hosts, model resolution, and the minimal simple-mode service graph.

use crate::builtins::collaboration::CollaborationState;
use crate::builtins::context::ContextState;
use crate::catalog::ModelLimits;
use crate::catalog::ThinkingLevel;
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
use anyhow::Result;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use tokio::sync::{Mutex, OwnedMutexGuard};

pub const ROOT_AGENT_DEPTH: u8 = 1;

#[derive(Clone, Debug, Default)]
pub struct AgentOpenOptions {
    pub extra_mcp: BTreeMap<String, serde_json::Value>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SubmitKind {
    Prompt,
    Steer,
}

/// One ordered prompt block accepted by the HTTP API and ACP.
///
/// The wire shape matches ACP content blocks: `text` blocks carry text and
/// `image` blocks carry base64 data plus a MIME type. Images are inline data;
/// callers that have a file or URL read or download it before composing the
/// prompt.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PromptContent {
    Text {
        text: String,
    },
    Image {
        data: String,
        #[serde(rename = "mimeType")]
        mime_type: String,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct AgentPrompt {
    /// Display text for pending queues, ACP notifications, and session events.
    /// It is `[image]` when the prompt contains only image blocks.
    pub text: String,
    /// Ordered content sent to the model.
    pub content: Vec<PromptContent>,
}

impl AgentPrompt {
    pub fn text(text: impl Into<String>) -> Self {
        let text = text.into();
        Self {
            content: vec![PromptContent::Text { text: text.clone() }],
            text,
        }
    }

    pub fn from_content(content: Vec<PromptContent>) -> Self {
        let text = content
            .iter()
            .filter_map(|part| match part {
                PromptContent::Text { text } => Some(text.as_str()),
                PromptContent::Image { .. } => None,
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        let text = if text.trim().is_empty()
            && content
                .iter()
                .any(|part| matches!(part, PromptContent::Image { .. }))
        {
            let images = content
                .iter()
                .filter(|part| matches!(part, PromptContent::Image { .. }))
                .count();
            if images == 1 {
                "[image]".to_string()
            } else {
                format!("[{images} images]")
            }
        } else {
            text
        };
        Self { text, content }
    }

    /// Validate the content that every frontend can send. The runtime repeats
    /// this check before converting to the model representation.
    pub fn validate(&self) -> Result<()> {
        if self.content.is_empty() {
            anyhow::bail!("message has no content");
        }
        let mut has_payload = false;
        for part in &self.content {
            match part {
                PromptContent::Text { text } => {
                    has_payload |= !text.trim().is_empty();
                }
                PromptContent::Image { data, mime_type } => {
                    let data = data.split_whitespace().collect::<String>();
                    if data.is_empty() {
                        anyhow::bail!("image data cannot be empty");
                    }
                    if crate::agent::image_media_type(mime_type).is_none() {
                        anyhow::bail!(
                            "unsupported image MIME type {mime_type:?}; use image/png, image/jpeg, image/gif, image/webp, image/heic, image/heif, or image/svg+xml"
                        );
                    }
                    let decoded = base64::Engine::decode(
                        &base64::engine::general_purpose::STANDARD,
                        data.as_bytes(),
                    )
                    .map_err(|error| anyhow::anyhow!("image data is not valid base64: {error}"))?;
                    if decoded.len() > MAX_PROMPT_IMAGE_BYTES {
                        anyhow::bail!(
                            "image is {} bytes; the maximum is {MAX_PROMPT_IMAGE_BYTES} bytes",
                            decoded.len()
                        );
                    }
                    has_payload = true;
                }
            }
        }
        if !has_payload {
            anyhow::bail!("message has no text or image content");
        }
        Ok(())
    }
}

const MAX_PROMPT_IMAGE_BYTES: usize = 20 * 1024 * 1024;

pub(crate) fn image_media_type(mime_type: &str) -> Option<rig::message::ImageMediaType> {
    use rig::message::MimeType as _;

    let mime_type = mime_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    rig::message::ImageMediaType::from_mime_type(&mime_type)
        .or_else(|| (mime_type == "image/jpg").then_some(rig::message::ImageMediaType::JPEG))
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "mode", content = "content", rename_all = "snake_case")]
pub enum SystemPromptSelection {
    #[default]
    Inherit,
    Append(String),
    Replace(String),
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "mode", content = "names", rename_all = "snake_case")]
pub enum CapabilitySelection {
    #[default]
    All,
    Only(Vec<String>),
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentSpec {
    pub provider: String,
    pub model: String,
    pub thinking: ThinkingLevel,
    pub working_directory: PathBuf,
    pub parent_session_id: Option<String>,
    pub system_prompt: SystemPromptSelection,
    pub tools: CapabilitySelection,
    pub max_output_tokens: Option<usize>,
    #[serde(default)]
    depth: u8,
}

impl AgentSpec {
    pub fn root(
        provider: impl Into<String>,
        model: impl Into<String>,
        thinking: ThinkingLevel,
        working_directory: impl Into<PathBuf>,
    ) -> Self {
        Self {
            provider: provider.into(),
            model: model.into(),
            thinking,
            working_directory: working_directory.into(),
            parent_session_id: None,
            system_prompt: SystemPromptSelection::Inherit,
            tools: CapabilitySelection::All,
            max_output_tokens: None,
            depth: ROOT_AGENT_DEPTH,
        }
    }

    pub fn new(
        provider: impl Into<String>,
        model: impl Into<String>,
        thinking: ThinkingLevel,
        working_directory: impl Into<PathBuf>,
        parent_session_id: impl Into<String>,
    ) -> Self {
        Self {
            provider: provider.into(),
            model: model.into(),
            thinking,
            working_directory: working_directory.into(),
            parent_session_id: Some(parent_session_id.into()),
            system_prompt: SystemPromptSelection::Inherit,
            tools: CapabilitySelection::All,
            max_output_tokens: None,
            depth: 0,
        }
    }

    #[cfg(test)]
    pub(crate) fn assign_depth(&mut self, depth: u8) {
        self.depth = depth;
    }

    pub fn append_system_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.system_prompt = SystemPromptSelection::Append(prompt.into());
        self
    }

    pub fn replace_system_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.system_prompt = SystemPromptSelection::Replace(prompt.into());
        self
    }

    pub fn with_tools(mut self, tools: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.tools = CapabilitySelection::Only(tools.into_iter().map(Into::into).collect());
        self
    }

    pub fn with_max_output_tokens(mut self, max_output_tokens: usize) -> Self {
        self.max_output_tokens = Some(max_output_tokens);
        self
    }

    pub fn depth(&self) -> u8 {
        self.depth
    }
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

struct AgentInstance {
    services: AgentServices,
    closed: AtomicBool,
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
        if self.instance.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        self.instance.services.runtime.shutdown().await;
        let _ = self.instance.services.plugins.shutdown().await;
        self.host
            .remove(self.session_id(), Arc::as_ptr(&self.instance) as usize)
            .await;
    }
}

struct AgentHostInner {
    manager: Arc<ConfigManager>,
    environment: Arc<AgentEnvironment>,
    catalog: Arc<crate::catalog::ModelCatalog>,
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
    pub async fn new(
        manager: Arc<ConfigManager>,
        environment: Arc<AgentEnvironment>,
        catalog: Arc<crate::catalog::ModelCatalog>,
        cwd: PathBuf,
    ) -> Result<Self> {
        let cwd = cwd.canonicalize()?;
        let control = Arc::new(ControlPlane::open(&cwd).await?);
        Self::with_control(manager, environment, catalog, cwd, control)
    }

    #[cfg(test)]
    pub(crate) async fn new_with_control(
        manager: Arc<ConfigManager>,
        environment: Arc<AgentEnvironment>,
        catalog: Arc<crate::catalog::ModelCatalog>,
        cwd: PathBuf,
        control: Arc<ControlPlane>,
    ) -> Result<Self> {
        let cwd = cwd.canonicalize()?;
        Self::with_control(manager, environment, catalog, cwd, control)
    }

    fn with_control(
        manager: Arc<ConfigManager>,
        environment: Arc<AgentEnvironment>,
        catalog: Arc<crate::catalog::ModelCatalog>,
        cwd: PathBuf,
        control: Arc<ControlPlane>,
    ) -> Result<Self> {
        Ok(Self {
            inner: Arc::new(AgentHostInner {
                manager,
                environment,
                catalog,
                control,
                cwd,
                active: Mutex::new(HashMap::new()),
                open_lock: Mutex::new(()),
                name_lock: Mutex::new(()),
            }),
        })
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

    #[doc(hidden)]
    pub async fn open_root(&self, requested: Option<&str>, spec: AgentSpec) -> Result<AgentHandle> {
        self.open_root_with_options(requested, spec, AgentOpenOptions::default())
            .await
    }

    #[doc(hidden)]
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
        self.open_inner(requested, spec, options, resume_pending)
            .await
    }

    async fn open_inner(
        &self,
        requested: Option<&str>,
        spec: AgentSpec,
        options: AgentOpenOptions,
        resume_pending: bool,
    ) -> Result<AgentHandle> {
        let _open = self.inner.open_lock.lock().await;
        let session = Session::open_deferred(requested, &self.inner.cwd, spec).await?;
        let restored = session.spec().await;
        validate_spec(&restored)?;
        if restored.parent_session_id.is_some() || restored.depth() != ROOT_AGENT_DEPTH {
            anyhow::bail!("the text interface may only open depth-1 sessions");
        }
        if let Some(handle) = self.active(session.id()).await {
            return Ok(handle);
        }
        let resume_pending = resume_pending
            && !session.is_archived().await
            && !session.pending_inputs().await?.is_empty();
        let services = self.build_services(session.clone(), &options).await?;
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
            closed: AtomicBool::new(false),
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
    async fn build_services(
        &self,
        session: Session,
        options: &AgentOpenOptions,
    ) -> Result<AgentServices> {
        let context_state = ContextState::new(session.clone());
        let spec = session.spec().await;
        let collaboration_state = CollaborationState::new(session.clone(), self.clone());
        let plugins = crate::builtins::plugins_with_mcp(
            &self.inner.cwd,
            self.inner.manager.directory(),
            &options.extra_mcp,
        );
        let active = self
            .inner
            .manager
            .for_session(&spec.provider, &spec.model, spec.thinking)
            .await?;
        let mut model_tools = ModelToolRegistry::new();
        plugins.install(&mut PluginHost::new(
            &mut model_tools,
            self.inner.environment.clone(),
        ))?;
        crate::builtins::register_hidden_tools(&mut model_tools, &self.inner.cwd)?;
        for name in WORKSPACE_TOOLS {
            if let Some(tool) = model_tools.tool(name) {
                model_tools.replace(RemoteTool::new(
                    tool,
                    session.id(),
                    self.inner.control.clone(),
                ))?;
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
        let code_exec = crate::builtins::traditional::CodeExecTool::new(catalog.clone());
        model_tools.register(code_exec.clone())?;
        let tool_search = crate::builtins::tool_search::ToolSearchTool::new(catalog.clone());
        model_tools.register(tool_search.clone())?;
        let model_tools = Arc::new(model_tools);
        code_exec.bind(Arc::downgrade(&model_tools));
        let plugins = Arc::new(plugins);

        let mut startup_notices = Vec::new();
        startup_notices.extend(self.inner.catalog.warnings().await);
        let (backend, limits, configuration_warning) = resolve_session_backend(
            &active,
            &self.inner.catalog,
            session.id(),
            &self.inner.manager,
        )
        .await;
        if let Some(warning) = configuration_warning {
            startup_notices.push(warning);
        }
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
        runtime.set_rollover_settings(active.compaction).await;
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
    use crate::context_block::{ContextRule, PROJECT_INSTRUCTIONS_SOURCE};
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
