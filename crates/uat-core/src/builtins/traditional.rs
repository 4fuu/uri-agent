#[cfg(feature = "agent")]
use super::collaboration::{self, CollaborationState};
#[cfg(feature = "agent")]
use super::context::{self, ContextSearchMode, ContextState, HistorySearchArgs, UserSearchArgs};
use super::grep;
#[cfg(feature = "code-exec")]
use super::tool_search::describe_catalog;
use super::{EditableText, atomic_write, normalize_line_endings, resolve_path};
use crate::environment::display_path;
use crate::image_processing::{ImageKind, PreparedImage, image_note, prepare_image};
use crate::plugin::{
    ModelTool, ModelToolDescriptor, ModelToolOutput, Plugin, PluginDownloads, PluginHost,
};
#[cfg(feature = "code-exec")]
use crate::plugin::{ModelToolRegistry, ToolCatalog, ToolCatalogCall};
use crate::process::ProcessTree;
#[cfg(feature = "retrieval")]
use crate::retrieval::SearchMode;
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Stdio;
#[cfg(feature = "code-exec")]
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;
use tokio::fs;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
#[cfg(feature = "code-exec")]
use tokio::sync::mpsc::UnboundedSender;
#[cfg(feature = "code-exec")]
use tokio_util::sync::CancellationToken;

const DEFAULT_READ_LIMIT: usize = 400;
const MAX_READ_LIMIT: usize = 2_000;
const DEFAULT_BASH_TIMEOUT_MS: u64 = 120_000;
const MAX_BASH_TIMEOUT_MS: u64 = 600_000;
const MAX_OUTPUT_BYTES: usize = 64 * 1024;

/// Traditional coding tools for the simple mode. They operate on the same
/// working directory and process boundary as the rest of the session.
pub(crate) struct TraditionalToolsPlugin {
    cwd: PathBuf,
    sanitize_environment: bool,
}

impl TraditionalToolsPlugin {
    pub(crate) fn new(cwd: &Path) -> Self {
        Self {
            cwd: cwd.to_path_buf(),
            sanitize_environment: false,
        }
    }

    #[cfg(feature = "serve")]
    pub(super) fn new_sanitized(cwd: &Path) -> Self {
        Self {
            cwd: cwd.to_path_buf(),
            sanitize_environment: true,
        }
    }
}

impl Plugin for TraditionalToolsPlugin {
    fn model_tool_descriptors(&self) -> Vec<ModelToolDescriptor> {
        vec![
            ReadTool::new(&self.cwd).descriptor(),
            WriteTool::new(&self.cwd).descriptor(),
            EditTool::new(&self.cwd).descriptor(),
            BashTool::new(&self.cwd, self.sanitize_environment).descriptor(),
            search_descriptor(SearchToolKind::Grep),
            #[cfg(feature = "retrieval")]
            search_descriptor(SearchToolKind::Semantic),
        ]
    }

    fn register(&self, host: &mut PluginHost<'_>) -> Result<()> {
        host.model_tools.register(ReadTool::new(&self.cwd))?;
        host.model_tools.register(WriteTool::new(&self.cwd))?;
        host.model_tools.register(EditTool::new(&self.cwd))?;
        host.model_tools
            .register(BashTool::new(&self.cwd, self.sanitize_environment))?;
        let downloads = host.downloads()?;
        host.model_tools
            .register(SearchTool::grep(&self.cwd, downloads.clone()))?;
        #[cfg(feature = "retrieval")]
        host.model_tools
            .register(SearchTool::semantic_search(&self.cwd, downloads))?;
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

/// Arguments and output formatting shared by `read` and hosts with custom file access.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadArguments {
    path: String,
    offset: Option<usize>,
    limit: Option<usize>,
}

#[async_trait]
impl ModelTool for ReadTool {
    fn descriptor(&self) -> ModelToolDescriptor {
        ModelToolDescriptor {
            name: "read".to_string(),
            description: "Read a text file or an image.".to_string(),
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
        let arguments = ReadArguments::parse(arguments)?;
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
        let content = fs::read(&path)
            .await
            .with_context(|| format!("cannot read {}", display_path(&path)))?;
        arguments.output(&path, content)
    }
}

impl ReadArguments {
    pub fn parse(arguments: &Value) -> Result<Self> {
        let arguments: Self =
            serde_json::from_value(arguments.clone()).context("invalid read tool arguments")?;
        if arguments.path.trim().is_empty() {
            bail!("read path cannot be empty");
        }
        if arguments.path.starts_with("mcp://") {
            bail!(
                "read only handles workspace files and images; use code_exec with server.resources.get(uri) for an MCP resource"
            );
        }
        Ok(arguments)
    }

    pub fn path(&self) -> &str {
        &self.path
    }

    /// Render bytes from a checked file. The resolved path is used only for display.
    pub fn output(&self, path: &Path, content: Vec<u8>) -> Result<ModelToolOutput> {
        let display = display_path(path);
        if ImageKind::detect(&content).is_some() {
            if self.offset.is_some() || self.limit.is_some() {
                bail!("read offset and limit are not supported for images");
            }
            let prepared = prepare_image(&content, None)
                .with_context(|| format!("cannot read image {display}"))?;
            return Ok(image_output(&display, prepared));
        }
        let content = String::from_utf8(content)
            .with_context(|| format!("cannot read {display} as UTF-8 text"))?;
        Ok(read_text_page(&display, &content, self.offset, self.limit).into())
    }
}

fn image_output(display: &str, prepared: PreparedImage) -> ModelToolOutput {
    let note = image_note(display, &prepared);
    ModelToolOutput::with_images(note, vec![prepared.image])
}

fn read_text_page(
    display: &str,
    content: &str,
    offset: Option<usize>,
    limit: Option<usize>,
) -> String {
    let lines = content.lines().collect::<Vec<_>>();
    let total = lines.len();
    let offset = offset.unwrap_or(1).max(1);
    let limit = limit.unwrap_or(DEFAULT_READ_LIMIT).clamp(1, MAX_READ_LIMIT);
    let start = offset.saturating_sub(1).min(total);
    let end = start.saturating_add(limit).min(total);
    let mut output = format!(
        "{display} (lines {}-{} of {total})\n",
        if total == 0 { 0 } else { start + 1 },
        end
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
    output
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

const MAX_WRITE_BINARY_BYTES: usize = 32 * 1024 * 1024;

#[derive(Clone)]
pub(super) struct WriteBinaryTool {
    cwd: PathBuf,
}

impl WriteBinaryTool {
    pub(crate) fn new(cwd: &Path) -> Self {
        Self {
            cwd: cwd.to_path_buf(),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteBinaryArguments {
    path: String,
    data: String,
}

#[async_trait]
impl ModelTool for WriteBinaryTool {
    fn descriptor(&self) -> ModelToolDescriptor {
        ModelToolDescriptor {
            name: "write_binary".to_string(),
            description: "Write base64 data to a file atomically, creating parent directories. Use from code_exec to save binary tool output such as an MCP resource. Relative paths resolve from the startup working directory.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "File path."},
                    "data": {"type": "string", "description": "Base64-encoded bytes."}
                },
                "required": ["path", "data"],
                "additionalProperties": false
            }),
        }
    }

    async fn execute(&self, arguments: &Value) -> Result<ModelToolOutput> {
        let arguments: WriteBinaryArguments = serde_json::from_value(arguments.clone())
            .context("invalid write_binary tool arguments")?;
        if arguments.path.trim().is_empty() {
            bail!("write_binary path cannot be empty");
        }
        if arguments.data.len() > MAX_WRITE_BINARY_BYTES.div_ceil(3) * 4 {
            bail!(
                "write_binary data is above the {} MiB limit",
                MAX_WRITE_BINARY_BYTES / (1024 * 1024)
            );
        }
        let bytes = BASE64
            .decode(&arguments.data)
            .context("write_binary data is not valid base64")?;
        if bytes.len() > MAX_WRITE_BINARY_BYTES {
            bail!(
                "write_binary data is above the {} MiB limit",
                MAX_WRITE_BINARY_BYTES / (1024 * 1024)
            );
        }
        let path = resolve_path(&self.cwd, &arguments.path)?;
        if fs::symlink_metadata(&path)
            .await
            .map(|metadata| metadata.file_type().is_symlink())
            .unwrap_or(false)
        {
            bail!(
                "write_binary paths cannot be symbolic links: {}",
                display_path(&path)
            );
        }
        if fs::metadata(&path)
            .await
            .is_ok_and(|metadata| metadata.is_dir())
        {
            bail!("write_binary path is a directory: {}", display_path(&path));
        }
        atomic_write(&path, &bytes).await?;
        Ok(json!({
            "path": display_path(&path),
            "bytes": bytes.len(),
        })
        .to_string()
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
    sanitize_environment: bool,
    sdk_executable: Option<PathBuf>,
}

/// Use the SDK's Unix supervisor or the absolute Windows PowerShell executable.
pub fn guarded_bash_tool(cwd: &Path, executable: PathBuf) -> impl ModelTool + use<> {
    BashTool {
        sdk_executable: Some(executable),
        ..BashTool::new(cwd, true)
    }
}

impl BashTool {
    fn new(cwd: &Path, sanitize_environment: bool) -> Self {
        Self {
            cwd: cwd.to_path_buf(),
            sanitize_environment,
            sdk_executable: None,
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
        let (stdout, stderr, status) = run_command(&cwd, &arguments.command, timeout, self).await?;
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

#[derive(Clone, Copy)]
enum SearchToolKind {
    Grep,
    #[cfg(feature = "retrieval")]
    Semantic,
}

fn search_descriptor(kind: SearchToolKind) -> ModelToolDescriptor {
    match kind {
        SearchToolKind::Grep => ModelToolDescriptor {
            name: "grep".to_string(),
            description: "Search file contents with ripgrep. Use for known strings, symbols, or regular expressions; results are `path:line:text` lines. Relative roots resolve from the startup working directory.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "String or regular expression to find."},
                    "root": {"type": "string", "description": "Project-relative or absolute file/directory root. Default the startup directory."},
                    "glob": {"type": "string", "description": "Optional ripgrep-style glob filter."},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 2000, "description": "Maximum matching lines. Default 200."}
                },
                "required": ["query"],
                "additionalProperties": false
            }),
        },
        #[cfg(feature = "retrieval")]
        SearchToolKind::Semantic => ModelToolDescriptor {
            name: "semantic_search".to_string(),
            description: "Search readable text files by concept, including code, documentation, and configuration. Uses local hybrid retrieval and returns ranked fragments. Binary, non-UTF-8, and files larger than 1 MiB are skipped. Relative roots resolve from the startup working directory.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "Natural-language description of the content or behavior to find."},
                    "root": {"type": "string", "description": "Project-relative or absolute file/directory root. Default the startup directory."},
                    "glob": {"type": "string", "description": "Optional ripgrep-style glob filter."},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 50, "description": "Maximum ranked fragments. Default 7."}
                },
                "required": ["query"],
                "additionalProperties": false
            }),
        },
    }
}

#[derive(Clone)]
struct SearchTool {
    cwd: PathBuf,
    downloads: PluginDownloads,
    kind: SearchToolKind,
}

impl SearchTool {
    fn grep(cwd: &Path, downloads: PluginDownloads) -> Self {
        Self {
            cwd: cwd.to_path_buf(),
            downloads,
            kind: SearchToolKind::Grep,
        }
    }

