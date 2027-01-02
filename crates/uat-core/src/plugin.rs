//! Model-tool registration and the linked-plugin boundary. A plugin declares
//! the tools it installs; `PluginRegistry::install` verifies the declaration
//! against the installed registry so a tool cannot appear or disappear
//! silently.

use crate::context_block::ContextRule;
use crate::environment::AgentEnvironment;
use crate::tool_download::BinaryDownloader;
use anyhow::{Result, anyhow, bail};
use async_trait::async_trait;
use rig::completion::ToolDefinition;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use tokio_util::sync::CancellationToken;

pub use crate::tool_download::{BinaryDownload, DownloadArchive};

tokio::task_local! {
    pub(crate) static TOOL_CANCEL: CancellationToken;
}

#[derive(Clone, Debug, PartialEq)]
pub struct ModelToolDescriptor {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

impl ModelToolDescriptor {
    pub fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: self.name.clone(),
            description: self.description.clone(),
            parameters: self.parameters.clone(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ModelToolImage {
    pub data: String,
    pub mime_type: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ModelToolOutput {
    output: String,
    images: Vec<ModelToolImage>,
    stop_turn: bool,
}

impl ModelToolOutput {
    pub fn new(output: String) -> Self {
        Self {
            output,
            images: Vec::new(),
            stop_turn: false,
        }
    }

    pub fn with_images(output: String, images: Vec<ModelToolImage>) -> Self {
        Self {
            output,
            images,
            stop_turn: false,
        }
    }

    pub fn stop_turn(mut self, stop_turn: bool) -> Self {
        self.stop_turn = stop_turn;
        self
    }

    pub fn stops_turn(&self) -> bool {
        self.stop_turn
    }

    pub fn text(&self) -> &str {
        &self.output
    }

    pub fn images(&self) -> &[ModelToolImage] {
        &self.images
    }

    pub fn into_parts(self) -> (String, Vec<ModelToolImage>) {
        (self.output, self.images)
    }

    pub fn into_text(self) -> String {
        self.output
    }
}

impl From<String> for ModelToolOutput {
    fn from(output: String) -> Self {
        Self::new(output)
    }
}

impl From<&str> for ModelToolOutput {
    fn from(output: &str) -> Self {
        Self::new(output.to_string())
    }
}

#[async_trait]
pub trait ModelTool: Send + Sync {
    fn descriptor(&self) -> ModelToolDescriptor;

    async fn execute(&self, arguments: &Value) -> Result<ModelToolOutput>;

    async fn execute_cancellable(
        &self,
        arguments: &Value,
        _cancel: &CancellationToken,
    ) -> Result<ModelToolOutput> {
        self.execute(arguments).await
    }
}

#[derive(Clone, Debug)]
pub enum ToolCatalogCall {
    Builtin {
        tool: String,
        call: String,
    },
    McpTool {
        server: String,
        tool: String,
        call: String,
    },
    McpOperation {
        call: String,
    },
    McpResource {
        server: String,
        operation: String,
        call: String,
    },
}

impl ToolCatalogCall {
    pub fn call(&self) -> &str {
        match self {
            Self::Builtin { call, .. }
            | Self::McpTool { call, .. }
            | Self::McpOperation { call }
            | Self::McpResource { call, .. } => call,
        }
    }
}

/// A model- or script-callable tool in the session catalog.
///
/// `name` is the catalog identifier indexed by `tool_search` and must be unique
/// across entries (for script-only entries it defaults to `module.member`, such
/// as `acme.shout`). `module` and `call` place the JavaScript wrapper.
#[derive(Clone, Debug)]
pub struct ToolCatalogEntry {
    pub name: String,
    pub description: String,
    pub parameters: Value,
    pub output_schema: Option<Value>,
    pub module: String,
    pub module_description: String,
    pub examples: Vec<String>,
    pub script_only: bool,
    pub call: ToolCatalogCall,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ToolCatalogModule {
    pub name: String,
    pub description: String,
}

#[derive(Clone, Debug, Default)]
pub struct ToolCatalog {
    pub entries: Vec<ToolCatalogEntry>,
}

impl ToolCatalog {
    pub fn new(mut entries: Vec<ToolCatalogEntry>) -> Self {
        entries.sort_by(|left, right| {
            left.name
                .cmp(&right.name)
                .then_with(|| right.script_only.cmp(&left.script_only))
        });
        entries.dedup_by(|left, right| left.name == right.name);
        Self { entries }
    }

    pub fn script_modules(&self) -> Vec<ToolCatalogModule> {
        let mut modules = BTreeMap::<String, String>::new();
        for entry in &self.entries {
            if entry.script_only {
                modules
                    .entry(entry.module.clone())
                    .or_insert_with(|| entry.module_description.clone());
            }
        }
        modules
            .into_iter()
            .map(|(name, description)| ToolCatalogModule { name, description })
            .collect()
    }
}

#[async_trait]
pub trait ToolCatalogSource: Send + Sync {
    async fn catalog_entries(&self) -> Result<Vec<ToolCatalogEntry>>;
}

/// One registered tool invocation, before execution or remote routing.
#[cfg(feature = "agent")]
#[derive(Clone, Debug, PartialEq)]
pub struct ToolAuthorization {
    pub session_id: String,
    pub name: String,
    pub arguments: Value,
}

#[cfg(feature = "agent")]
pub(crate) type ToolAuthorizer = Arc<
    dyn Fn(ToolAuthorization) -> futures_util::future::BoxFuture<'static, Result<bool>>
        + Send
        + Sync,
>;

#[derive(Default)]
pub struct ModelToolRegistry {
    tools: BTreeMap<String, Arc<dyn ModelTool>>,
    catalog_sources: Vec<Arc<dyn ToolCatalogSource>>,
    allowed: RwLock<Option<HashSet<String>>>,
    #[cfg(feature = "agent")]
    pub(crate) authorization: Option<(String, ToolAuthorizer)>,
}

impl ModelToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, tool: impl ModelTool + 'static) -> Result<()> {
        self.register_arc(Arc::new(tool))
    }

    pub(crate) fn register_arc(&mut self, tool: Arc<dyn ModelTool>) -> Result<()> {
        let descriptor = tool.descriptor();
        validate_model_tool_descriptor(&descriptor)?;
        if self.tools.contains_key(&descriptor.name) {
            bail!("model tool name is already registered: {}", descriptor.name);
        }
        self.tools.insert(descriptor.name, tool);
        Ok(())
    }

    pub fn tool(&self, name: &str) -> Option<Arc<dyn ModelTool>> {
        self.tools.get(name).cloned()
    }

    pub fn replace(&mut self, tool: impl ModelTool + 'static) -> Result<()> {
        let descriptor = tool.descriptor();
        validate_model_tool_descriptor(&descriptor)?;
        if !self.tools.contains_key(&descriptor.name) {
            bail!("cannot replace unknown model tool: {}", descriptor.name);
        }
        self.tools.insert(descriptor.name, Arc::new(tool));
        Ok(())
    }

    pub fn add_catalog_source(&mut self, source: Arc<dyn ToolCatalogSource>) {
        self.catalog_sources.push(source);
    }

    pub async fn catalog_entries(&self) -> Result<Vec<ToolCatalogEntry>> {
        let mut entries = self
            .tools
            .values()
            .filter(|tool| {
                !matches!(
                    tool.descriptor().name.as_str(),
                    "mcp" | "code_exec" | "tool_search" | "write_binary"
                )
            })
            .map(|tool| {
                let descriptor = tool.descriptor();
                builtin_catalog_entry(descriptor)
            })
            .collect::<Vec<_>>();
        for source in &self.catalog_sources {
            entries.extend(source.catalog_entries().await?);
        }
        entries.sort_by(|left, right| {
            left.name
                .cmp(&right.name)
                .then_with(|| right.script_only.cmp(&left.script_only))
        });
        entries.dedup_by(|left, right| left.name == right.name);
        Ok(entries)
    }

    pub async fn catalog(&self) -> Result<ToolCatalog> {
        Ok(ToolCatalog::new(self.catalog_entries().await?))
    }

    pub fn select(&self, names: Option<&[String]>) -> Result<()> {
        let selected = self.selection(names)?;
        *self
            .allowed
            .write()
            .expect("model tool selection lock poisoned") = selected;
        Ok(())
    }

    pub fn validate_selection(&self, names: &[String]) -> Result<()> {
        self.selection(Some(names)).map(|_| ())
    }

    fn selection(&self, names: Option<&[String]>) -> Result<Option<HashSet<String>>> {
        match names {
            None => Ok(None),
            Some(names) => {
                let selected = names.iter().cloned().collect::<HashSet<_>>();
                if selected.len() != names.len() {
                    bail!("Agent model tool is selected more than once");
                }
                if let Some(name) = selected.iter().find(|name| !self.tools.contains_key(*name)) {
                    bail!("unknown Agent model tool: {name}");
                }
                if let Some(name) = selected.iter().find(|name| script_only_builtin(name)) {
                    bail!("Agent model tool {name} is available only inside code_exec");
                }
                Ok(Some(selected))
            }
        }
    }

    fn all_descriptors(&self) -> Vec<ModelToolDescriptor> {
        self.tools
            .values()
            .map(|tool| tool.descriptor())
            .filter(|descriptor| !script_only_builtin(&descriptor.name))
            .collect::<Vec<_>>()
    }

    #[cfg(feature = "agent")]
    pub(crate) fn descriptors_for(
        &self,
        names: Option<&[String]>,
    ) -> Result<Vec<ModelToolDescriptor>> {
        let selected = names
            .map(|names| {
                let selected = names.iter().cloned().collect::<HashSet<_>>();
                if selected.len() != names.len() {
                    bail!("Agent model tool is selected more than once");
                }
                if let Some(name) = selected.iter().find(|name| !self.tools.contains_key(*name)) {
                    bail!("unknown Agent model tool: {name}");
                }
                if let Some(name) = selected.iter().find(|name| script_only_builtin(name)) {
                    bail!("Agent model tool {name} is available only inside code_exec");
                }
                Ok::<_, anyhow::Error>(selected)
            })
            .transpose()?;
        let mut descriptors = self.all_descriptors();
        if let Some(selected) = selected {
            descriptors.retain(|descriptor| selected.contains(&descriptor.name));
        }
        descriptors.sort_by(|left, right| left.name.cmp(&right.name));
        Ok(descriptors)
    }

    pub fn descriptors(&self) -> Vec<ModelToolDescriptor> {
        let mut descriptors = self.all_descriptors();
        let allowed = self
            .allowed
            .read()
            .expect("model tool selection lock poisoned");
        if let Some(allowed) = allowed.as_ref() {
            descriptors.retain(|descriptor| allowed.contains(&descriptor.name));
        }
        descriptors.sort_by(|left, right| left.name.cmp(&right.name));
        descriptors
    }

    pub fn definitions(&self) -> Vec<ToolDefinition> {
        self.descriptors()
            .into_iter()
            .map(|descriptor| descriptor.definition())
            .collect()
    }

    pub async fn dispatch(&self, name: &str, arguments: &Value) -> Result<ModelToolOutput> {
        if script_only_builtin(name) {
            bail!("model tool {name} is available only inside code_exec");
        }
        {
            let allowed = self
                .allowed
                .read()
                .expect("model tool selection lock poisoned");
            if let Some(selected) = allowed.as_ref()
                && !selected.contains(name)
            {
                bail!("unknown model tool: {name}");
            }
        }
        self.dispatch_with_cancel(name, arguments, &CancellationToken::new())
            .await
    }

    #[cfg(feature = "serve")]
    pub(crate) async fn dispatch_remote(
        &self,
        name: &str,
        arguments: &Value,
        cancel: &CancellationToken,
    ) -> Result<ModelToolOutput> {
        TOOL_CANCEL
            .scope(cancel.clone(), self.dispatch_internal(name, arguments))
            .await
    }

    pub async fn dispatch_with_cancel(
        &self,
        name: &str,
        arguments: &Value,
        cancel: &CancellationToken,
    ) -> Result<ModelToolOutput> {
        if script_only_builtin(name) {
            bail!("model tool {name} is available only inside code_exec");
        }
        {
            let allowed = self
                .allowed
                .read()
                .expect("model tool selection lock poisoned");
            if let Some(selected) = allowed.as_ref()
                && !selected.contains(name)
            {
                bail!("unknown model tool: {name}");
            }
        }
        TOOL_CANCEL
            .scope(cancel.clone(), self.dispatch_internal(name, arguments))
            .await
    }

    pub(crate) async fn dispatch_internal(
        &self,
        name: &str,
        arguments: &Value,
    ) -> Result<ModelToolOutput> {
        let tool = self
            .tools
            .get(name)
            .cloned()
            .ok_or_else(|| anyhow!("unknown model tool: {name}"))?;
        let cancel = TOOL_CANCEL
            .try_with(Clone::clone)
            .unwrap_or_else(|_| CancellationToken::new());
        #[cfg(feature = "agent")]
        if let Some((session_id, authorize)) = &self.authorization {
            let allowed = tokio::select! {
                biased;
                _ = cancel.cancelled() => bail!("tool authorization cancelled: {name}"),
                decision = async {
                    authorize(ToolAuthorization {
                        session_id: session_id.clone(),
                        name: name.to_owned(),
                        arguments: arguments.clone(),
                    }).await
                } => decision.map_err(|_| anyhow!("tool authorization failed: {name}"))?,
            };
            if cancel.is_cancelled() {
                bail!("tool authorization cancelled: {name}");
            }
            if !allowed {
                bail!("tool authorization denied: {name}");
            }
        }
        tool.execute_cancellable(arguments, &cancel).await
    }
}

fn script_only_builtin(name: &str) -> bool {
    name.starts_with("session_") || name.starts_with("context_") || name == "write_binary"
}

fn builtin_catalog_entry(descriptor: ModelToolDescriptor) -> ToolCatalogEntry {
    let script_module = match descriptor.name.as_str() {
        "session_list" => Some((
            "sessions",
            "list",
            vec!["sessions.list()".to_string()],
        )),
        "session_set_name" => Some((
            "sessions",
            "set_name",
            vec!["sessions.set_name({ name: \"Crane\" })".to_string()],
        )),
        "session_send" => Some((
            "sessions",
            "send",
            vec![
                "sessions.send({ target: \"Crane\", message: \"Review the parser.\", delivery: \"queue\" })"
                    .to_string(),
            ],
        )),
        "session_archive" => Some((
            "sessions",
            "archive",
            vec![
                "sessions.archive()".to_string(),
                "sessions.archive({ target: \"Crane\" })".to_string(),
            ],
        )),
        "session_restore" => Some((
            "sessions",
            "restore",
            vec!["sessions.restore({ target: \"Crane\" })".to_string()],
        )),
        "context_status" => Some(("context", "status", vec!["context.status()".to_string()])),
        "context_windows" => Some(("context", "windows", vec!["context.windows()".to_string()])),
        "context_users" => Some((
            "context",
            "users",
            vec!["context.users({ limit: 20 })".to_string()],
        )),
        "context_search_users" => Some((
            "context",
            "search_users",
            vec!["context.search_users({ query: \"deploy\" })".to_string()],
        )),
        "context_history" => Some((
            "context",
            "history",
            vec!["context.history({ window: 1, limit: 20 })".to_string()],
        )),
        "context_search" => Some((
            "context",
            "search",
            vec!["context.search({ query: \"rollover\", mode: \"hybrid\" })".to_string()],
        )),
        "context_around" => Some((
            "context",
            "around",
            vec!["context.around({ record_id: \"r42\", before: 10, after: 10 })".to_string()],
        )),
        "context_record" => Some((
            "context",
            "record",
            vec!["context.record({ record_id: \"r42\" })".to_string()],
        )),
        "context_note_revisions" => Some((
            "context",
            "note_revisions",
            vec!["context.note_revisions({ id: \"n001\" })".to_string()],
        )),
        "context_note_context" => Some((
            "context",
            "note_context",
            vec!["context.note_context({ id: \"n001\", revision: 2 })".to_string()],
        )),
        "context_rollover" => Some((
            "context",
            "rollover",
            vec!["context.rollover({ handoff: \"Continue the parser migration.\" })".to_string()],
        )),
        "context_index" => Some(("context", "index", vec!["context.index()".to_string()])),
        "context_reindex" => Some(("context", "reindex", vec!["context.reindex()".to_string()])),
        _ => None,
    };
    let (module, module_description, script_only, call, examples) = if let Some((
        module,
        member,
        examples,
    )) = script_module
    {
        let call = format!("{module}.{member}");
        let module_description = match module {
            "sessions" => "List, name, message, archive, and restore sessions in this process.",
            "context" => {
                "Inspect context usage, recover durable records and note anchors, search history, and request rollover."
            }
            _ => unreachable!("built-in script modules are explicit"),
        };
        (
            module.to_string(),
            module_description.to_string(),
            true,
            ToolCatalogCall::Builtin {
                tool: descriptor.name.clone(),
                call: call.clone(),
            },
            examples,
        )
    } else {
        (
            "tools".to_string(),
            String::new(),
            false,
            ToolCatalogCall::Builtin {
                tool: descriptor.name.clone(),
                call: descriptor.name.clone(),
            },
            Vec::new(),
        )
    };
    let output_schema = descriptor
        .name
        .starts_with("context_")
        .then(|| serde_json::json!({"type": "object"}));
    ToolCatalogEntry {
        name: call.call().to_string(),
        description: descriptor.description,
        parameters: descriptor.parameters,
        output_schema,
        module,
        module_description,
        examples,
        script_only,
        call,
    }
}

fn validate_model_tool_descriptor(descriptor: &ModelToolDescriptor) -> Result<()> {
    if descriptor.name.is_empty()
        || !descriptor
            .name
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || character == '_')
    {
        bail!(
            "model tool name must be a nonempty identifier: {}",
            descriptor.name
        );
    }
    if descriptor.description.trim().is_empty() {
        bail!("model tool {} has an empty description", descriptor.name);
    }
    let Some(schema) = descriptor.parameters.as_object() else {
        bail!("model tool {} schema must be an object", descriptor.name);
    };
    if schema.get("type").and_then(Value::as_str) != Some("object") {
        bail!(
            "model tool {} schema must have type object",
            descriptor.name
        );
    }
    if schema.get("additionalProperties").and_then(Value::as_bool) != Some(false) {
        bail!(
            "model tool {} schema must set additionalProperties false",
            descriptor.name
        );
    }
    let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
        bail!("model tool {} schema must have properties", descriptor.name);
    };
    let Some(required) = schema.get("required").and_then(Value::as_array) else {
        bail!(
            "model tool {} schema must have a required array",
            descriptor.name
        );
    };
    let mut names = HashSet::new();
    for value in required {
        let Some(name) = value.as_str() else {
            bail!(
                "model tool {} required entries must be strings",
                descriptor.name
            );
        };
        if !properties.contains_key(name) {
            bail!(
                "model tool {} requires undeclared property {name}",
                descriptor.name
            );
        }
        if !names.insert(name) {
            bail!(
                "model tool {} requires property {name} more than once",
                descriptor.name
            );
        }
    }
    Ok(())
}

#[derive(Clone)]
pub struct PluginEnvironment {
    environment: Arc<AgentEnvironment>,
}

impl PluginEnvironment {
    pub(crate) fn new(environment: Arc<AgentEnvironment>) -> Self {
        Self { environment }
    }

