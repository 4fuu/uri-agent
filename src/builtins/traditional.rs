use super::collaboration::{self, CollaborationState};
use super::context::{self, ContextState};
use super::grep;
use super::{EditableText, atomic_write, normalize_line_endings, resolve_path};
use crate::config::display_path;
use crate::plugin::{
    ModelTool, ModelToolDescriptor, ModelToolOutput, ModelToolRegistry, Plugin, PluginDownloads,
    PluginHost,
};
use crate::process::ProcessTree;
use crate::retrieval::SearchMode;
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;
use tokio::fs;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

const DEFAULT_READ_LIMIT: usize = 400;
const MAX_READ_LIMIT: usize = 2_000;
const DEFAULT_BASH_TIMEOUT_MS: u64 = 120_000;
const MAX_BASH_TIMEOUT_MS: u64 = 600_000;
const MAX_OUTPUT_BYTES: usize = 64 * 1024;

/// Traditional coding tools for the simple mode. They operate on the same
/// working directory and process boundary as the rest of the session.
pub(super) struct TraditionalToolsPlugin {
    cwd: PathBuf,
}

impl TraditionalToolsPlugin {
    pub(super) fn new(cwd: &Path) -> Self {
        Self {
            cwd: cwd.to_path_buf(),
        }
    }
}

impl Plugin for TraditionalToolsPlugin {
    fn model_tool_descriptors(&self) -> Vec<ModelToolDescriptor> {
        vec![
            ReadTool::new(&self.cwd).descriptor(),
            WriteTool::new(&self.cwd).descriptor(),
            EditTool::new(&self.cwd).descriptor(),
            BashTool::new(&self.cwd).descriptor(),
            search_descriptor(),
        ]
    }

    fn register(&self, host: &mut PluginHost<'_>) -> Result<()> {
        host.model_tools.register(ReadTool::new(&self.cwd))?;
        host.model_tools.register(WriteTool::new(&self.cwd))?;
        host.model_tools.register(EditTool::new(&self.cwd))?;
        host.model_tools.register(BashTool::new(&self.cwd))?;
        let downloads = host.downloads()?;
        host.model_tools
            .register(SearchTool::new(&self.cwd, downloads))?;
        Ok(())
    }
}

#[derive(Clone)]
struct ReadTool {
    cwd: PathBuf,
}

impl ReadTool {
    fn new(cwd: &Path) -> Self {
        Self {
            cwd: cwd.to_path_buf(),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadArguments {
    path: String,
    offset: Option<usize>,
    limit: Option<usize>,
}

#[async_trait]
impl ModelTool for ReadTool {
    fn descriptor(&self) -> ModelToolDescriptor {
        ModelToolDescriptor {
            name: "read".to_string(),
            description: "Read a UTF-8 text file with a bounded line range. Relative paths resolve from the startup working directory. Use bash to list directories or inspect binary files.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "File path."},
                    "offset": {"type": "integer", "minimum": 1, "description": "One-based first line to return. Default 1."},
                    "limit": {"type": "integer", "minimum": 1, "maximum": MAX_READ_LIMIT, "description": "Maximum lines to return. Default 400."},
                },
                "required": ["path"],
                "additionalProperties": false
            }),
        }
    }

    async fn execute(&self, arguments: &Value) -> Result<ModelToolOutput> {
        let arguments: ReadArguments =
            serde_json::from_value(arguments.clone()).context("invalid read tool arguments")?;
        if arguments.path.trim().is_empty() {
            bail!("read path cannot be empty");
        }
        let path = resolve_path(&self.cwd, &arguments.path)?;
        let metadata = fs::metadata(&path)
            .await
            .with_context(|| format!("cannot read {}", display_path(&path)))?;
        if !metadata.is_file() {
            bail!(
                "read path is not a regular file: {}; use bash to list directories",
                display_path(&path)
            );
        }
        let content = fs::read_to_string(&path)
            .await
            .with_context(|| format!("cannot read {} as UTF-8 text", display_path(&path)))?;
        let lines = content.lines().collect::<Vec<_>>();
        let total = lines.len();
        let offset = arguments.offset.unwrap_or(1).max(1);
        let limit = arguments
            .limit
            .unwrap_or(DEFAULT_READ_LIMIT)
            .clamp(1, MAX_READ_LIMIT);
        let start = offset.saturating_sub(1).min(total);
        let end = start.saturating_add(limit).min(total);
        let mut output = format!(
            "{} (lines {}-{} of {})\n",
            display_path(&path),
            if total == 0 { 0 } else { start + 1 },
            end,
            total
        );
        for line in &lines[start..end] {
            output.push_str(line);
            output.push('\n');
        }
        if end < total {
            output.push_str(&format!(
                "\n[truncated; continue with offset {}]\n",
                end + 1
            ));
        }
        Ok(output.into())
    }
}

#[derive(Clone)]
struct WriteTool {
    cwd: PathBuf,
}

impl WriteTool {
    fn new(cwd: &Path) -> Self {
        Self {
            cwd: cwd.to_path_buf(),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteArguments {
    path: String,
    content: String,
}

#[async_trait]
impl ModelTool for WriteTool {
    fn descriptor(&self) -> ModelToolDescriptor {
        ModelToolDescriptor {
            name: "write".to_string(),
            description: "Write a UTF-8 file atomically, creating parent directories. Relative paths resolve from the startup working directory. Symbolic-link paths are rejected.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "File path."},
                    "content": {"type": "string", "description": "Complete file content."}
                },
                "required": ["path", "content"],
                "additionalProperties": false
            }),
        }
    }

    async fn execute(&self, arguments: &Value) -> Result<ModelToolOutput> {
        let arguments: WriteArguments =
            serde_json::from_value(arguments.clone()).context("invalid write tool arguments")?;
        if arguments.path.trim().is_empty() {
            bail!("write path cannot be empty");
        }
        let path = resolve_path(&self.cwd, &arguments.path)?;
        if fs::symlink_metadata(&path)
            .await
            .map(|metadata| metadata.file_type().is_symlink())
            .unwrap_or(false)
        {
            bail!(
                "write paths cannot be symbolic links: {}",
                display_path(&path)
            );
        }
        if fs::metadata(&path)
            .await
            .is_ok_and(|metadata| metadata.is_dir())
        {
            bail!("write path is a directory: {}", display_path(&path));
        }
        atomic_write(&path, arguments.content.as_bytes()).await?;
        Ok(format!(
            "Wrote {} bytes to {}",
            arguments.content.len(),
            display_path(&path)
        )
        .into())
    }
}