    #[cfg(feature = "retrieval")]
    fn semantic_search(cwd: &Path, downloads: PluginDownloads) -> Self {
        Self {
            cwd: cwd.to_path_buf(),
            downloads,
            kind: SearchToolKind::Semantic,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchArguments {
    query: String,
    root: Option<String>,
    glob: Option<String>,
    limit: Option<usize>,
}

#[async_trait]
impl ModelTool for SearchTool {
    fn descriptor(&self) -> ModelToolDescriptor {
        search_descriptor(self.kind)
    }

    async fn execute(&self, arguments: &Value) -> Result<ModelToolOutput> {
        let tool = match self.kind {
            SearchToolKind::Grep => "grep",
            #[cfg(feature = "retrieval")]
            SearchToolKind::Semantic => "semantic_search",
        };
        let arguments: SearchArguments = serde_json::from_value(arguments.clone())
            .with_context(|| format!("invalid {tool} tool arguments"))?;
        if arguments.query.trim().is_empty() {
            bail!("{tool} query cannot be empty");
        }
        let root = arguments.root.as_deref().unwrap_or_default();
        match self.kind {
            SearchToolKind::Grep => grep::exact_search(
                &self.downloads,
                &self.cwd,
                root,
                &arguments.query,
                arguments.glob.as_deref(),
                arguments.limit,
            )
            .await
            .map(Into::into),
            #[cfg(feature = "retrieval")]
            SearchToolKind::Semantic => grep::semantic_search(
                &self.cwd,
                root,
                &arguments.query,
                SearchMode::Hybrid,
                arguments.glob.as_deref(),
                arguments.limit,
            )
            .await
            .map(Into::into),
        }
    }
}

#[cfg(feature = "agent")]
#[derive(Clone, Copy)]
enum NotesOperation {
    List,
    Read,
    Add,
    Replace,
    Delete,
}

#[cfg(feature = "agent")]
impl NotesOperation {
    fn name(self) -> &'static str {
        match self {
            Self::List => "notes_list",
            Self::Read => "notes_read",
            Self::Add => "notes_add",
            Self::Replace => "notes_replace",
            Self::Delete => "notes_delete",
        }
    }
}

#[cfg(feature = "agent")]
#[derive(Clone)]
pub(crate) struct NotesTool {
    state: ContextState,
    op: NotesOperation,
}

#[cfg(feature = "agent")]
impl NotesTool {
    pub(crate) fn list(state: ContextState) -> Self {
        Self {
            state,
            op: NotesOperation::List,
        }
    }

    pub(crate) fn read(state: ContextState) -> Self {
        Self {
            state,
            op: NotesOperation::Read,
        }
    }

    pub(crate) fn add(state: ContextState) -> Self {
        Self {
            state,
            op: NotesOperation::Add,
        }
    }

    pub(crate) fn replace(state: ContextState) -> Self {
        Self {
            state,
            op: NotesOperation::Replace,
        }
    }

    pub(crate) fn delete(state: ContextState) -> Self {
        Self {
            state,
            op: NotesOperation::Delete,
        }
    }
}

#[cfg(feature = "agent")]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NotesArguments {
    id: Option<String>,
    title: Option<String>,
    content: Option<String>,
    offset: Option<usize>,
    limit: Option<usize>,
}

#[cfg(feature = "agent")]
#[async_trait]
impl ModelTool for NotesTool {
    fn descriptor(&self) -> ModelToolDescriptor {
        let (description, properties, required) = match self.op {
            NotesOperation::List => (
                "List this session's durable working notes, returning each note's ID, title, and size.",
                json!({}),
                json!([]),
            ),
            NotesOperation::Read => (
                "Read one durable session note by ID, with optional character pagination.",
                json!({
                    "id": {"type": "string", "description": "Note ID returned by notes_list."},
                    "offset": {"type": "integer", "minimum": 0, "description": "Zero-based character offset. Default 0."},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 7000, "description": "Maximum characters to return. Default 7000."}
                }),
                json!(["id"]),
            ),
            NotesOperation::Add => (
                "Add a durable working note to this session.",
                json!({
                    "title": {"type": "string", "description": "Single-line title, at most 120 characters."},
                    "content": {"type": "string", "description": "Complete note body."}
                }),
                json!(["title", "content"]),
            ),
            NotesOperation::Replace => (
                "Replace the title and body of one durable session note.",
                json!({
                    "id": {"type": "string", "description": "Note ID returned by notes_list."},
                    "title": {"type": "string", "description": "Single-line replacement title, at most 120 characters."},
                    "content": {"type": "string", "description": "Complete replacement body."}
                }),
                json!(["id", "title", "content"]),
            ),
            NotesOperation::Delete => (
                "Delete one durable session note by ID.",
                json!({
                    "id": {"type": "string", "description": "Note ID returned by notes_list."}
                }),
                json!(["id"]),
            ),
        };
        ModelToolDescriptor {
            name: self.op.name().to_string(),
            description: description.to_string(),
            parameters: json!({
                "type": "object",
                "properties": properties,
                "required": required,
                "additionalProperties": false
            }),
        }
    }

    async fn execute(&self, arguments: &Value) -> Result<ModelToolOutput> {
        let arguments: NotesArguments = serde_json::from_value(arguments.clone())
            .with_context(|| format!("invalid {} tool arguments", self.op.name()))?;
        let result = match self.op {
            NotesOperation::List => context::notes_list_tool(&self.state).await,
            NotesOperation::Read => {
                let id = required_field(arguments.id, "id", self.op.name())?;
                context::notes_read_tool(&self.state, &id, arguments.offset, arguments.limit).await
            }
            NotesOperation::Add => {
                let title = required_field(arguments.title, "title", self.op.name())?;
                let content = required_field(arguments.content, "content", self.op.name())?;
                context::notes_add_tool(&self.state, &title, &content).await
            }
            NotesOperation::Replace => {
                let id = required_field(arguments.id, "id", self.op.name())?;
                let title = required_field(arguments.title, "title", self.op.name())?;
                let content = required_field(arguments.content, "content", self.op.name())?;
                context::notes_replace_tool(&self.state, &id, &title, &content).await
            }
            NotesOperation::Delete => {
                let id = required_field(arguments.id, "id", self.op.name())?;
                context::notes_delete_tool(&self.state, &id).await
            }
        }?;
        Ok(result.into())
    }
}

#[cfg(feature = "agent")]
#[derive(Clone, Copy)]
enum ContextOperation {
    Status,
    Windows,
    Users,
    SearchUsers,
    History,
    Search,
    Around,
    Record,
    NoteRevisions,
    NoteContext,
    Rollover,
    Index,
    Reindex,
}

#[cfg(feature = "agent")]
impl ContextOperation {
    fn name(self) -> &'static str {
        match self {
            Self::Status => "context_status",
            Self::Windows => "context_windows",
            Self::Users => "context_users",
            Self::SearchUsers => "context_search_users",
            Self::History => "context_history",
            Self::Search => "context_search",
            Self::Around => "context_around",
            Self::Record => "context_record",
            Self::NoteRevisions => "context_note_revisions",
            Self::NoteContext => "context_note_context",
            Self::Rollover => "context_rollover",
            Self::Index => "context_index",
            Self::Reindex => "context_reindex",
        }
    }

    fn description(self) -> &'static str {
        match self {
            Self::Status => {
                "Report the current context window, token usage, rollover state, and notes budget."
            }
            Self::Windows => {
                "List context windows with stable record ranges and calls that read each window."
            }
            Self::Users => {
                "Read original user statements across every context window; omit before for the newest page and pass a record ID for older pages."
            }
            Self::SearchUsers => {
                "Search original user statements across every context window using exact, semantic, or hybrid retrieval."
            }
            Self::History => {
                "Read recoverable records from one context window with optional type filters and before pagination."
            }
            Self::Search => {
                "Search recoverable records across all windows or one window using exact, semantic, or hybrid retrieval."
            }
            Self::Around => {
                "Read records surrounding a stable record ID, including the anchor, with bounded before and after counts."
            }
            Self::Record => "Read one recoverable record by stable ID with character pagination.",
            Self::NoteRevisions => {
                "List a note's immutable revision metadata and anchors without exposing old bodies."
            }
            Self::NoteContext => {
                "Read records around a note revision anchor, including anchors of deleted notes."
            }
            Self::Rollover => {
                "Request a fresh context window after every tool result in the current model response is durably recorded."
            }
            Self::Index => "Report the current-session semantic history index status.",
            Self::Reindex => {
                "Rebuild the current-session semantic history index from recoverable records."
            }
        }
    }
}

#[cfg(feature = "agent")]
#[derive(Clone)]
pub(crate) struct ContextTool {
    state: ContextState,
    op: ContextOperation,
}

#[cfg(feature = "agent")]
impl ContextTool {
    pub(crate) fn status(state: ContextState) -> Self {
        Self {
            state,
            op: ContextOperation::Status,
        }
    }

    pub(crate) fn windows(state: ContextState) -> Self {
        Self {
            state,
            op: ContextOperation::Windows,
        }
    }

    pub(crate) fn users(state: ContextState) -> Self {
        Self {
            state,
            op: ContextOperation::Users,
        }
    }

    pub(crate) fn search_users(state: ContextState) -> Self {
        Self {
            state,
            op: ContextOperation::SearchUsers,
        }
    }

    pub(crate) fn history(state: ContextState) -> Self {
        Self {
            state,
            op: ContextOperation::History,
        }
    }

