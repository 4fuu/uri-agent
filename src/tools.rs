pub use crate::builtins::tool_search::ToolSearchTool;
use crate::builtins::{plugins_without_mcp, traditional::TraditionalToolsPlugin};
use crate::plugin::{Plugin, PluginRegistry};
use std::path::{Path, PathBuf};

pub fn workspace_plugin(cwd: impl Into<PathBuf>) -> impl Plugin {
    TraditionalToolsPlugin::new(&cwd.into())
}

pub fn workspace_plugins(cwd: &Path) -> PluginRegistry {
    plugins_without_mcp(cwd)
}