#[derive(Clone)]
struct EditTool {
    cwd: PathBuf,
}

impl EditTool {
    fn new(cwd: &Path) -> Self {
        Self {
            cwd: cwd.to_path_buf(),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EditArguments {
    path: String,
    old_text: String,
    new_text: String,
}

async fn replace_exact(path: &Path, old_text: &str, new_text: &str) -> Result<()> {
    if old_text.is_empty() {
        bail!("old_text cannot be empty");
    }
    if fs::symlink_metadata(path)
        .await
        .map(|metadata| metadata.file_type().is_symlink())
        .unwrap_or(false)
    {
        bail!(
            "edit paths cannot be symbolic links: {}",
            display_path(path)
        );
    }
    let original = fs::read_to_string(path)
        .await
        .with_context(|| format!("cannot read {}", display_path(path)))?;
    let original = EditableText::new(&original);
    let old_text = normalize_line_endings(old_text.strip_prefix('\u{feff}').unwrap_or(old_text));
    let new_text = normalize_line_endings(new_text.strip_prefix('\u{feff}').unwrap_or(new_text));
    if old_text.is_empty() {
        bail!("old_text cannot be empty");
    }
    let content = original.normalized();
    let first = content
        .find(&old_text)
        .ok_or_else(|| anyhow::anyhow!("old_text was not found in {}", display_path(path)))?;
    let next_start = first + old_text.chars().next().map_or(0, char::len_utf8);
    if content[next_start..].contains(&old_text) {
        bail!("old_text appears more than once in {}", display_path(path));
    }
    let mut updated = String::with_capacity(content.len() - old_text.len() + new_text.len());
    updated.push_str(&content[..first]);
    updated.push_str(&new_text);
    updated.push_str(&content[first + old_text.len()..]);
    atomic_write(path, original.restore(&updated).as_bytes()).await
}

#[async_trait]
impl ModelTool for EditTool {
    fn descriptor(&self) -> ModelToolDescriptor {
        ModelToolDescriptor {
            name: "edit".to_string(),
            description: "Replace one exact text match in a UTF-8 file atomically. Relative paths resolve from the startup working directory. The old text must be nonempty and occur exactly once; missing or ambiguous matches leave the file unchanged.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "File path."},
                    "old_text": {"type": "string", "description": "Exact nonempty text to replace. Must occur once."},
                    "new_text": {"type": "string", "description": "Replacement text."}
                },
                "required": ["path", "old_text", "new_text"],
                "additionalProperties": false
            }),
        }
    }

    async fn execute(&self, arguments: &Value) -> Result<ModelToolOutput> {
        let arguments: EditArguments =
            serde_json::from_value(arguments.clone()).context("invalid edit tool arguments")?;
        if arguments.path.trim().is_empty() {
            bail!("edit path cannot be empty");
        }
        let path = resolve_path(&self.cwd, &arguments.path)?;
        replace_exact(&path, &arguments.old_text, &arguments.new_text).await?;
        Ok(format!("Updated {}", display_path(&path)).into())
    }
}

#[derive(Clone)]
struct BashTool {
    cwd: PathBuf,
}

impl BashTool {
    fn new(cwd: &Path) -> Self {
        Self {
            cwd: cwd.to_path_buf(),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BashArguments {
    command: String,
    timeout_ms: Option<u64>,
    cwd: Option<String>,
}

#[async_trait]
impl ModelTool for BashTool {
    fn descriptor(&self) -> ModelToolDescriptor {
        ModelToolDescriptor {
            name: "bash".to_string(),
            description: "Run a shell command and return its output and exit code. Use this for other model CLIs, ripgrep, builds, tests, and commands that are not file edits. Relative cwd resolves from the startup working directory; the command's output is bounded.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "command": {"type": "string", "description": "Shell command to run."},
                    "timeout_ms": {"type": "integer", "minimum": 1, "maximum": MAX_BASH_TIMEOUT_MS, "description": "Timeout in milliseconds. Default 120000."},
                    "cwd": {"type": "string", "description": "Optional working directory, relative to the startup directory."}
                },
                "required": ["command"],
                "additionalProperties": false
            }),
        }
    }

    async fn execute(&self, arguments: &Value) -> Result<ModelToolOutput> {
        let arguments: BashArguments =
            serde_json::from_value(arguments.clone()).context("invalid bash tool arguments")?;
        if arguments.command.trim().is_empty() {
            bail!("bash command cannot be empty");
        }
        let cwd = match arguments.cwd.as_deref() {
            Some(cwd) if !cwd.trim().is_empty() => resolve_path(&self.cwd, cwd)?,
            _ => self.cwd.clone(),
        };
        let metadata = fs::metadata(&cwd)
            .await
            .with_context(|| format!("cannot use cwd {}", display_path(&cwd)))?;
        if !metadata.is_dir() {
            bail!("bash cwd is not a directory: {}", display_path(&cwd));
        }
        let timeout = Duration::from_millis(
            arguments
                .timeout_ms
                .unwrap_or(DEFAULT_BASH_TIMEOUT_MS)
                .clamp(1, MAX_BASH_TIMEOUT_MS),
        );
        let (stdout, stderr, status) = run_command(&cwd, &arguments.command, timeout).await?;
        let mut output = format!(
            "exit_code: {}\n",
            status
                .code()
                .map_or_else(|| "signal".to_string(), |code| code.to_string())
        );
        output.push_str(&String::from_utf8_lossy(&stdout));
        if !stderr.is_empty() {
            if !output.ends_with('\n') {
                output.push('\n');
            }
            output.push_str("[stderr]\n");
            output.push_str(&String::from_utf8_lossy(&stderr));
        }
        Ok(truncate_output(output).into())
    }
}