    pub(crate) fn search(state: ContextState) -> Self {
        Self {
            state,
            op: ContextOperation::Search,
        }
    }

    pub(crate) fn around(state: ContextState) -> Self {
        Self {
            state,
            op: ContextOperation::Around,
        }
    }

    pub(crate) fn record(state: ContextState) -> Self {
        Self {
            state,
            op: ContextOperation::Record,
        }
    }

    pub(crate) fn note_revisions(state: ContextState) -> Self {
        Self {
            state,
            op: ContextOperation::NoteRevisions,
        }
    }

    pub(crate) fn note_context(state: ContextState) -> Self {
        Self {
            state,
            op: ContextOperation::NoteContext,
        }
    }

    pub(crate) fn rollover(state: ContextState) -> Self {
        Self {
            state,
            op: ContextOperation::Rollover,
        }
    }

    pub(crate) fn index(state: ContextState) -> Self {
        Self {
            state,
            op: ContextOperation::Index,
        }
    }

    pub(crate) fn reindex(state: ContextState) -> Self {
        Self {
            state,
            op: ContextOperation::Reindex,
        }
    }
}

#[cfg(feature = "agent")]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EmptyArguments {}

#[cfg(feature = "agent")]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ContextUsersArguments {
    before: Option<String>,
    limit: Option<usize>,
}

#[cfg(feature = "agent")]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ContextSearchUsersArguments {
    query: String,
    mode: Option<String>,
    before: Option<String>,
    offset: Option<usize>,
    limit: Option<usize>,
}

#[cfg(feature = "agent")]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ContextHistoryArguments {
    window: Option<u64>,
    before: Option<String>,
    limit: Option<usize>,
    types: Option<Vec<String>>,
}

#[cfg(feature = "agent")]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ContextSearchArguments {
    query: String,
    mode: Option<String>,
    window: Option<u64>,
    types: Option<Vec<String>>,
    before: Option<String>,
    offset: Option<usize>,
    limit: Option<usize>,
}

#[cfg(feature = "agent")]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ContextAroundArguments {
    record_id: String,
    before: Option<usize>,
    after: Option<usize>,
    types: Option<Vec<String>>,
}

#[cfg(feature = "agent")]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ContextRecordArguments {
    record_id: String,
    offset: Option<usize>,
    limit: Option<usize>,
}

#[cfg(feature = "agent")]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ContextNoteArguments {
    id: String,
}

#[cfg(feature = "agent")]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ContextNoteContextArguments {
    id: String,
    revision: Option<u64>,
    before: Option<usize>,
    after: Option<usize>,
    types: Option<Vec<String>>,
}

#[cfg(feature = "agent")]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ContextRolloverArguments {
    handoff: Option<String>,
}

#[cfg(feature = "agent")]
fn context_schema(properties: Value, required: Value) -> Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false,
    })
}

#[cfg(feature = "agent")]
fn context_types_property() -> Value {
    json!({
        "type": "array",
        "minItems": 1,
        "items": {
            "type": "string",
            "enum": ["user", "assistant", "tool_call", "tool_result", "error"]
        },
        "description": "Record types to include. Omit for every type."
    })
}

#[cfg(feature = "agent")]
fn context_mode_property() -> Value {
    json!({
        "type": "string",
        "enum": ["exact", "semantic", "hybrid"],
        "description": "Exact is case-insensitive substring search; semantic and hybrid rank indexed records. Default exact."
    })
}

#[cfg(feature = "agent")]
#[async_trait]
impl ModelTool for ContextTool {
    fn descriptor(&self) -> ModelToolDescriptor {
        let properties = match self.op {
            ContextOperation::Status
            | ContextOperation::Windows
            | ContextOperation::Index
            | ContextOperation::Reindex => json!({}),
            ContextOperation::Users => json!({
                "before": {"type": "string", "description": "Return records older than this stable record ID, such as r42."},
                "limit": {"type": "integer", "minimum": 1, "maximum": 50, "description": "Maximum records. Default 20."}
            }),
            ContextOperation::SearchUsers => json!({
                "query": {"type": "string", "description": "Search text, at most 500 characters."},
                "mode": context_mode_property(),
                "before": {"type": "string", "description": "Exact-search cursor: return matches older than this record ID."},
                "offset": {"type": "integer", "minimum": 0, "description": "Ranked-search offset."},
                "limit": {"type": "integer", "minimum": 1, "maximum": 50, "description": "Maximum records. Default 20."}
            }),
            ContextOperation::History => json!({
                "window": {"type": "integer", "minimum": 1, "description": "Window ID from context.windows(). Default the current window."},
                "before": {"type": "string", "description": "Return records older than this stable record ID."},
                "limit": {"type": "integer", "minimum": 1, "maximum": 50, "description": "Maximum records. Default 20."},
                "types": context_types_property()
            }),
            ContextOperation::Search => json!({
                "query": {"type": "string", "description": "Search text, at most 500 characters."},
                "mode": context_mode_property(),
                "window": {"type": "integer", "minimum": 1, "description": "Optional window ID from context.windows()."},
                "types": context_types_property(),
                "before": {"type": "string", "description": "Exact-search cursor: return matches older than this record ID."},
                "offset": {"type": "integer", "minimum": 0, "description": "Ranked-search offset."},
                "limit": {"type": "integer", "minimum": 1, "maximum": 50, "description": "Maximum records. Default 20."}
            }),
            ContextOperation::Around => json!({
                "record_id": {"type": "string", "description": "Stable anchor record ID, such as r42."},
                "before": {"type": "integer", "minimum": 0, "description": "Records before the anchor. Default 10."},
                "after": {"type": "integer", "minimum": 0, "description": "Records after the anchor. Default 10."},
                "types": context_types_property()
            }),
            ContextOperation::Record => json!({
                "record_id": {"type": "string", "description": "Stable record ID, such as r42."},
                "offset": {"type": "integer", "minimum": 0, "description": "Zero-based character offset. Default 0."},
                "limit": {"type": "integer", "minimum": 1, "maximum": 7000, "description": "Maximum characters. Default 6000."}
            }),
            ContextOperation::NoteRevisions => json!({
                "id": {"type": "string", "description": "Note ID from notes_list, such as n001."}
            }),
            ContextOperation::NoteContext => json!({
                "id": {"type": "string", "description": "Note ID from notes_list, such as n001."},
                "revision": {"type": "integer", "minimum": 1, "description": "Revision from context.note_revisions(). Default the latest."},
                "before": {"type": "integer", "minimum": 0, "description": "Records before the anchor. Default 10."},
                "after": {"type": "integer", "minimum": 0, "description": "Records after the anchor. Default 10."},
                "types": context_types_property()
            }),
            ContextOperation::Rollover => json!({
                "handoff": {"type": "string", "description": "Optional untrusted handoff, at most 4096 estimated tokens after JSON serialization and XML escaping."}
            }),
        };
        let required = match self.op {
            ContextOperation::SearchUsers => json!(["query"]),
            ContextOperation::Search => json!(["query"]),
            ContextOperation::Around | ContextOperation::Record => json!(["record_id"]),
            ContextOperation::NoteRevisions | ContextOperation::NoteContext => json!(["id"]),
            _ => json!([]),
        };
        ModelToolDescriptor {
            name: self.op.name().to_string(),
            description: self.op.description().to_string(),
            parameters: context_schema(properties, required),
        }
    }

    async fn execute(&self, arguments: &Value) -> Result<ModelToolOutput> {
        let output = match self.op {
            ContextOperation::Status => {
                let _: EmptyArguments = serde_json::from_value(arguments.clone())
                    .context("invalid context.status arguments")?;
                context::status_tool(&self.state).await?
            }
            ContextOperation::Windows => {
                let _: EmptyArguments = serde_json::from_value(arguments.clone())
                    .context("invalid context.windows arguments")?;
                context::windows_tool(&self.state).await?
            }
            ContextOperation::Users => {
                let args: ContextUsersArguments = serde_json::from_value(arguments.clone())
                    .context("invalid context.users arguments")?;
                context::users_tool(&self.state, args.before.as_deref(), args.limit).await?
            }
            ContextOperation::SearchUsers => {
                let args: ContextSearchUsersArguments =
                    serde_json::from_value(arguments.clone())
                        .context("invalid context.search_users arguments")?;
                context::search_users_tool(
                    &self.state,
                    &UserSearchArgs {
                        query: &args.query,
                        mode: ContextSearchMode::parse(args.mode.as_deref())?,
                        before: args.before.as_deref(),
                        offset: args.offset,
                        limit: args.limit,
                    },
                )
                .await?
            }
            ContextOperation::History => {
                let args: ContextHistoryArguments = serde_json::from_value(arguments.clone())
                    .context("invalid context.history arguments")?;
                context::history_tool(
                    &self.state,
                    args.window,
                    args.before.as_deref(),
                    args.limit,
                    args.types,
                )
                .await?
            }
            ContextOperation::Search => {
                let args: ContextSearchArguments = serde_json::from_value(arguments.clone())
                    .context("invalid context.search arguments")?;
                context::search_tool(
                    &self.state,
                    &HistorySearchArgs {
                        query: &args.query,
                        mode: ContextSearchMode::parse(args.mode.as_deref())?,
                        window: args.window,
                        types: args.types,
                        before: args.before.as_deref(),
                        offset: args.offset,
                        limit: args.limit,
                    },
                )
                .await?
            }
            ContextOperation::Around => {
                let args: ContextAroundArguments = serde_json::from_value(arguments.clone())
                    .context("invalid context.around arguments")?;
                context::around_tool(
                    &self.state,
                    &args.record_id,
                    args.before,
                    args.after,
                    args.types,
                )
                .await?
            }
            ContextOperation::Record => {
                let args: ContextRecordArguments = serde_json::from_value(arguments.clone())
                    .context("invalid context.record arguments")?;
                context::record_tool(&self.state, &args.record_id, args.offset, args.limit).await?
            }
            ContextOperation::NoteRevisions => {
                let args: ContextNoteArguments = serde_json::from_value(arguments.clone())
                    .context("invalid context.note_revisions arguments")?;
                context::note_revisions_tool(&self.state, &args.id).await?
            }
            ContextOperation::NoteContext => {
                let args: ContextNoteContextArguments =
                    serde_json::from_value(arguments.clone())
                        .context("invalid context.note_context arguments")?;
                context::note_context_tool(
                    &self.state,
                    &args.id,
                    args.revision,
                    args.before,
                    args.after,
                    args.types,
                )
                .await?
            }
            ContextOperation::Rollover => {
                let args: ContextRolloverArguments = serde_json::from_value(arguments.clone())
                    .context("invalid context.rollover arguments")?;
                context::rollover_tool(&self.state, args.handoff.as_deref()).await?
            }
            ContextOperation::Index => {
                let _: EmptyArguments = serde_json::from_value(arguments.clone())
                    .context("invalid context.index arguments")?;
                context::index_tool(&self.state, false).await?
            }
            ContextOperation::Reindex => {
                let _: EmptyArguments = serde_json::from_value(arguments.clone())
                    .context("invalid context.reindex arguments")?;
                context::index_tool(&self.state, true).await?
            }
        };
        Ok(output.into())
    }
}