    pub async fn get(&self, name: &str) -> Result<Option<String>> {
        self.environment.get(name).await
    }

    pub async fn snapshot(&self) -> BTreeMap<String, String> {
        self.environment.snapshot().await
    }

    pub fn revision(&self) -> u64 {
        self.environment.revision()
    }

    pub async fn snapshot_with_revision(&self) -> (BTreeMap<String, String>, u64) {
        self.environment.snapshot_with_revision().await
    }
}

#[derive(Clone)]
pub struct PluginDownloads {
    downloader: BinaryDownloader,
}

impl PluginDownloads {
    fn new() -> Self {
        Self {
            downloader: BinaryDownloader::default(),
        }
    }

    pub async fn ensure(&self, spec: &BinaryDownload) -> Result<PathBuf> {
        self.downloader.ensure(spec).await
    }
}

pub struct PluginHost<'a> {
    pub model_tools: &'a mut ModelToolRegistry,
    environment: Arc<AgentEnvironment>,
    downloads: PluginDownloads,
}

impl<'a> PluginHost<'a> {
    pub fn new(model_tools: &'a mut ModelToolRegistry, environment: Arc<AgentEnvironment>) -> Self {
        Self {
            model_tools,
            environment,
            downloads: PluginDownloads::new(),
        }
    }