fn search_descriptor() -> ModelToolDescriptor {
    ModelToolDescriptor {
        name: "search".to_string(),
        description: "Search file contents. `exact` uses ripgrep and returns `path:line:text` lines; `semantic` and `hybrid` use the local code index and return ranked fragments. Relative roots resolve from the startup working directory.".to_string(),
        parameters: json!({
            "type": "object",
            "properties": {
                "query": {"type": "string", "description": "Search pattern or natural-language query."},
                "mode": {"type": "string", "enum": ["exact", "semantic", "hybrid"], "description": "Search mode. Default exact."},
                "root": {"type": "string", "description": "Project-relative or absolute file/directory root. Default the startup directory."},
                "glob": {"type": "string", "description": "Optional ripgrep-style glob filter."},
                "limit": {"type": "integer", "minimum": 1, "maximum": 2000, "description": "Maximum matches. Exact default 200; ranked default 7 and at most 50."}
            },
            "required": ["query"],
            "additionalProperties": false
        }),
    }
}

#[derive(Clone)]
struct SearchTool {
    cwd: PathBuf,
    downloads: PluginDownloads,
}

impl SearchTool {
    fn new(cwd: &Path, downloads: PluginDownloads) -> Self {
        Self {
            cwd: cwd.to_path_buf(),
            downloads,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchArguments {
    query: String,
    mode: Option<String>,
    root: Option<String>,
    glob: Option<String>,
    limit: Option<usize>,
}

#[async_trait]
impl ModelTool for SearchTool {
    fn descriptor(&self) -> ModelToolDescriptor {
        search_descriptor()
    }

    async fn execute(&self, arguments: &Value) -> Result<ModelToolOutput> {
        let arguments: SearchArguments =
            serde_json::from_value(arguments.clone()).context("invalid search tool arguments")?;
        if arguments.query.trim().is_empty() {
            bail!("search query cannot be empty");
        }
        let root = arguments.root.as_deref().unwrap_or_default();
        match arguments.mode.as_deref() {
            None | Some("exact") => grep::exact_search(
                &self.downloads,
                &self.cwd,
                root,
                &arguments.query,
                arguments.glob.as_deref(),
                arguments.limit,
            )
            .await
            .map(Into::into),
            Some(mode @ ("semantic" | "hybrid")) => {
                let mode = SearchMode::parse(mode, "search")?;
                grep::semantic_search(
                    &self.cwd,
                    root,
                    &arguments.query,
                    mode,
                    arguments.glob.as_deref(),
                    arguments.limit,
                )
                .await
                .map(Into::into)
            }
            Some(other) => bail!("search mode must be exact, semantic, or hybrid; got {other:?}"),
        }
    }
}

#[derive(Clone)]
pub(crate) struct NotesTool {
    state: ContextState,
}

impl NotesTool {
    pub(crate) fn new(state: ContextState) -> Self {
        Self { state }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NotesArguments {
    op: String,
    id: Option<String>,
    title: Option<String>,
    content: Option<String>,
    offset: Option<usize>,
    limit: Option<usize>,
}

#[async_trait]
impl ModelTool for NotesTool {
    fn descriptor(&self) -> ModelToolDescriptor {
        ModelToolDescriptor {
            name: "notes".to_string(),
            description: "Maintain this session's durable working notes. `list` shows the note index, `read` returns one note, and `add`, `replace`, `delete` mutate the session's note state. Titles are single-line and at most 120 characters.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "op": {"type": "string", "enum": ["list", "read", "add", "replace", "delete"], "description": "Operation."},
                    "id": {"type": "string", "description": "Note ID, required for read, replace, and delete."},
                    "title": {"type": "string", "description": "Single-line title, required for add and replace."},
                    "content": {"type": "string", "description": "Note body, required for add and replace."},
                    "offset": {"type": "integer", "minimum": 1, "description": "Character offset for read. Default start."},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 7000, "description": "Maximum characters for read. Default 7000."}
                },
                "required": ["op"],
                "additionalProperties": false
            }),
        }
    }

    async fn execute(&self, arguments: &Value) -> Result<ModelToolOutput> {
        let arguments: NotesArguments =
            serde_json::from_value(arguments.clone()).context("invalid notes tool arguments")?;
        let result = match arguments.op.as_str() {
            "list" => context::notes_list_tool(&self.state).await,
            "read" => {
                let id = required_field(arguments.id, "id", "read")?;
                context::notes_read_tool(&self.state, &id, arguments.offset, arguments.limit).await
            }
            "add" => {
                let title = required_field(arguments.title, "title", "add")?;
                let content = required_field(arguments.content, "content", "add")?;
                context::notes_add_tool(&self.state, &title, &content).await
            }
            "replace" => {
                let id = required_field(arguments.id, "id", "replace")?;
                let title = required_field(arguments.title, "title", "replace")?;
                let content = required_field(arguments.content, "content", "replace")?;
                context::notes_replace_tool(&self.state, &id, &title, &content).await
            }
            "delete" => {
                let id = required_field(arguments.id, "id", "delete")?;
                context::notes_delete_tool(&self.state, &id).await
            }
            other => bail!("notes op must be list, read, add, replace, or delete; got {other:?}"),
        }?;
        Ok(result.into())
    }
}

fn required_field(value: Option<String>, field: &str, op: &str) -> Result<String> {
    value.ok_or_else(|| anyhow::anyhow!("notes op {op} requires `{field}`"))
}

#[derive(Clone)]
pub(crate) struct SteerTool {
    state: CollaborationState,
}

impl SteerTool {
    pub(crate) fn new(state: CollaborationState) -> Self {
        Self { state }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SteerArguments {
    #[serde(default = "default_steer_op")]
    op: String,
    target: Option<String>,
    message: Option<String>,
    name: Option<String>,
    delivery: Option<String>,
    reply: Option<String>,
    scope: Option<String>,
    in_reply_to: Option<String>,
}

fn default_steer_op() -> String {
    "send".to_string()
}

#[async_trait]
impl ModelTool for SteerTool {
    fn descriptor(&self) -> ModelToolDescriptor {
        ModelToolDescriptor {
            name: "steer".to_string(),
            description: "Work with other active UAT sessions. `send` (default) delivers text to a session; `delivery: \"steer\"` targets the next model boundary and `queue` schedules a later turn. `list` shows active sessions. `name` assigns this session a stable name for other sessions to target.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "op": {"type": "string", "enum": ["send", "list", "name"], "description": "Operation. Default send."},
                    "target": {"type": "string", "description": "Live session name or stable session ID, for send."},
                    "message": {"type": "string", "description": "Message body, for send."},
                    "name": {"type": "string", "description": "New session name, for name."},
                    "delivery": {"type": "string", "enum": ["queue", "steer"], "description": "Delivery mode. Default queue."},
                    "reply": {"type": "string", "enum": ["none", "requested"], "description": "Whether to request a reply. Default none."},
                    "scope": {"type": "string", "enum": ["project", "all"], "description": "Target lookup scope. Default project."},
                    "in_reply_to": {"type": "string", "description": "Optional collaboration message ID being answered."}
                },
                "required": [],
                "additionalProperties": false
            }),
        }
    }