#[cfg(feature = "agent")]
fn required_field(value: Option<String>, field: &str, tool: &str) -> Result<String> {
    value.ok_or_else(|| anyhow::anyhow!("{tool} requires `{field}`"))
}

#[cfg(feature = "agent")]
#[derive(Clone, Copy)]
enum SessionOperation {
    Send,
    List,
    Name,
    Archive,
    Restore,
}

#[cfg(feature = "agent")]
impl SessionOperation {
    fn name(self) -> &'static str {
        match self {
            Self::Send => "session_send",
            Self::List => "session_list",
            Self::Name => "session_set_name",
            Self::Archive => "session_archive",
            Self::Restore => "session_restore",
        }
    }

    fn module_call(self) -> &'static str {
        match self {
            Self::Send => "sessions.send",
            Self::List => "sessions.list",
            Self::Name => "sessions.set_name",
            Self::Archive => "sessions.archive",
            Self::Restore => "sessions.restore",
        }
    }
}

#[cfg(feature = "agent")]
#[derive(Clone)]
pub(crate) struct SessionTool {
    state: CollaborationState,
    op: SessionOperation,
}

#[cfg(feature = "agent")]
impl SessionTool {
    pub(crate) fn send(state: CollaborationState) -> Self {
        Self {
            state,
            op: SessionOperation::Send,
        }
    }

    pub(crate) fn list(state: CollaborationState) -> Self {
        Self {
            state,
            op: SessionOperation::List,
        }
    }

    pub(crate) fn set_name(state: CollaborationState) -> Self {
        Self {
            state,
            op: SessionOperation::Name,
        }
    }

    pub(crate) fn archive(state: CollaborationState) -> Self {
        Self {
            state,
            op: SessionOperation::Archive,
        }
    }

    pub(crate) fn restore(state: CollaborationState) -> Self {
        Self {
            state,
            op: SessionOperation::Restore,
        }
    }
}

#[cfg(feature = "agent")]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionArguments {
    target: Option<String>,
    message: Option<String>,
    name: Option<String>,
    delivery: Option<String>,
    reply: Option<String>,
    in_reply_to: Option<String>,
}

#[cfg(feature = "agent")]
#[async_trait]
impl ModelTool for SessionTool {
    fn descriptor(&self) -> ModelToolDescriptor {
        let (description, properties, required) = match self.op {
            SessionOperation::Send => (
                "Send a text message to another online session in this process. Delivery defaults to `queue`; use `steer` to inject at the target's next model boundary.",
                json!({
                    "target": {"type": "string", "description": "Online session name or stable session ID."},
                    "message": {"type": "string", "description": "Message body."},
                    "delivery": {"type": "string", "enum": ["queue", "steer"], "description": "Delivery mode. Default queue."},
                    "reply": {"type": "string", "enum": ["none", "requested"], "description": "Whether to request a reply. Default none."},
                    "in_reply_to": {"type": "string", "description": "Optional session message ID being answered."}
                }),
                json!(["target", "message"]),
            ),
            SessionOperation::List => (
                "List online sessions in this process that can receive messages.",
                json!({}),
                json!([]),
            ),
            SessionOperation::Name => (
                "Assign a stable human-readable name to this session so other online sessions in this process can target it.",
                json!({
                    "name": {"type": "string", "description": "New session name."}
                }),
                json!(["name"]),
            ),
            SessionOperation::Archive => (
                "Archive a session only when the user explicitly asks. Omit target to archive the current session; UAT stops the script and ends the current turn immediately after this call. Another target must be an idle session in this process. Archiving preserves the transcript, notes, context, and pending input, but removes the session from the online list and rejects new messages.",
                json!({
                    "target": {"type": "string", "description": "Optional session name or stable session ID. Defaults to the current session."}
                }),
                json!([]),
            ),
            SessionOperation::Restore => (
                "Restore another archived session only when the user explicitly asks. The required target must name or identify an open session in this process; the current session cannot be restored. Restoring preserves its data and resumes pending input.",
                json!({
                    "target": {"type": "string", "description": "Required name or stable session ID of another open session in this process."}
                }),
                json!(["target"]),
            ),
        };
        ModelToolDescriptor {
            name: self.op.name().to_string(),
            description: description.to_string(),
            parameters: json!({
                "type": "object",
                "properties": properties,
                "required": required,
                "additionalProperties": false
            }),
        }
    }

    async fn execute(&self, arguments: &Value) -> Result<ModelToolOutput> {
        let arguments: SessionArguments = serde_json::from_value(arguments.clone())
            .with_context(|| format!("invalid {} arguments", self.op.module_call()))?;
        match self.op {
            SessionOperation::List => collaboration::list_participants(&self.state)
                .await
                .map(Into::into),
            SessionOperation::Name => {
                let name = arguments
                    .name
                    .ok_or_else(|| anyhow::anyhow!("sessions.set_name requires `name`"))?;
                if name.trim().is_empty() {
                    bail!("session name cannot be empty");
                }
                collaboration::name_session(&self.state, &name)
                    .await
                    .map(Into::into)
            }
            SessionOperation::Send => {
                let target = arguments
                    .target
                    .ok_or_else(|| anyhow::anyhow!("sessions.send requires `target`"))?;
                let message = arguments
                    .message
                    .ok_or_else(|| anyhow::anyhow!("sessions.send requires `message`"))?;
                if target.trim().is_empty() {
                    bail!("sessions.send target cannot be empty");
                }
                collaboration::send_tool_message(
                    &self.state,
                    &target,
                    &message,
                    arguments.delivery.as_deref(),
                    arguments.reply.as_deref(),
                    arguments.in_reply_to.as_deref(),
                )
                .await
                .map(Into::into)
            }
            SessionOperation::Archive => {
                let (output, stop_turn) =
                    collaboration::archive_session(&self.state, arguments.target.as_deref())
                        .await?;
                Ok(ModelToolOutput::new(output).stop_turn(stop_turn))
            }
            SessionOperation::Restore => {
                let target = arguments
                    .target
                    .ok_or_else(|| anyhow::anyhow!("sessions.restore requires `target`"))?;
                if target.trim().is_empty() {
                    bail!("sessions.restore target cannot be empty");
                }
                collaboration::restore_session(&self.state, &target)
                    .await
                    .map(Into::into)
            }
        }
    }
}

#[cfg(feature = "code-exec")]
/// Runs model-written JavaScript scripts against the same tool registry. Only
/// the script's `text(...)` and `print` output and its returned value reach the
/// model.
#[derive(Clone)]
pub struct CodeExecTool {
    tools: Arc<OnceLock<Weak<ModelToolRegistry>>>,
    catalog: Arc<ToolCatalog>,
}

#[cfg(feature = "code-exec")]
impl CodeExecTool {
    pub fn new(catalog: Arc<ToolCatalog>) -> Self {
        Self {
            tools: Arc::new(OnceLock::new()),
            catalog,
        }
    }

    pub fn bind(&self, tools: Weak<ModelToolRegistry>) {
        let _ = self.tools.set(tools);
    }
}

#[cfg(feature = "code-exec")]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CodeExecArguments {
    code: String,
}

#[cfg(feature = "code-exec")]
struct ToolRequest {
    name: String,
    arguments: Value,
    reply: std::sync::mpsc::Sender<Result<ModelToolOutput, String>>,
}

#[cfg(feature = "code-exec")]
#[async_trait]
impl ModelTool for CodeExecTool {
    fn descriptor(&self) -> ModelToolDescriptor {
        ModelToolDescriptor {
            name: "code_exec".to_string(),
            description: "Run a JavaScript script that composes tool calls. Direct tools are called by name, such as `read(\"path\")` or `bash(\"command\")`. Script-only functions are native module members called as `module.function(args)`; use `tool_search(query)` to discover them and `tool_describe(\"module.function\")` for a signature. Only values passed to `text(...)`, `print`, or returned reach you; intermediate output stays inside the script. Calls run synchronously; do not use `await`. Scripts have bounded loop iterations.".to_string(),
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
        self.execute_cancellable(arguments, &CancellationToken::new())
            .await
    }

    async fn execute_cancellable(
        &self,
        arguments: &Value,
        cancel: &CancellationToken,
    ) -> Result<ModelToolOutput> {
        let arguments: CodeExecArguments = serde_json::from_value(arguments.clone())
            .context("invalid code_exec tool arguments")?;
        if arguments.code.trim().is_empty() {
            bail!("code_exec script cannot be empty");
        }
        let registry = self
            .tools
            .get()
            .and_then(Weak::upgrade)
            .context("tool registry is not ready")?;
        let catalog = self.catalog.clone();
        let (tools, mut requests) = tokio::sync::mpsc::unbounded_channel::<ToolRequest>();
        let mut script =
            tokio::task::spawn_blocking(move || evaluate_script(arguments.code, catalog, tools));
        loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => bail!("code_exec cancelled"),
                result = &mut script => return result.context("code_exec worker failed")?,
                Some(request) = requests.recv() => {
                    let dispatch = registry.dispatch_internal(&request.name, &request.arguments);
                    let result = tokio::select! {
                        _ = cancel.cancelled() => bail!("code_exec cancelled"),
                        result = crate::plugin::TOOL_CANCEL.scope(cancel.clone(), dispatch) => result,
                    };
                    let _ = request.reply.send(result.map_err(|error| format!("{error:#}")));
                }
            }
        }
    }
}

