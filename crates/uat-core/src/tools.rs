#[cfg(feature = "mcp")]
pub use crate::builtins::mcp::{mcp_explicit_plugin, mcp_plugin};
pub use crate::builtins::tool_search::ToolSearchTool;
pub use crate::builtins::traditional::ReadArguments;
pub use crate::builtins::{apply_patch_plugin, project_instructions_plugin};
use crate::builtins::{
    plugins_without_mcp, register_hidden_tools, traditional::TraditionalToolsPlugin,
};
use crate::environment::AgentEnvironment;
use crate::plugin::{ModelToolRegistry, Plugin, PluginHost, PluginRegistry};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Install read, write, edit, bash, grep and, with `retrieval`, semantic_search.
/// The working directory is a path base, not a sandbox.
pub fn workspace_plugin(cwd: impl Into<PathBuf>) -> impl Plugin {
    TraditionalToolsPlugin::new(&cwd.into())
}

/// Combine project instructions, apply_patch and [`workspace_plugin`].
pub fn workspace_plugins(cwd: &Path) -> PluginRegistry {
    plugins_without_mcp(cwd)
}

/// Install workspace tools and script-only `write_binary` in an in-memory host.
/// This leaves catalog-dependent `code_exec` and `tool_search` to the runner.
///
/// ```
/// let tools = uat_core::tools::standard_tool_registry(std::path::Path::new("."))?;
/// assert!(tools.tool("read").is_some());
/// # Ok::<(), anyhow::Error>(())
/// ```
pub fn standard_tool_registry(cwd: &Path) -> anyhow::Result<ModelToolRegistry> {
    let mut registry = ModelToolRegistry::new();
    workspace_plugins(cwd).install(&mut PluginHost::new(
        &mut registry,
        Arc::new(AgentEnvironment::in_memory()),
    ))?;
    register_hidden_tools(&mut registry, cwd)?;
    Ok(registry)
}