    async fn execute(&self, arguments: &Value) -> Result<ModelToolOutput> {
        let arguments: SteerArguments =
            serde_json::from_value(arguments.clone()).context("invalid steer tool arguments")?;
        match arguments.op.as_str() {
            "list" => collaboration::list_participants(&self.state, arguments.scope.as_deref())
                .await
                .map(Into::into),
            "name" => {
                let name = arguments
                    .name
                    .ok_or_else(|| anyhow::anyhow!("steer op name requires `name`"))?;
                if name.trim().is_empty() {
                    bail!("steer name cannot be empty");
                }
                collaboration::name_session(&self.state, &name)
                    .await
                    .map(Into::into)
            }
            "send" => {
                let target = arguments
                    .target
                    .ok_or_else(|| anyhow::anyhow!("steer op send requires `target`"))?;
                let message = arguments
                    .message
                    .ok_or_else(|| anyhow::anyhow!("steer op send requires `message`"))?;
                if target.trim().is_empty() {
                    bail!("steer target cannot be empty");
                }
                collaboration::send_tool_message(
                    &self.state,
                    &target,
                    &message,
                    arguments.delivery.as_deref(),
                    arguments.reply.as_deref(),
                    arguments.scope.as_deref(),
                    arguments.in_reply_to.as_deref(),
                )
                .await
                .map(Into::into)
            }
            other => bail!("steer op must be send, list, or name; got {other:?}"),
        }
    }
}

/// Runs model-written JavaScript scripts against the same tool registry. Only
/// the script's `text(...)` and `print` output and its returned value reach the
/// model.
#[derive(Clone)]
pub(crate) struct CodeExecTool {
    tools: Arc<OnceLock<Weak<ModelToolRegistry>>>,
}

impl CodeExecTool {
    pub(crate) fn new() -> Self {
        Self {
            tools: Arc::new(OnceLock::new()),
        }
    }

    pub(crate) fn bind(&self, tools: Weak<ModelToolRegistry>) {
        let _ = self.tools.set(tools);
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CodeExecArguments {
    code: String,
}

#[async_trait]
impl ModelTool for CodeExecTool {
    fn descriptor(&self) -> ModelToolDescriptor {
        ModelToolDescriptor {
            name: "code_exec".to_string(),
            description: "Run a JavaScript script that calls the other tools. Use `tool_search(query)` to look up signatures, `bash(\"command\")`, `read(\"path\")`, `write(path, content)`, `edit(path, old, new)`, `search(query)`, `search_mode(query, mode)`, `notes_list()`, `notes_read(id)`, `notes_add(title, content)`, `notes_replace(id, title, content)`, `notes_delete(id)`, `steer(target, message)`, `apply_patch(patch)`, or `tool(name, arguments)`. MCP is script-only through the `mcp` object; use `tool_search(\"mcp\")` to discover operations. Calls return raw `complete`, `input_required`, or `task` responses; scripts control MRTR retries, task polling/cancellation, subscriptions, and notification draining. Only values passed to `text(...)`, `print` output, and a returned value reach you; use `JSON.stringify(value)` for JSON text. Intermediate tool output stays inside the script. Scripts run synchronously with bounded loop iterations.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "code": {"type": "string", "description": "JavaScript source. Example: const out = bash(\"rg -n TODO src\"); text(out);", "maxLength": 65536}
                },
                "required": ["code"],
                "additionalProperties": false
            }),
        }
    }

    async fn execute(&self, arguments: &Value) -> Result<ModelToolOutput> {
        let arguments: CodeExecArguments = serde_json::from_value(arguments.clone())
            .context("invalid code_exec tool arguments")?;
        if arguments.code.trim().is_empty() {
            bail!("code_exec script cannot be empty");
        }
        let sink = Arc::new(Mutex::new(String::new()));
        let mut context = boa_engine::Context::default();
        let mut limits = boa_engine::vm::RuntimeLimits::default();
        limits.set_loop_iteration_limit(5_000_000);
        limits.set_recursion_limit(512);
        context.set_runtime_limits(limits);
        register_code_exec_functions(&mut context, self.tools.clone(), sink.clone())
            .map_err(|error| anyhow::anyhow!("cannot initialize code_exec: {error}"))?;
        let source = format!("(function() {{\n{}\n}})()", arguments.code);
        let result = tokio::task::block_in_place(|| {
            context.eval(boa_engine::Source::from_bytes(source.as_bytes()))
        });
        let mut text = sink.lock().expect("code_exec output lock poisoned").clone();
        match result {
            Ok(value) => {
                if let Some(rendered) = js_value_to_text(&value, &mut context)
                    .map_err(|error| anyhow::anyhow!("cannot render code_exec result: {error}"))?
                {
                    append(&sink, &rendered);
                    text = sink.lock().expect("code_exec output lock poisoned").clone();
                }
            }
            Err(error) => {
                bail!(
                    "code_exec script failed: {error}\n\nPartial output:\n{}",
                    if text.trim().is_empty() {
                        "(none)"
                    } else {
                        text.as_str()
                    }
                );
            }
        }
        if text.trim().is_empty() {
            return Ok("Script completed with no output.".into());
        }
        Ok(truncate_output(text).into())
    }
}