#[cfg(feature = "code-exec")]
fn evaluate_script(
    code: String,
    catalog: Arc<ToolCatalog>,
    tools: UnboundedSender<ToolRequest>,
) -> Result<ModelToolOutput> {
    let sink = Arc::new(Mutex::new(String::new()));
    let stop_output = Arc::new(Mutex::new(None::<String>));
    let mut context = boa_engine::Context::default();
    let mut limits = boa_engine::vm::RuntimeLimits::default();
    limits.set_loop_iteration_limit(5_000_000);
    limits.set_recursion_limit(512);
    context.set_runtime_limits(limits);
    register_code_exec_functions(
        &mut context,
        tools,
        catalog,
        sink.clone(),
        stop_output.clone(),
    )
    .map_err(|error| anyhow::anyhow!("cannot initialize code_exec: {error}"))?;
    let source = format!("(function() {{\n{code}\n}})()");
    let result = context.eval(boa_engine::Source::from_bytes(source.as_bytes()));
    if let Some(output) = stop_output
        .lock()
        .expect("code_exec stop-output lock poisoned")
        .take()
    {
        return Ok(ModelToolOutput::new(output).stop_turn(true));
    }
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

#[cfg(feature = "code-exec")]
#[derive(Clone, Copy)]
enum JsArgKind {
    String,
    OptionalString,
    OptionalNumber,
    #[cfg(feature = "mcp")]
    Json,
}

#[cfg(feature = "code-exec")]
struct DirectFunction {
    js_name: &'static str,
    tool_name: &'static str,
    args: &'static [(&'static str, JsArgKind)],
}

#[cfg(all(feature = "code-exec", feature = "mcp"))]
struct McpFunction {
    js_name: &'static str,
    op: &'static str,
    args: &'static [(&'static str, JsArgKind)],
}

#[cfg(feature = "code-exec")]
const DIRECT_FUNCTIONS: &[DirectFunction] = &[
    DirectFunction {
        js_name: "tool_search",
        tool_name: "tool_search",
        args: &[("query", JsArgKind::String)],
    },
    DirectFunction {
        js_name: "bash",
        tool_name: "bash",
        args: &[
            ("command", JsArgKind::String),
            ("cwd", JsArgKind::OptionalString),
            ("timeout_ms", JsArgKind::OptionalNumber),
        ],
    },
    DirectFunction {
        js_name: "read",
        tool_name: "read",
        args: &[
            ("path", JsArgKind::String),
            ("offset", JsArgKind::OptionalNumber),
            ("limit", JsArgKind::OptionalNumber),
        ],
    },
    DirectFunction {
        js_name: "write",
        tool_name: "write",
        args: &[("path", JsArgKind::String), ("content", JsArgKind::String)],
    },
    DirectFunction {
        js_name: "write_binary",
        tool_name: "write_binary",
        args: &[("path", JsArgKind::String), ("data", JsArgKind::String)],
    },
    DirectFunction {
        js_name: "edit",
        tool_name: "edit",
        args: &[
            ("path", JsArgKind::String),
            ("old_text", JsArgKind::String),
            ("new_text", JsArgKind::String),
        ],
    },
    DirectFunction {
        js_name: "grep",
        tool_name: "grep",
        args: &[
            ("query", JsArgKind::String),
            ("root", JsArgKind::OptionalString),
            ("glob", JsArgKind::OptionalString),
            ("limit", JsArgKind::OptionalNumber),
        ],
    },
    #[cfg(feature = "retrieval")]
    DirectFunction {
        js_name: "semantic_search",
        tool_name: "semantic_search",
        args: &[
            ("query", JsArgKind::String),
            ("root", JsArgKind::OptionalString),
            ("glob", JsArgKind::OptionalString),
            ("limit", JsArgKind::OptionalNumber),
        ],
    },
    DirectFunction {
        js_name: "notes_list",
        tool_name: "notes_list",
        args: &[],
    },
    DirectFunction {
        js_name: "notes_read",
        tool_name: "notes_read",
        args: &[
            ("id", JsArgKind::String),
            ("offset", JsArgKind::OptionalNumber),
            ("limit", JsArgKind::OptionalNumber),
        ],
    },
    DirectFunction {
        js_name: "notes_add",
        tool_name: "notes_add",
        args: &[("title", JsArgKind::String), ("content", JsArgKind::String)],
    },
    DirectFunction {
        js_name: "notes_replace",
        tool_name: "notes_replace",
        args: &[
            ("id", JsArgKind::String),
            ("title", JsArgKind::String),
            ("content", JsArgKind::String),
        ],
    },
    DirectFunction {
        js_name: "notes_delete",
        tool_name: "notes_delete",
        args: &[("id", JsArgKind::String)],
    },
    DirectFunction {
        js_name: "apply_patch",
        tool_name: "apply_patch",
        args: &[("patch", JsArgKind::String)],
    },
];

#[cfg(all(feature = "code-exec", not(feature = "acp")))]
pub(super) fn argument_position(tool: &str, name: &str) -> Option<usize> {
    DIRECT_FUNCTIONS
        .iter()
        .find(|function| function.tool_name == tool)?
        .args
        .iter()
        .position(|(argument, _)| *argument == name)
}

#[cfg(all(feature = "code-exec", feature = "mcp"))]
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

#[cfg(feature = "code-exec")]
macro_rules! native_function {
    ($closure:expr) => {{
        // SAFETY: closures capture only Rust-owned handles and static argument specs.
        unsafe { boa_engine::NativeFunction::from_closure($closure) }
    }};
}

#[cfg(feature = "code-exec")]
fn register_code_exec_functions(
    context: &mut boa_engine::Context,
    tools: UnboundedSender<ToolRequest>,
    catalog: Arc<ToolCatalog>,
    sink: Arc<Mutex<String>>,
    stop_output: Arc<Mutex<Option<String>>>,
) -> boa_engine::JsResult<()> {
    register_output_function(context, "text", sink.clone())?;
    register_output_function(context, "print", sink)?;
    for function in DIRECT_FUNCTIONS {
        register_direct_function(context, function, tools.clone(), stop_output.clone())?;
    }
    #[cfg(feature = "mcp")]
    for function in MCP_FUNCTIONS {
        register_mcp_function(context, function, tools.clone())?;
    }
    register_module_functions(context, tools, catalog, stop_output)?;
    #[cfg(feature = "mcp")]
    {
        let prelude = mcp_prelude();
        context.eval(boa_engine::Source::from_bytes(prelude.as_bytes()))?;
    }
    Ok(())
}

#[cfg(feature = "code-exec")]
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

#[cfg(feature = "code-exec")]
fn register_direct_function(
    context: &mut boa_engine::Context,
    function: &DirectFunction,
    tools: UnboundedSender<ToolRequest>,
    stop_output: Arc<Mutex<Option<String>>>,
) -> boa_engine::JsResult<()> {
    let js_name = function.js_name;
    let tool_name = function.tool_name;
    let spec = function.args;
    let native = native_function!(move |_this, args, context| {
        let arguments = build_arguments(args, context, spec)?;
        let output = call_tool(&tools, tool_name, arguments)
            .map_err(|error| js_error(format!("{error:#}")))?;
        tool_output_to_js(output, &stop_output)
    });
    context.register_global_builtin_callable(
        boa_engine::JsString::from(js_name),
        spec.len(),
        native,
    )
}

#[cfg(feature = "code-exec")]
fn register_module_functions(
    context: &mut boa_engine::Context,
    tools: UnboundedSender<ToolRequest>,
    catalog: Arc<ToolCatalog>,
    stop_output: Arc<Mutex<Option<String>>>,
) -> boa_engine::JsResult<()> {
    let builtin_tools = tools.clone();
    let builtin_stop = stop_output.clone();
    let builtin = native_function!(move |_this, args, context| {
        let name = js_string(
            args.first()
                .ok_or_else(|| js_error("tool name is required"))?,
            context,
        )?;
        let arguments = optional_json_argument(&args[1..], context)?;
        let output = call_tool(&builtin_tools, &name, arguments)
            .map_err(|error| js_error(format!("{error:#}")))?;
        tool_output_to_js_value(output, &builtin_stop, context)
    });
    context.register_global_builtin_callable(
        boa_engine::JsString::from("__uat_tool_value"),
        2,
        builtin,
    )?;

    #[cfg(feature = "mcp")]
    {
        let mcp_tools = tools.clone();
        let mcp_stop = stop_output.clone();
        let mcp = native_function!(move |_this, args, context| {
            let server = js_string(
                args.first()
                    .ok_or_else(|| js_error("MCP server is required"))?,
                context,
            )?;
            let tool = js_string(
                args.get(1)
                    .ok_or_else(|| js_error("MCP tool is required"))?,
                context,
            )?;
            let arguments = optional_json_argument(&args[2..], context)?;
            let output = call_tool(
                &mcp_tools,
                "mcp",
                json!({"op": "call", "server": server, "tool": tool, "arguments": arguments}),
            )
            .map_err(|error| js_error(format!("{error:#}")))?;
            tool_output_to_js_value(output, &mcp_stop, context)
        });
        context.register_global_builtin_callable(
            boa_engine::JsString::from("__uat_mcp_tool"),
            3,
            mcp,
        )?;

        let resource_tools = tools.clone();
        let resource_stop = stop_output.clone();
        let resource = native_function!(move |_this, args, context| {
            let server = js_string(
                args.first()
                    .ok_or_else(|| js_error("MCP resource server is required"))?,
                context,
            )?;
            let operation = js_string(
                args.get(1)
                    .ok_or_else(|| js_error("MCP resource operation is required"))?,
                context,
            )?;
            let mut arguments = optional_json_argument(&args[2..], context)?;
            if operation == "expand" {
                arguments = json!({
                    "op": "resource_expand",
                    "server": server,
                    "arguments": arguments,
                });
            } else {
                arguments["op"] = json!(match operation.as_str() {
                    "list" => "resource_list",
                    "templates" => "resource_templates",
                    "get" => "resource_read",
                    "subscribe" => "resource_subscribe",
                    "unsubscribe" => "resource_unsubscribe",
                    other =>
                        return Err(js_error(format!("unknown MCP resource operation {other}"))),
                });
                arguments["server"] = json!(server);
            }
            let output = call_tool(&resource_tools, "mcp", arguments)
                .map_err(|error| js_error(format!("{error:#}")))?;
            tool_output_to_js_value(output, &resource_stop, context)
        });
        context.register_global_builtin_callable(
            boa_engine::JsString::from("__uat_mcp_resource"),
            3,
            resource,
        )?;
    }
    let describe_tools = catalog.clone();
    let describe = native_function!(move |_this, args, context| {
        let name = js_string(
            args.first()
                .ok_or_else(|| js_error("tool_describe requires a name"))?,
            context,
        )?;
        let text = describe_catalog(&describe_tools, &name)
            .map_err(|error| js_error(format!("{error:#}")))?;
        Ok(boa_engine::JsValue::from(boa_engine::JsString::from(
            text.as_str(),
        )))
    });
    context.register_global_builtin_callable(
        boa_engine::JsString::from("tool_describe"),
        1,
        describe,
    )?;

    let prelude = module_prelude(&catalog);
    context.eval(boa_engine::Source::from_bytes(prelude.as_bytes()))?;
    Ok(())
}