    pub fn environment(&self) -> Result<PluginEnvironment> {
        Ok(PluginEnvironment::new(self.environment.clone()))
    }

    pub fn downloads(&self) -> Result<PluginDownloads> {
        Ok(self.downloads.clone())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StartupContribution {
    Rule(ContextRule),
    Notice(String),
}

#[async_trait]
pub trait Plugin: Send + Sync {
    fn model_tool_descriptors(&self) -> Vec<ModelToolDescriptor> {
        Vec::new()
    }

    fn register(&self, _host: &mut PluginHost<'_>) -> Result<()> {
        Ok(())
    }

    fn startup_contributions(&self) -> Vec<StartupContribution> {
        Vec::new()
    }

    async fn shutdown(&self) -> Result<()> {
        Ok(())
    }
}

#[derive(Default)]
pub struct PluginRegistry {
    plugins: Vec<Arc<dyn Plugin>>,
}

impl PluginRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add(&mut self, plugin: impl Plugin + 'static) {
        self.add_arc(Arc::new(plugin));
    }

    /// Append an existing plugin without copying its state.
    pub fn add_arc(&mut self, plugin: Arc<dyn Plugin>) {
        self.plugins.push(plugin);
    }

    /// Share the other registry's plugins in their installation order.
    pub fn extend_from(&mut self, other: &PluginRegistry) {
        self.plugins.extend_from_slice(&other.plugins);
    }

    pub fn model_tool_descriptors(&self) -> Result<Vec<ModelToolDescriptor>> {
        let mut descriptors = Vec::new();
        let mut names = HashSet::new();
        for plugin in &self.plugins {
            for descriptor in plugin.model_tool_descriptors() {
                validate_model_tool_descriptor(&descriptor)?;
                if !names.insert(descriptor.name.clone()) {
                    bail!(
                        "plugin model tool name is declared more than once: {}",
                        descriptor.name
                    );
                }
                descriptors.push(descriptor);
            }
        }
        descriptors.sort_by(|left, right| left.name.cmp(&right.name));
        Ok(descriptors)
    }

    pub fn startup_contributions(&self) -> Vec<StartupContribution> {
        self.plugins
            .iter()
            .flat_map(|plugin| plugin.startup_contributions())
            .collect()
    }

    pub fn install(&self, host: &mut PluginHost<'_>) -> Result<()> {
        let expected_tools = self
            .model_tool_descriptors()?
            .into_iter()
            .map(|descriptor| (descriptor.name.clone(), descriptor))
            .collect::<BTreeMap<_, _>>();
        let before = host
            .model_tools
            .descriptors()
            .into_iter()
            .map(|descriptor| descriptor.name)
            .collect::<HashSet<_>>();
        if let Some(name) = expected_tools.keys().find(|name| before.contains(*name)) {
            bail!("plugin model tool name is already registered: {name}");
        }
        for plugin in &self.plugins {
            plugin.register(host)?;
        }
        let installed = host
            .model_tools
            .descriptors()
            .into_iter()
            .filter(|descriptor| !before.contains(&descriptor.name))
            .map(|descriptor| (descriptor.name.clone(), descriptor))
            .collect::<BTreeMap<_, _>>();
        if installed != expected_tools {
            bail!("plugin model tool declarations do not match installed model tools");
        }
        Ok(())
    }

    pub async fn shutdown(&self) -> Result<()> {
        let mut failure = None;
        for plugin in self.plugins.iter().rev() {
            #[cfg(feature = "agent")]
            let result = {
                use futures_util::FutureExt;
                std::panic::AssertUnwindSafe(async { plugin.shutdown().await })
                    .catch_unwind()
                    .await
                    .unwrap_or_else(|_| Err(anyhow!("plugin shutdown panicked")))
            };
            #[cfg(not(feature = "agent"))]
            let result = plugin.shutdown().await;
            if let Err(error) = result
                && failure.is_none()
            {
                failure = Some(error);
            }
        }
        match failure {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct Echo;

    #[async_trait]
    impl ModelTool for Echo {
        fn descriptor(&self) -> ModelToolDescriptor {
            ModelToolDescriptor {
                name: "echo".to_string(),
                description: "Echo text.".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {"text": {"type": "string"}},
                    "required": ["text"],
                    "additionalProperties": false
                }),
            }
        }

        async fn execute(&self, arguments: &Value) -> Result<ModelToolOutput> {
            Ok(format!("echo:{}", arguments["text"].as_str().unwrap_or_default()).into())
        }
    }

    struct ScriptOnly;

    #[async_trait]
    impl ModelTool for ScriptOnly {
        fn descriptor(&self) -> ModelToolDescriptor {
            ModelToolDescriptor {
                name: "context_status".to_string(),
                description: "Report context status.".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {},
                    "required": [],
                    "additionalProperties": false
                }),
            }
        }