#[derive(Clone, Copy)]
enum JsArgKind {
    String,
    Json,
}

struct DirectFunction {
    js_name: &'static str,
    tool_name: &'static str,
    op: Option<&'static str>,
    args: &'static [(&'static str, JsArgKind)],
}

struct McpFunction {
    js_name: &'static str,
    op: &'static str,
    args: &'static [(&'static str, JsArgKind)],
}

const DIRECT_FUNCTIONS: &[DirectFunction] = &[
    DirectFunction {
        js_name: "tool_search",
        tool_name: "tool_search",
        op: None,
        args: &[("query", JsArgKind::String)],
    },
    DirectFunction {
        js_name: "bash",
        tool_name: "bash",
        op: None,
        args: &[("command", JsArgKind::String)],
    },
    DirectFunction {
        js_name: "read",
        tool_name: "read",
        op: None,
        args: &[("path", JsArgKind::String)],
    },
    DirectFunction {
        js_name: "write",
        tool_name: "write",
        op: None,
        args: &[("path", JsArgKind::String), ("content", JsArgKind::String)],
    },
    DirectFunction {
        js_name: "edit",
        tool_name: "edit",
        op: None,
        args: &[
            ("path", JsArgKind::String),
            ("old_text", JsArgKind::String),
            ("new_text", JsArgKind::String),
        ],
    },
    DirectFunction {
        js_name: "search",
        tool_name: "search",
        op: None,
        args: &[("query", JsArgKind::String)],
    },
    DirectFunction {
        js_name: "search_mode",
        tool_name: "search",
        op: None,
        args: &[("query", JsArgKind::String), ("mode", JsArgKind::String)],
    },
    DirectFunction {
        js_name: "notes_list",
        tool_name: "notes",
        op: Some("list"),
        args: &[],
    },
    DirectFunction {
        js_name: "notes_read",
        tool_name: "notes",
        op: Some("read"),
        args: &[("id", JsArgKind::String)],
    },
    DirectFunction {
        js_name: "notes_add",
        tool_name: "notes",
        op: Some("add"),
        args: &[("title", JsArgKind::String), ("content", JsArgKind::String)],
    },
    DirectFunction {
        js_name: "notes_replace",
        tool_name: "notes",
        op: Some("replace"),
        args: &[
            ("id", JsArgKind::String),
            ("title", JsArgKind::String),
            ("content", JsArgKind::String),
        ],
    },
    DirectFunction {
        js_name: "notes_delete",
        tool_name: "notes",
        op: Some("delete"),
        args: &[("id", JsArgKind::String)],
    },
    DirectFunction {
        js_name: "steer",
        tool_name: "steer",
        op: None,
        args: &[
            ("target", JsArgKind::String),
            ("message", JsArgKind::String),
        ],
    },
    DirectFunction {
        js_name: "apply_patch",
        tool_name: "apply_patch",
        op: None,
        args: &[("patch", JsArgKind::String)],
    },
];

const MCP_FUNCTIONS: &[McpFunction] = &[
    McpFunction {
        js_name: "list_servers",
        op: "list_servers",
        args: &[],
    },
    McpFunction {
        js_name: "list_tools",
        op: "list_tools",
        args: &[("server", JsArgKind::String)],
    },
    McpFunction {
        js_name: "call_tool",
        op: "call",
        args: &[
            ("server", JsArgKind::String),
            ("tool", JsArgKind::String),
            ("arguments", JsArgKind::Json),
        ],
    },
    McpFunction {
        js_name: "retry_tool",
        op: "call",
        args: &[
            ("server", JsArgKind::String),
            ("tool", JsArgKind::String),
            ("arguments", JsArgKind::Json),
            ("inputResponses", JsArgKind::Json),
            ("requestState", JsArgKind::String),
        ],
    },
    McpFunction {
        js_name: "list_resources",
        op: "list_resources",
        args: &[("server", JsArgKind::String)],
    },
    McpFunction {
        js_name: "list_resource_templates",
        op: "list_resource_templates",
        args: &[("server", JsArgKind::String)],
    },
    McpFunction {
        js_name: "read_resource",
        op: "read_resource",
        args: &[("server", JsArgKind::String), ("uri", JsArgKind::String)],
    },
    McpFunction {
        js_name: "retry_resource",
        op: "read_resource",
        args: &[
            ("server", JsArgKind::String),
            ("uri", JsArgKind::String),
            ("inputResponses", JsArgKind::Json),
            ("requestState", JsArgKind::String),
        ],
    },
    McpFunction {
        js_name: "list_prompts",
        op: "list_prompts",
        args: &[("server", JsArgKind::String)],
    },
    McpFunction {
        js_name: "get_prompt",
        op: "get_prompt",
        args: &[
            ("server", JsArgKind::String),
            ("prompt", JsArgKind::String),
            ("arguments", JsArgKind::Json),
        ],
    },
    McpFunction {
        js_name: "retry_prompt",
        op: "get_prompt",
        args: &[
            ("server", JsArgKind::String),
            ("prompt", JsArgKind::String),
            ("arguments", JsArgKind::Json),
            ("inputResponses", JsArgKind::Json),
            ("requestState", JsArgKind::String),
        ],
    },
    McpFunction {
        js_name: "task_get",
        op: "task_get",
        args: &[("server", JsArgKind::String), ("taskId", JsArgKind::String)],
    },
    McpFunction {
        js_name: "task_update",
        op: "task_update",
        args: &[
            ("server", JsArgKind::String),
            ("taskId", JsArgKind::String),
            ("inputResponses", JsArgKind::Json),
        ],
    },
    McpFunction {
        js_name: "task_cancel",
        op: "task_cancel",
        args: &[("server", JsArgKind::String), ("taskId", JsArgKind::String)],
    },
    McpFunction {
        js_name: "complete_prompt",
        op: "complete_prompt",
        args: &[
            ("server", JsArgKind::String),
            ("reference", JsArgKind::String),
            ("argument", JsArgKind::String),
            ("value", JsArgKind::String),
        ],
    },
    McpFunction {
        js_name: "complete_resource",
        op: "complete_resource",
        args: &[
            ("server", JsArgKind::String),
            ("reference", JsArgKind::String),
            ("argument", JsArgKind::String),
            ("value", JsArgKind::String),
        ],
    },
    McpFunction {
        js_name: "subscribe",
        op: "subscribe",
        args: &[("server", JsArgKind::String), ("uri", JsArgKind::String)],
    },
    McpFunction {
        js_name: "unsubscribe",
        op: "unsubscribe",
        args: &[("server", JsArgKind::String), ("uri", JsArgKind::String)],
    },
    McpFunction {
        js_name: "notifications",
        op: "notifications",
        args: &[("server", JsArgKind::String)],
    },
    McpFunction {
        js_name: "describe_server",
        op: "describe_server",
        args: &[("server", JsArgKind::String)],
    },
];