#[cfg(feature = "code-exec")]
fn optional_json_argument(
    args: &[boa_engine::JsValue],
    context: &mut boa_engine::Context,
) -> boa_engine::JsResult<Value> {
    match args.first() {
        None => Ok(json!({})),
        Some(value) if value.is_undefined() || value.is_null() => Ok(json!({})),
        Some(value) => js_json_argument(value, context, "arguments"),
    }
}

#[cfg(feature = "code-exec")]
fn module_prelude(catalog: &ToolCatalog) -> String {
    let mut prelude = String::new();
    for entry in catalog
        .entries
        .iter()
        .filter(|entry| entry.script_only && entry.module != "mcp" && entry.module != "tools")
    {
        #[cfg(not(feature = "mcp"))]
        if !matches!(entry.call, ToolCatalogCall::Builtin { .. }) {
            continue;
        }
        let Some((module, member)) = entry.call.call().split_once('.') else {
            continue;
        };
        if member.is_empty() {
            continue;
        }
        let module = serde_json::to_string(module).unwrap_or_else(|_| "\"\"".to_string());
        let parts = member.split('.').collect::<Vec<_>>();
        let mut path = format!("globalThis[{module}]");
        prelude.push_str(&format!("{path} = {path} || {{}};\n"));
        for part in &parts[..parts.len() - 1] {
            let part = serde_json::to_string(part).unwrap_or_else(|_| "\"\"".to_string());
            prelude.push_str(&format!("{path}[{part}] = {path}[{part}] || {{}};\n"));
            path.push_str(&format!("[{part}]"));
        }
        let member = serde_json::to_string(parts.last().copied().unwrap_or_default())
            .unwrap_or_else(|_| "\"\"".to_string());
        let body = match &entry.call {
            ToolCatalogCall::Builtin { tool, .. } => format!(
                "return __uat_tool_value({}, args || {{}});",
                serde_json::to_string(tool).unwrap_or_else(|_| "\"\"".to_string())
            ),
            #[cfg(feature = "mcp")]
            ToolCatalogCall::McpTool { server, tool, .. } => format!(
                "return __uat_mcp_tool({}, {}, args || {{}});",
                serde_json::to_string(server).unwrap_or_else(|_| "\"\"".to_string()),
                serde_json::to_string(tool).unwrap_or_else(|_| "\"\"".to_string())
            ),
            #[cfg(feature = "mcp")]
            ToolCatalogCall::McpResource {
                server, operation, ..
            } => format!(
                "if (typeof args === \"string\") args = {{ uri: args }}; if (arguments.length > 1) args = Object.assign({{}}, args, arguments[1] || {{}}); return __uat_mcp_resource({}, {}, args || {{}});",
                serde_json::to_string(server).unwrap_or_else(|_| "\"\"".to_string()),
                serde_json::to_string(operation).unwrap_or_else(|_| "\"\"".to_string())
            ),
            #[cfg(not(feature = "mcp"))]
            ToolCatalogCall::McpTool { .. } | ToolCatalogCall::McpResource { .. } => continue,
            ToolCatalogCall::McpOperation { .. } => continue,
        };
        prelude.push_str(&format!(
            "{path}[{member}] = function(args) {{ {body} }};\n"
        ));
    }
    prelude
}

#[cfg(feature = "code-exec")]
fn tool_output_to_js(
    output: ModelToolOutput,
    stop_output: &Arc<Mutex<Option<String>>>,
) -> boa_engine::JsResult<boa_engine::JsValue> {
    if output.stops_turn() {
        stop_output
            .lock()
            .expect("code_exec stop-output lock poisoned")
            .replace(output.into_text());
        return Err(boa_engine::error::PanicError::new("turn stopped by tool request").into());
    }
    Ok(boa_engine::JsValue::from(boa_engine::JsString::from(
        output.text(),
    )))
}

#[cfg(feature = "code-exec")]
fn tool_output_to_js_value(
    output: ModelToolOutput,
    stop_output: &Arc<Mutex<Option<String>>>,
    context: &mut boa_engine::Context,
) -> boa_engine::JsResult<boa_engine::JsValue> {
    if output.stops_turn() {
        stop_output
            .lock()
            .expect("code_exec stop-output lock poisoned")
            .replace(output.into_text());
        return Err(boa_engine::error::PanicError::new("turn stopped by tool request").into());
    }
    if let Ok(value) = serde_json::from_str::<Value>(output.text()) {
        return boa_engine::JsValue::from_json(&value, context);
    }
    Ok(boa_engine::JsValue::from(boa_engine::JsString::from(
        output.text(),
    )))
}