        async fn execute(&self, _arguments: &Value) -> Result<ModelToolOutput> {
            Ok("{}".into())
        }
    }

    struct EchoPlugin;

    impl Plugin for EchoPlugin {
        fn model_tool_descriptors(&self) -> Vec<ModelToolDescriptor> {
            vec![Echo.descriptor()]
        }

        fn register(&self, host: &mut PluginHost<'_>) -> Result<()> {
            host.model_tools.register(Echo)
        }
    }

    #[tokio::test]
    async fn registry_selects_and_dispatches_only_installed_tools() {
        let mut plugins = PluginRegistry::new();
        plugins.add(EchoPlugin);
        let mut tools = ModelToolRegistry::new();
        let temp = tempfile::tempdir().unwrap();
        let environment = Arc::new(AgentEnvironment::load(temp.path()).await.unwrap());
        plugins
            .install(&mut PluginHost::new(&mut tools, environment))
            .unwrap();
        tools.select(Some(&["echo".to_string()])).unwrap();
        let output = tools
            .dispatch("echo", &json!({"text": "hi"}))
            .await
            .unwrap();
        assert_eq!(output.text(), "echo:hi");
        assert!(tools.dispatch("missing", &json!({})).await.is_err());
    }

    #[tokio::test]
    async fn script_only_builtins_stay_out_of_the_direct_surface() {
        let mut tools = ModelToolRegistry::new();
        tools.register(ScriptOnly).unwrap();
        assert!(tools.descriptors().is_empty());
        assert!(tools.dispatch("context_status", &json!({})).await.is_err());
        assert!(tools.select(Some(&["context_status".to_string()])).is_err());
        let catalog = tools.catalog().await.unwrap();
        assert!(
            catalog
                .entries
                .iter()
                .any(|entry| { entry.name == "context.status" && entry.script_only })
        );
    }

    struct CustomEchoModule;

    #[async_trait]
    impl ToolCatalogSource for CustomEchoModule {
        async fn catalog_entries(&self) -> Result<Vec<ToolCatalogEntry>> {
            Ok(vec![ToolCatalogEntry {
                name: "echo".to_string(),
                description: "Echo module member.".to_string(),
                parameters: json!({ "type": "object" }),
                output_schema: None,
                module: "custom".to_string(),
                module_description: "Custom module.".to_string(),
                examples: Vec::new(),
                script_only: true,
                call: ToolCatalogCall::Builtin {
                    tool: "echo".to_string(),
                    call: "custom.echo".to_string(),
                },
            }])
        }
    }

    #[tokio::test]
    async fn custom_script_module_survives_matching_tool_name() {
        let mut tools = ModelToolRegistry::new();
        tools.register(Echo).unwrap();
        tools.add_catalog_source(Arc::new(CustomEchoModule));
        let catalog = tools.catalog().await.unwrap();
        let entry = catalog
            .entries
            .iter()
            .find(|entry| entry.name == "echo")
            .expect("entry present");
        assert!(entry.script_only);
        assert_eq!(entry.module, "custom");
        assert_eq!(entry.call.call(), "custom.echo");
    }
}