macro_rules! native_function {
    ($closure:expr) => {{
        // SAFETY: closures capture only Rust-owned handles and static argument specs.
        unsafe { boa_engine::NativeFunction::from_closure($closure) }
    }};
}

fn register_code_exec_functions(
    context: &mut boa_engine::Context,
    tools: Arc<OnceLock<Weak<ModelToolRegistry>>>,
    sink: Arc<Mutex<String>>,
) -> boa_engine::JsResult<()> {
    register_output_function(context, "text", sink.clone())?;
    register_output_function(context, "print", sink)?;
    register_tool_function(context, tools.clone())?;
    for function in DIRECT_FUNCTIONS {
        register_direct_function(context, function, tools.clone())?;
    }
    for function in MCP_FUNCTIONS {
        register_mcp_function(context, function, tools.clone())?;
    }
    let prelude = mcp_prelude();
    context.eval(boa_engine::Source::from_bytes(prelude.as_bytes()))?;
    Ok(())
}

fn register_output_function(
    context: &mut boa_engine::Context,
    name: &str,
    sink: Arc<Mutex<String>>,
) -> boa_engine::JsResult<()> {
    let function = native_function!(move |_this, args, context| {
        let mut parts = Vec::new();
        for value in args {
            if let Some(text) = js_value_to_text(value, context)? {
                parts.push(text);
            }
        }
        append(&sink, &parts.join(" "));
        Ok(boa_engine::JsValue::undefined())
    });
    context.register_global_builtin_callable(boa_engine::JsString::from(name), 1, function)
}

fn register_tool_function(
    context: &mut boa_engine::Context,
    tools: Arc<OnceLock<Weak<ModelToolRegistry>>>,
) -> boa_engine::JsResult<()> {
    let function = native_function!(move |_this, args, context| {
        let name_value = args
            .first()
            .ok_or_else(|| js_error("tool requires a name"))?;
        let name = js_string(name_value, context)?;
        let arguments_value = args
            .get(1)
            .ok_or_else(|| js_error("tool requires a JSON argument object"))?;
        let arguments = js_json_argument(arguments_value, context, "tool arguments")?;
        let output =
            call_tool(&tools, &name, arguments).map_err(|error| js_error(format!("{error:#}")))?;
        Ok(boa_engine::JsValue::from(boa_engine::JsString::from(
            output.as_str(),
        )))
    });
    context.register_global_builtin_callable(boa_engine::JsString::from("tool"), 2, function)
}

fn register_direct_function(
    context: &mut boa_engine::Context,
    function: &DirectFunction,
    tools: Arc<OnceLock<Weak<ModelToolRegistry>>>,
) -> boa_engine::JsResult<()> {
    let js_name = function.js_name;
    let tool_name = function.tool_name;
    let op = function.op;
    let spec = function.args;
    let native = native_function!(move |_this, args, context| {
        let mut arguments = build_arguments(args, context, spec)?;
        if let Some(op) = op {
            arguments["op"] = json!(op);
        }
        let output = call_tool(&tools, tool_name, arguments)
            .map_err(|error| js_error(format!("{error:#}")))?;
        Ok(boa_engine::JsValue::from(boa_engine::JsString::from(
            output.as_str(),
        )))
    });
    context.register_global_builtin_callable(
        boa_engine::JsString::from(js_name),
        spec.len(),
        native,
    )
}

fn register_mcp_function(
    context: &mut boa_engine::Context,
    function: &McpFunction,
    tools: Arc<OnceLock<Weak<ModelToolRegistry>>>,
) -> boa_engine::JsResult<()> {
    let js_name = function.js_name;
    let op = function.op;
    let spec = function.args;
    let native = native_function!(move |_this, args, context| {
        let mut arguments = build_arguments(args, context, spec)?;
        arguments["op"] = json!(op);
        call_mcp(&tools, arguments, context)
    });
    context.register_global_builtin_callable(
        boa_engine::JsString::from(format!("__uat_mcp_{js_name}")),
        spec.len(),
        native,
    )
}

fn mcp_prelude() -> String {
    let mut prelude = String::from("globalThis.mcp = {\n");
    for function in MCP_FUNCTIONS {
        let params = function
            .args
            .iter()
            .map(|(name, _)| *name)
            .collect::<Vec<_>>()
            .join(", ");
        prelude.push_str(&format!(
            "  {}: ({params}) => __uat_mcp_{}({params}),\n",
            function.js_name, function.js_name
        ));
    }
    prelude.push_str("};\n");
    prelude
}

fn build_arguments(
    args: &[boa_engine::JsValue],
    context: &mut boa_engine::Context,
    spec: &[(&str, JsArgKind)],
) -> boa_engine::JsResult<Value> {
    let mut object = serde_json::Map::new();
    for (index, (name, kind)) in spec.iter().enumerate() {
        let value = args
            .get(index)
            .ok_or_else(|| js_error(format!("missing argument `{name}`")))?;
        let value = match kind {
            JsArgKind::String => Value::String(js_string(value, context)?),
            JsArgKind::Json => js_json_argument(value, context, name)?,
        };
        object.insert((*name).to_string(), value);
    }
    Ok(Value::Object(object))
}