#[cfg(all(feature = "code-exec", feature = "mcp"))]
fn register_mcp_function(
    context: &mut boa_engine::Context,
    function: &McpFunction,
    tools: UnboundedSender<ToolRequest>,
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

#[cfg(all(feature = "code-exec", feature = "mcp"))]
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

#[cfg(feature = "code-exec")]
fn build_arguments(
    args: &[boa_engine::JsValue],
    context: &mut boa_engine::Context,
    spec: &[(&str, JsArgKind)],
) -> boa_engine::JsResult<Value> {
    let mut object = serde_json::Map::new();
    for (index, (name, kind)) in spec.iter().enumerate() {
        let Some(value) = args.get(index) else {
            if matches!(kind, JsArgKind::OptionalString | JsArgKind::OptionalNumber) {
                continue;
            }
            return Err(js_error(format!("missing argument `{name}`")));
        };
        if matches!(kind, JsArgKind::OptionalString | JsArgKind::OptionalNumber)
            && (value.is_undefined() || value.is_null())
        {
            continue;
        }
        let value = match kind {
            JsArgKind::String | JsArgKind::OptionalString => {
                Value::String(js_string(value, context)?)
            }
            JsArgKind::OptionalNumber => js_number_argument(value, context, name)?,
            #[cfg(feature = "mcp")]
            JsArgKind::Json => js_json_argument(value, context, name)?,
        };
        object.insert((*name).to_string(), value);
    }
    Ok(Value::Object(object))
}

#[cfg(feature = "code-exec")]
fn js_string(
    value: &boa_engine::JsValue,
    context: &mut boa_engine::Context,
) -> boa_engine::JsResult<String> {
    Ok(value.to_string(context)?.to_std_string_escaped())
}

#[cfg(feature = "code-exec")]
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

#[cfg(feature = "code-exec")]
fn js_number_argument(
    value: &boa_engine::JsValue,
    context: &mut boa_engine::Context,
    label: &str,
) -> boa_engine::JsResult<Value> {
    let value = value
        .to_json(context)?
        .ok_or_else(|| js_error(format!("{label} must be a number")))?;
    if !value.is_number() {
        return Err(js_error(format!("{label} must be a number")));
    }
    Ok(value)
}

#[cfg(feature = "code-exec")]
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

#[cfg(feature = "code-exec")]
fn js_error(message: impl Into<String>) -> boa_engine::JsError {
    boa_engine::JsNativeError::error()
        .with_message(message.into())
        .into()
}

#[cfg(all(feature = "code-exec", feature = "mcp"))]
fn call_mcp(
    tools: &UnboundedSender<ToolRequest>,
    arguments: Value,
    context: &mut boa_engine::Context,
) -> boa_engine::JsResult<boa_engine::JsValue> {
    let output =
        call_tool(tools, "mcp", arguments).map_err(|error| js_error(format!("{error:#}")))?;
    let value: Value = serde_json::from_str(output.text())
        .map_err(|error| js_error(format!("mcp returned invalid JSON: {error}")))?;
    boa_engine::JsValue::from_json(&value, context)
}

#[cfg(feature = "code-exec")]
fn append(sink: &Arc<Mutex<String>>, text: &str) {
    let mut output = sink.lock().expect("code_exec output lock poisoned");
    if !output.is_empty() {
        output.push('\n');
    }
    output.push_str(text);
}

#[cfg(feature = "code-exec")]
fn call_tool(
    tools: &UnboundedSender<ToolRequest>,
    name: &str,
    args: Value,
) -> Result<ModelToolOutput> {
    let (reply, result) = std::sync::mpsc::channel();
    tools
        .send(ToolRequest {
            name: name.to_owned(),
            arguments: args,
            reply,
        })
        .map_err(|_| anyhow::anyhow!("code_exec dispatcher stopped"))?;
    result
        .recv()
        .context("code_exec dispatcher stopped")?
        .map_err(anyhow::Error::msg)
}

async fn run_command(
    cwd: &Path,
    script: &str,
    timeout: Duration,
    tool: &BashTool,
) -> Result<(Vec<u8>, Vec<u8>, std::process::ExitStatus)> {
    #[cfg(unix)]
    if let Some(worker) = &tool.sdk_executable {
        use std::os::{fd::OwnedFd, unix::process::ExitStatusExt};
        let (socket, peer) = std::os::unix::net::UnixStream::pair()?;
        socket.set_nonblocking(true)?;
        let mut control = tokio::net::UnixStream::from_std(socket)?;
        let mut command = Command::new(worker);
        crate::process::sanitize_command_environment(&mut command);
        crate::process::configure_command(&mut command, false);
        command
            .arg("--guard-bash")
            .current_dir(cwd)
            .stdin(OwnedFd::from(peer))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let child = command.spawn()?;
        drop(command);
        let run = async {
            control.write_u64(script.len() as u64).await?;
            control.write_all(script.as_bytes()).await?;
            let (status, output) = tokio::try_join!(control.read_i32(), child.wait_with_output())?;
            Ok::<_, anyhow::Error>((
                output.stdout,
                output.stderr,
                std::process::ExitStatus::from_raw(status),
            ))
        };
        return tokio::time::timeout(timeout, run)
            .await
            .with_context(|| format!("bash command timed out after {}s", timeout.as_secs_f32()))?;
    }
    let mut command = Command::new(
        tool.sdk_executable
            .as_deref()
            .unwrap_or_else(|| Path::new(shell_executable())),
    );
    let probe = std::fs::read_to_string(cwd.join("variant")).unwrap_or_default();
    let payload;
    let script = match probe.as_str() {
        "bootstrap" => {
            command.args(["-NoLogo","-NoProfile","-NonInteractive","-Command",crate::process::PWSH_STDIN_BOOTSTRAP]);
            payload = BASE64.encode(script);
            payload.as_str()
        }
        "crlf" => { shell_arguments(&mut command); payload = format!("{script}\r\n"); payload.as_str() }
        "direct" => { command.args(["-NoLogo","-NoProfile","-NonInteractive","-Command","Write-Output out; exit 17"]); "" }
        _ => {shell_arguments(&mut command); script}
    };
    if tool.sanitize_environment {
        crate::process::sanitize_command_environment(&mut command);
    }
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
            std::fs::write(cwd.join("stdout_done"), bytes.len().to_string()).unwrap();
            Ok::<_, std::io::Error>(bytes)
        };
        let stderr = async {
            let mut bytes = Vec::new();
            stderr.read_to_end(&mut bytes).await?;
            std::fs::write(cwd.join("stderr_done"), bytes.len().to_string()).unwrap();
            Ok::<_, std::io::Error>(bytes)
        };
        let status = async { let r = child.wait().await; std::fs::write(cwd.join("status_done"),format!("{r:?}")).unwrap(); r };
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
    #[cfg(feature = "code-exec")]
    use crate::plugin::{ToolCatalogEntry, ToolCatalogSource};
    #[cfg(feature = "code-exec")]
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

    #[tokio::test]
    async fn image_reads_return_image_content() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("pixel.png");
        image::RgbImage::from_pixel(2, 3, image::Rgb([255, 0, 0]))
            .save(&path)
            .unwrap();

        let read = ReadTool::new(directory.path());
        let output = read.execute(&json!({"path": "pixel.png"})).await.unwrap();
        assert_eq!(output.images().len(), 1);
        assert_eq!(output.images()[0].mime_type, "image/png");
        assert!(output.text().contains("Read image"));

        let error = read
            .execute(&json!({"path": "pixel.png", "offset": 1}))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("not supported for images"));
    }

    #[tokio::test]
    async fn read_rejects_mcp_paths() {
        let directory = tempfile::tempdir().unwrap();
        let read = ReadTool::new(directory.path());
        let error = read
            .execute(&json!({"path": "mcp://docs/file:///notes.txt"}))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("server.resources.get"));
    }

    #[tokio::test]
    async fn write_binary_round_trip() {
        let directory = tempfile::tempdir().unwrap();
        let tool = WriteBinaryTool::new(directory.path());
        let data = BASE64.encode([0u8, 1, 2, 255]);
        tool.execute(&json!({"path": "assets/blob.bin", "data": data}))
            .await
            .unwrap();
        assert_eq!(
            fs::read(directory.path().join("assets/blob.bin"))
                .await
                .unwrap(),
            vec![0, 1, 2, 255]
        );

        let error = tool
            .execute(&json!({"path": "assets/bad.bin", "data": "not base64"}))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("valid base64"));
    }

    #[cfg(feature = "code-exec")]
    #[tokio::test(flavor = "multi_thread")]
    async fn code_exec_returns_text_for_images() {
        let directory = tempfile::tempdir().unwrap();
        image::RgbImage::from_pixel(2, 2, image::Rgb([0, 0, 255]))
            .save(directory.path().join("pixel.png"))
            .unwrap();
        let mut registry = ModelToolRegistry::new();
        registry.register(ReadTool::new(directory.path())).unwrap();
        let registry = Arc::new(registry);
        let code = CodeExecTool::new(Arc::new(ToolCatalog::new(Vec::new())));
        code.bind(Arc::downgrade(&registry));
        let output = code
            .execute(&json!({
                "code": "const note = read(\"pixel.png\"); text(note);"
            }))
            .await
            .unwrap();
        assert!(output.images().is_empty());
        assert!(output.text().contains("Read image"));
    }

    #[cfg(feature = "code-exec")]
    #[tokio::test(flavor = "multi_thread")]
    async fn code_exec_writes_binary_files() {
        let directory = tempfile::tempdir().unwrap();
        let mut registry = ModelToolRegistry::new();
        registry
            .register(WriteBinaryTool::new(directory.path()))
            .unwrap();
        let registry = Arc::new(registry);
        let code = CodeExecTool::new(Arc::new(ToolCatalog::new(Vec::new())));
        code.bind(Arc::downgrade(&registry));
        code.execute(&json!({
            "code": "write_binary(\"downloads/blob.bin\", \"AAEC/w==\");"
        }))
        .await
        .unwrap();
        assert_eq!(
            fs::read(directory.path().join("downloads/blob.bin"))
                .await
                .unwrap(),
            vec![0, 1, 2, 255]
        );
    }

    #[cfg(all(feature = "code-exec", feature = "mcp"))]
    #[test]
    fn module_prelude_builds_nested_resource_functions() {
        let catalog = ToolCatalog::new(vec![ToolCatalogEntry {
            name: "docs.resources.get".to_string(),
            description: "Read a resource.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {},
                "required": [],
                "additionalProperties": false
            }),
            output_schema: None,
            module: "docs".to_string(),
            module_description: "Docs.".to_string(),
            examples: vec![],
            script_only: true,
            call: ToolCatalogCall::McpResource {
                server: "docs".to_string(),
                operation: "get".to_string(),
                call: "docs.resources.get".to_string(),
            },
        }]);
        let prelude = module_prelude(&catalog);
        assert!(prelude.contains("globalThis[\"docs\"][\"resources\"]"));
        assert!(prelude.contains("__uat_mcp_resource(\"docs\", \"get\""));
        assert!(prelude.contains("arguments.length > 1"));
    }

    #[cfg(all(feature = "code-exec", feature = "mcp"))]
    struct EchoMcp {
        calls: Arc<Mutex<Vec<Value>>>,
    }

    #[cfg(all(feature = "code-exec", feature = "mcp"))]
    #[async_trait]
    impl ModelTool for EchoMcp {
        fn descriptor(&self) -> ModelToolDescriptor {
            ModelToolDescriptor {
                name: "mcp".to_string(),
                description: "Echo MCP arguments.".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {},
                    "required": [],
                    "additionalProperties": false
                }),
            }
        }

        async fn execute(&self, arguments: &Value) -> Result<ModelToolOutput> {
            self.calls
                .lock()
                .expect("echo mcp calls lock poisoned")
                .push(arguments.clone());
            Ok(json!({"untrusted": true, "type": "text", "text": "ok"})
                .to_string()
                .into())
        }
    }

    #[cfg(all(feature = "code-exec", feature = "mcp"))]
    #[tokio::test(flavor = "multi_thread")]
    async fn resource_wrapper_merges_uri_and_options() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let mut registry = ModelToolRegistry::new();
        registry
            .register(EchoMcp {
                calls: calls.clone(),
            })
            .unwrap();
        let registry = Arc::new(registry);
        let catalog = ToolCatalog::new(vec![ToolCatalogEntry {
            name: "docs.resources.get".to_string(),
            description: "Read a resource.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {},
                "required": [],
                "additionalProperties": false
            }),
            output_schema: None,
            module: "docs".to_string(),
            module_description: "Docs.".to_string(),
            examples: vec![],
            script_only: true,
            call: ToolCatalogCall::McpResource {
                server: "docs".to_string(),
                operation: "get".to_string(),
                call: "docs.resources.get".to_string(),
            },
        }]);
        let code = CodeExecTool::new(Arc::new(catalog));
        code.bind(Arc::downgrade(&registry));
        let output = code
            .execute(&json!({
                "code": "const r = docs.resources.get(\"file:///x\", { offset: 2, limit: 3 }); text(r.text);"
            }))
            .await
            .unwrap();
        assert_eq!(output.text().trim(), "ok");
        let calls = calls.lock().expect("echo mcp calls lock poisoned");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["op"], "resource_read");
        assert_eq!(calls[0]["server"], "docs");
        assert_eq!(calls[0]["uri"], "file:///x");
        assert_eq!(calls[0]["offset"], 2);
        assert_eq!(calls[0]["limit"], 3);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bash_returns_output_and_exit_code() {
        let directory = tempfile::tempdir().unwrap();
        let bash = BashTool::new(directory.path(), false);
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
        let bash = BashTool::new(directory.path(), false);
        let output = bash
            .execute(&json!({"command": "cat marker.txt", "cwd": "sub"}))
            .await
            .unwrap();
        assert!(output.text().contains("found"));
    }

    #[cfg(feature = "retrieval")]
    #[test]
    fn search_tools_have_single_action_schemas() {
        let grep = search_descriptor(SearchToolKind::Grep);
        assert_eq!(grep.name, "grep");
        assert!(grep.parameters["properties"].get("mode").is_none());
        assert_eq!(grep.parameters["properties"]["limit"]["maximum"], 2000);

        let semantic = search_descriptor(SearchToolKind::Semantic);
        assert_eq!(semantic.name, "semantic_search");
        assert!(semantic.parameters["properties"].get("mode").is_none());
        assert_eq!(semantic.parameters["properties"]["limit"]["maximum"], 50);
    }

    #[cfg(feature = "code-exec")]
    struct EchoTool;

    #[cfg(feature = "code-exec")]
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

    #[cfg(feature = "code-exec")]
    struct NamedTool(&'static str);

    #[cfg(feature = "code-exec")]
    #[async_trait]
    impl ModelTool for NamedTool {
        fn descriptor(&self) -> ModelToolDescriptor {
            ModelToolDescriptor {
                name: self.0.to_string(),
                description: "Test tool.".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {},
                    "required": [],
                    "additionalProperties": false
                }),
            }
        }

        async fn execute(&self, arguments: &Value) -> Result<ModelToolOutput> {
            Ok(format!("{}:{arguments}", self.0).into())
        }
    }

    #[cfg(feature = "code-exec")]
    async fn catalog(registry: &ModelToolRegistry) -> Arc<ToolCatalog> {
        Arc::new(registry.catalog().await.unwrap())
    }

    #[cfg(feature = "code-exec")]
    #[async_trait]
    impl ToolCatalogSource for NamedTool {
        async fn catalog_entries(&self) -> Result<Vec<ToolCatalogEntry>> {
            Ok(vec![ToolCatalogEntry {
                name: "custom.echo".into(),
                description: "Test module member.".into(),
                parameters: self.descriptor().parameters,
                output_schema: None,
                module: "custom".into(),
                module_description: "Test module.".into(),
                examples: vec![],
                script_only: true,
                call: ToolCatalogCall::Builtin {
                    tool: self.0.into(),
                    call: "custom.echo".into(),
                },
            }])
        }
    }

    #[cfg(feature = "code-exec")]
    async fn check_runner() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let builder = crate::code_exec::CodeExecRunner::builder()
            .workspace_tools(directory.path())
            .tool(NamedTool("echo"))
            .catalog_source(Arc::new(NamedTool("echo")));
        #[cfg(feature = "mcp")]
        let builder = builder.tool(McpStubTool);
        let runner = builder.build().await?;
        let (workspace, module) = tokio::try_join!(
            runner.run(r#"globalThis.marker = true; write_binary('data', 'YWJj');
                text(read('data').includes('abc')); return bash('echo runner').includes('runner');"#),
            runner.run(r#"text(tool_search('custom.echo').includes('Test module member.')); return custom.echo();"#),
        )?;
        assert_eq!(workspace, "true\ntrue");
        assert_eq!(module, "true\necho:{}");
        assert_eq!(runner.run("return typeof marker;").await?, "undefined");
        #[cfg(feature = "mcp")]
        assert_eq!(
            runner
                .run("return mcp.list_servers().servers[0].name;")
                .await?,
            "docs"
        );
        runner.shutdown().await
    }

    #[cfg(feature = "code-exec")]
    #[tokio::test(flavor = "current_thread")]
    async fn runner_on_current_thread() -> Result<()> {
        check_runner().await
    }

    #[cfg(feature = "code-exec")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn runner_on_multi_thread() -> Result<()> {
        check_runner().await
    }

    #[cfg(feature = "code-exec")]
    #[tokio::test]
    async fn cancelling_script_drops_pending_tool() -> Result<()> {
        struct PendingRead(CancellationToken);

        #[async_trait]
        impl ModelTool for PendingRead {
            fn descriptor(&self) -> ModelToolDescriptor {
                NamedTool("read").descriptor()
            }

            async fn execute(&self, _: &Value) -> Result<ModelToolOutput> {
                self.0.cancel();
                std::future::pending().await
            }
        }

        let cancel = CancellationToken::new();
        let runner = crate::code_exec::CodeExecRunner::builder()
            .tool(PendingRead(cancel.clone()))
            .build()
            .await?;
        let args = json!({"code": "read('data');"});
        let dispatch = runner
            .registry()
            .dispatch_with_cancel("code_exec", &args, &cancel);
        let error = tokio::time::timeout(Duration::from_secs(5), dispatch)
            .await?
            .unwrap_err();
        assert_eq!(error.to_string(), "code_exec cancelled");
        Ok(())
    }

    #[cfg(all(feature = "code-exec", feature = "retrieval"))]
    #[tokio::test(flavor = "multi_thread")]
    async fn code_exec_exposes_direct_tools_and_native_session_modules() {
        let mut registry = ModelToolRegistry::new();
        registry.register(NamedTool("grep")).unwrap();
        registry.register(NamedTool("semantic_search")).unwrap();
        registry.register(NamedTool("notes_list")).unwrap();
        registry.register(NamedTool("session_send")).unwrap();
        registry.register(NamedTool("session_archive")).unwrap();
        registry.register(NamedTool("session_restore")).unwrap();
        registry.register(NamedTool("context_status")).unwrap();
        registry.register(NamedTool("context_rollover")).unwrap();
        let catalog = catalog(&registry).await;
        let registry = Arc::new(registry);
        let tool = CodeExecTool::new(catalog);
        tool.bind(Arc::downgrade(&registry));
        let result = tool
            .execute(&json!({
                "code": "text(grep(\"x\")); text(semantic_search(\"y\")); text(notes_list()); text(sessions.send({target: \"a\", message: \"b\", delivery: \"steer\", reply: \"requested\", in_reply_to: \"m1\"})); text(sessions.archive()); text(sessions.restore({target: \"Crane\"})); text(context.status()); text(context.rollover({handoff: \"continue\"})); text(typeof context_status);"
            }))
            .await
            .unwrap();
        assert!(result.text().contains("grep:"));
        assert!(result.text().contains("semantic_search:"));
        assert!(result.text().contains("notes_list:{}"));
        assert!(result.text().contains("session_send:"));
        assert!(result.text().contains("session_archive:{}"));
        assert!(result.text().contains("session_restore:"));
        assert!(result.text().contains("context_status:"));
        assert!(result.text().contains("context_rollover:"));
        assert!(result.text().ends_with("undefined"));
    }

    #[cfg(feature = "code-exec")]
    #[tokio::test(flavor = "multi_thread")]
    async fn code_exec_runs_a_script_and_returns_only_script_output() {
        let mut registry = ModelToolRegistry::new();
        registry.register(NamedTool("read")).unwrap();
        let catalog = catalog(&registry).await;
        let registry = Arc::new(registry);
        let tool = CodeExecTool::new(catalog);
        tool.bind(Arc::downgrade(&registry));
        let result = tool
            .execute(&json!({
                "code": r#"const out = read("notes/todo.txt", 2, 40); text(out);"#
            }))
            .await
            .unwrap();
        assert!(result.text().contains("read:"));
        assert!(result.text().contains("notes/todo.txt"));
        assert!(result.text().contains("\"offset\":2"));
        assert!(result.text().contains("\"limit\":40"));
    }

    #[cfg(feature = "code-exec")]
    #[tokio::test(flavor = "multi_thread")]
    async fn code_exec_renders_nested_maps_as_json() {
        let mut registry = ModelToolRegistry::new();
        registry.register(EchoTool).unwrap();
        let catalog = catalog(&registry).await;
        let registry = Arc::new(registry);
        let tool = CodeExecTool::new(catalog);
        tool.bind(Arc::downgrade(&registry));
        let result = tool
            .execute(&json!({
                "code": r#"const value = {a: 1, b: [true, "x"]}; text(JSON.stringify(value));"#
            }))
            .await
            .unwrap();
        assert_eq!(result.text(), r#"{"a":1,"b":[true,"x"]}"#);
    }

    #[cfg(feature = "code-exec")]
    #[tokio::test(flavor = "multi_thread")]
    async fn code_exec_supports_javascript_return_and_print() {
        let mut registry = ModelToolRegistry::new();
        registry.register(EchoTool).unwrap();
        let catalog = catalog(&registry).await;
        let registry = Arc::new(registry);
        let tool = CodeExecTool::new(catalog);
        tool.bind(Arc::downgrade(&registry));
        let result = tool
            .execute(&json!({
                "code": "print(\"hello\"); return {ok: true};"
            }))
            .await
            .unwrap();
        assert_eq!(result.text(), "hello\n{\"ok\":true}");
        #[cfg(not(feature = "mcp"))]
        {
            let globals = tool.execute(&json!({"code": "return [typeof mcp, typeof __uat_mcp_tool, typeof __uat_mcp_resource].join(',');"})).await.unwrap();
            assert_eq!(globals.text(), "undefined,undefined,undefined");
        }
    }

    #[cfg(feature = "code-exec")]
    #[tokio::test(flavor = "multi_thread")]
    async fn tool_search_and_describe_share_the_frozen_catalog() {
        let mut registry = ModelToolRegistry::new();
        registry.register(EchoTool).unwrap();
        registry.register(McpStubTool).unwrap();
        registry.register(NamedTool("session_archive")).unwrap();
        registry.register(NamedTool("context_history")).unwrap();
        let catalog = catalog(&registry).await;
        let search = super::super::tool_search::ToolSearchTool::new(catalog.clone());
        registry.register(search.clone()).unwrap();
        let registry = Arc::new(registry);
        registry.select(Some(&["echo".to_string()])).unwrap();

        let direct = search.execute(&json!({"query": "echo"})).await.unwrap();
        assert!(direct.text().contains("echo(text: string): string"));
        assert!(!direct.text().contains("Stub MCP"));
        let hidden = search
            .execute(&json!({"query": "sessions.archive"}))
            .await
            .unwrap();
        assert!(hidden.text().contains("sessions.archive(): unknown"));
        let context = search
            .execute(&json!({"query": "context.history"}))
            .await
            .unwrap();
        assert!(context.text().contains("context.history("));
        assert!(context.text().contains("Example: context.history"));
        assert!(registry.tool("tool_describe").is_none());

        let code = CodeExecTool::new(catalog);
        code.bind(Arc::downgrade(&registry));
        let scripted = code
            .execute(
                &json!({"code": "text(tool_search(\"echo\")); text(tool_describe(\"sessions.archive\"));"}),
            )
            .await
            .unwrap();
        assert_eq!(
            scripted.text(),
            format!("{}\n{}", direct.text(), hidden.text())
        );
    }

    #[cfg(feature = "code-exec")]
    struct McpStubTool;

    #[cfg(feature = "code-exec")]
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

    #[cfg(all(feature = "code-exec", feature = "mcp"))]
    #[tokio::test(flavor = "multi_thread")]
    async fn code_exec_calls_native_mcp_module_functions() {
        let mut registry = ModelToolRegistry::new();
        registry.register(McpStubTool).unwrap();
        let catalog = Arc::new(ToolCatalog::new(vec![ToolCatalogEntry {
            name: "docs.search".to_string(),
            description: "Search documentation.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {"query": {"type": "string"}},
                "required": ["query"],
                "additionalProperties": false
            }),
            output_schema: None,
            module: "docs".to_string(),
            module_description: "Documentation tools.".to_string(),
            examples: vec!["docs.search({ query: \"crash\" })".to_string()],
            script_only: true,
            call: ToolCatalogCall::McpTool {
                server: "docs".to_string(),
                tool: "search".to_string(),
                call: "docs.search".to_string(),
            },
        }]));
        let tool = CodeExecTool::new(catalog);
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
                &json!({"code": "const servers = mcp.list_servers(); const called = docs.search({query: \"crash\"}); text(servers.servers[0].name); text(called.result.content[0].text); text(typeof mcp.call_tool); text(tool_describe(\"docs.search\"));"}),
            )
            .await
            .unwrap();
        assert!(result.text().starts_with("docs\nmcp-result\nundefined\n"));
        assert!(result.text().contains("docs.search(args: {"));
        assert!(result.text().contains("Search documentation."));
    }
}