fn js_string(
    value: &boa_engine::JsValue,
    context: &mut boa_engine::Context,
) -> boa_engine::JsResult<String> {
    Ok(value.to_string(context)?.to_std_string_escaped())
}

fn js_json_argument(
    value: &boa_engine::JsValue,
    context: &mut boa_engine::Context,
    label: &str,
) -> boa_engine::JsResult<Value> {
    let value = if value.is_string() {
        let text = js_string(value, context)?;
        serde_json::from_str(&text)
            .map_err(|error| js_error(format!("{label} must be valid JSON: {error}")))?
    } else {
        value
            .to_json(context)?
            .ok_or_else(|| js_error(format!("{label} must be a JSON object")))?
    };
    if !value.is_object() {
        return Err(js_error(format!("{label} must be a JSON object")));
    }
    Ok(value)
}

fn js_value_to_text(
    value: &boa_engine::JsValue,
    context: &mut boa_engine::Context,
) -> boa_engine::JsResult<Option<String>> {
    if value.is_undefined() {
        return Ok(None);
    }
    if value.is_object()
        && let Some(value) = value.to_json(context)?
    {
        return Ok(Some(
            serde_json::to_string(&value).unwrap_or_else(|_| "null".to_string()),
        ));
    }
    Ok(Some(value.to_string(context)?.to_std_string_escaped()))
}

fn js_error(message: impl Into<String>) -> boa_engine::JsError {
    boa_engine::JsNativeError::error()
        .with_message(message.into())
        .into()
}

fn call_mcp(
    tools: &Arc<OnceLock<Weak<ModelToolRegistry>>>,
    arguments: Value,
    context: &mut boa_engine::Context,
) -> boa_engine::JsResult<boa_engine::JsValue> {
    let output =
        call_tool(tools, "mcp", arguments).map_err(|error| js_error(format!("{error:#}")))?;
    let value: Value = serde_json::from_str(&output)
        .map_err(|error| js_error(format!("mcp returned invalid JSON: {error}")))?;
    boa_engine::JsValue::from_json(&value, context)
}

fn append(sink: &Arc<Mutex<String>>, text: &str) {
    let mut output = sink.lock().expect("code_exec output lock poisoned");
    if !output.is_empty() {
        output.push('\n');
    }
    output.push_str(text);
}

fn call_tool(
    tools: &Arc<OnceLock<Weak<ModelToolRegistry>>>,
    name: &str,
    args: Value,
) -> Result<String> {
    let registry = tools
        .get()
        .and_then(Weak::upgrade)
        .ok_or_else(|| anyhow::anyhow!("tool registry is not ready"))?;
    let result = tokio::runtime::Handle::current()
        .block_on(async { registry.dispatch_internal(name, &args).await });
    result
        .map(|output| output.text().to_string())
        .map_err(|error| anyhow::anyhow!("tool {name} failed: {error:#}"))
}

async fn run_command(
    cwd: &Path,
    script: &str,
    timeout: Duration,
) -> Result<(Vec<u8>, Vec<u8>, std::process::ExitStatus)> {
    let mut command = Command::new(shell_executable());
    shell_arguments(&mut command);
    command
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let (mut child, tree) = ProcessTree::spawn(&mut command)
        .with_context(|| format!("cannot start a shell in {}", display_path(cwd)))?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| anyhow::anyhow!("failed to open shell stdin"))?;
    let write = async {
        stdin.write_all(script.as_bytes()).await?;
        stdin.shutdown().await
    };
    write
        .await
        .with_context(|| "failed to send the command to the shell")?;
    drop(stdin);

    let wait = async {
        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow::anyhow!("failed to open shell stdout"))?;
        let mut stderr = child
            .stderr
            .take()
            .ok_or_else(|| anyhow::anyhow!("failed to open shell stderr"))?;
        let stdout = async {
            let mut bytes = Vec::new();
            stdout.read_to_end(&mut bytes).await?;
            Ok::<_, std::io::Error>(bytes)
        };
        let stderr = async {
            let mut bytes = Vec::new();
            stderr.read_to_end(&mut bytes).await?;
            Ok::<_, std::io::Error>(bytes)
        };
        let status = child.wait();
        let (stdout, stderr, status) = tokio::join!(stdout, stderr, status);
        Ok::<_, anyhow::Error>((stdout?, stderr?, status?))
    };
    match tokio::time::timeout(timeout, wait).await {
        Ok(result) => {
            drop(tree);
            result
        }
        Err(_) => {
            tree.terminate();
            let _ = child.wait().await;
            bail!("bash command timed out after {}s", timeout.as_secs_f32());
        }
    }
}

#[cfg(unix)]
fn shell_executable() -> &'static str {
    "bash"
}

#[cfg(windows)]
fn shell_executable() -> &'static str {
    "powershell"
}

#[cfg(unix)]
fn shell_arguments(command: &mut Command) {
    command.args(["--noprofile", "--norc"]);
}

#[cfg(windows)]
fn shell_arguments(command: &mut Command) {
    command.args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command", "-"]);
}

fn truncate_output(mut output: String) -> String {
    if output.len() <= MAX_OUTPUT_BYTES {
        return output;
    }
    let mut head = MAX_OUTPUT_BYTES * 3 / 4;
    while head > 0 && !output.is_char_boundary(head) {
        head -= 1;
    }
    let mut tail_start = output.len() - (MAX_OUTPUT_BYTES - head);
    while tail_start < output.len() && !output.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    let mut truncated = output[..head].to_string();
    truncated.push_str("\n…[output truncated]…\n");
    truncated.push_str(&output[tail_start..]);
    output.clear();
    truncated
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[tokio::test]
    async fn read_write_and_edit_round_trip() {
        let directory = tempfile::tempdir().unwrap();
        let write = WriteTool::new(directory.path());
        write
            .execute(&json!({"path": "notes/todo.txt", "content": "alpha\nbeta\n"}))
            .await
            .unwrap();

        let read = ReadTool::new(directory.path());
        let output = read
            .execute(&json!({"path": "notes/todo.txt", "offset": 2, "limit": 1}))
            .await
            .unwrap();
        assert!(output.text().contains("beta"));
        assert!(!output.text().contains("alpha"));

        let edit = EditTool::new(directory.path());
        edit.execute(&json!({"path": "notes/todo.txt", "old_text": "beta", "new_text": "gamma"}))
            .await
            .unwrap();
        assert_eq!(
            fs::read_to_string(directory.path().join("notes/todo.txt"))
                .await
                .unwrap(),
            "alpha\ngamma\n"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bash_returns_output_and_exit_code() {
        let directory = tempfile::tempdir().unwrap();
        let bash = BashTool::new(directory.path());
        let output = bash
            .execute(&json!({"command": "printf 'hello\\n'; exit 3"}))
            .await
            .unwrap();
        assert!(output.text().contains("exit_code: 3"));
        assert!(output.text().contains("hello"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bash_runs_in_the_requested_directory() {
        let directory = tempfile::tempdir().unwrap();
        fs::create_dir(directory.path().join("sub")).await.unwrap();
        fs::write(directory.path().join("sub/marker.txt"), "found\n")
            .await
            .unwrap();
        let bash = BashTool::new(directory.path());
        let output = bash
            .execute(&json!({"command": "cat marker.txt", "cwd": "sub"}))
            .await
            .unwrap();
        assert!(output.text().contains("found"));
    }

    struct EchoTool;

    #[async_trait]
    impl ModelTool for EchoTool {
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

    #[tokio::test(flavor = "multi_thread")]
    async fn code_exec_runs_a_script_and_returns_only_script_output() {
        let mut registry = ModelToolRegistry::new();
        registry.register(EchoTool).unwrap();
        let registry = Arc::new(registry);
        let tool = CodeExecTool::new();
        tool.bind(Arc::downgrade(&registry));
        let result = tool
            .execute(&json!({
                "code": r#"const out = tool("echo", {"text":"hi"}); text(out);"#
            }))
            .await
            .unwrap();
        assert!(result.text().contains("echo:hi"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn code_exec_renders_nested_maps_as_json() {
        let mut registry = ModelToolRegistry::new();
        registry.register(EchoTool).unwrap();
        let registry = Arc::new(registry);
        let tool = CodeExecTool::new();
        tool.bind(Arc::downgrade(&registry));
        let result = tool
            .execute(&json!({
                "code": r#"const value = {a: 1, b: [true, "x"]}; text(JSON.stringify(value));"#
            }))
            .await
            .unwrap();
        assert_eq!(result.text(), r#"{"a":1,"b":[true,"x"]}"#);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn code_exec_supports_javascript_return_and_print() {
        let mut registry = ModelToolRegistry::new();
        registry.register(EchoTool).unwrap();
        let registry = Arc::new(registry);
        let tool = CodeExecTool::new();
        tool.bind(Arc::downgrade(&registry));
        let result = tool
            .execute(&json!({
                "code": "print(\"hello\"); return {ok: true};"
            }))
            .await
            .unwrap();
        assert_eq!(result.text(), "hello\n{\"ok\":true}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn tool_search_is_shared_by_direct_calls_and_scripts() {
        let mut registry = ModelToolRegistry::new();
        registry.register(EchoTool).unwrap();
        registry.register(McpStubTool).unwrap();
        let search = super::super::tool_search::ToolSearchTool::new();
        registry.register(search.clone()).unwrap();
        let registry = Arc::new(registry);
        search.bind(Arc::downgrade(&registry));
        registry.select(Some(&["echo".to_string()])).unwrap();

        let direct = search.execute(&json!({"query": "echo"})).await.unwrap();
        assert!(direct.text().contains("text: string"));
        assert!(!direct.text().contains("Stub MCP"));

        let code = CodeExecTool::new();
        code.bind(Arc::downgrade(&registry));
        let scripted = code
            .execute(&json!({"code": "text(tool_search(\"echo\"));"}))
            .await
            .unwrap();
        assert_eq!(scripted.text(), direct.text());
    }

    struct McpStubTool;

    #[async_trait]
    impl ModelTool for McpStubTool {
        fn descriptor(&self) -> ModelToolDescriptor {
            ModelToolDescriptor {
                name: "mcp".to_string(),
                description: "Stub MCP module.".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {"op": {"type": "string"}},
                    "required": ["op"],
                    "additionalProperties": false
                }),
            }
        }

        async fn execute(&self, arguments: &Value) -> Result<ModelToolOutput> {
            let output = match arguments["op"].as_str() {
                Some("list_servers") => json!({
                    "untrusted": true,
                    "servers": [{"name": "docs", "description": "Documentation"}]
                }),
                Some("call") => json!({
                    "untrusted": true,
                    "server": "docs",
                    "tool": "search",
                    "result": {"content": [{"type": "text", "text": "mcp-result"}], "isError": false}
                }),
                other => panic!("unexpected MCP operation: {other:?}"),
            };
            Ok(output.to_string().into())
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn code_exec_can_call_script_only_mcp_tools() {
        let mut registry = ModelToolRegistry::new();
        registry.register(McpStubTool).unwrap();
        let tool = CodeExecTool::new();
        registry.register(tool.clone()).unwrap();
        let registry = Arc::new(registry);
        tool.bind(Arc::downgrade(&registry));
        registry.select(Some(&["code_exec".to_string()])).unwrap();

        assert!(
            registry
                .dispatch("mcp", &json!({"op": "list_servers"}))
                .await
                .is_err()
        );
        let result = tool
            .execute(
                &json!({"code": "const servers = mcp.list_servers(); const called = mcp.call_tool(\"docs\", \"search\", {}); text(servers.servers[0].name); text(called.result.content[0].text);"}),
            )
            .await
            .unwrap();
        assert!(result.text().contains("docs"));
        assert!(result.text().contains("mcp-result"));
    }
}
