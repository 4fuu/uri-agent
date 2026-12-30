pub use crate::builtins::traditional::CodeExecTool;
use crate::environment::AgentEnvironment;
use crate::plugin::{
    ModelTool, ModelToolRegistry, Plugin, PluginHost, PluginRegistry, ToolCatalogSource,
};
use crate::tools::{ToolSearchTool, workspace_plugins};
use anyhow::Result;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Run synchronous JavaScript against async tools without an agent or session.
/// Scripts can invoke every registered tool, regardless of direct model selection.
/// Only expose tools you trust the script to use.
///
/// ```no_run
/// use uat_core::code_exec::CodeExecRunner;
/// # async fn example() -> anyhow::Result<()> {
/// let runner = CodeExecRunner::builder().workspace_tools(".").build().await?;
/// let output = runner.run(r#"return read("Cargo.toml", 1, 5);"#).await?;
/// println!("{output}");
/// # Ok(()) }
/// ```
pub struct CodeExecRunner {
    registry: Arc<ModelToolRegistry>,
    plugins: PluginRegistry,
}

impl CodeExecRunner {
    /// Start with no workspace, custom tools or MCP servers. Tool search is on.
    pub fn builder() -> CodeExecRunnerBuilder {
        Self::from_registry(ModelToolRegistry::new())
    }

    /// Start with an existing registry before registering `code_exec` and `tool_search`.
    pub fn from_registry(registry: ModelToolRegistry) -> CodeExecRunnerBuilder {
        CodeExecRunnerBuilder {
            registry,
            plugins: PluginRegistry::new(),
            tools: Vec::new(),
            workspace: None,
            binary: None,
            search: true,
            #[cfg(feature = "mcp")]
            mcp: false,
        }
    }

    /// Use fresh globals each time. Returns text even when a tool stops the turn.
    pub async fn run(&self, code: &str) -> Result<String> {
        let output = self
            .registry
            .dispatch("code_exec", &json!({"code": code}))
            .await?;
        Ok(output.into_text())
    }

    /// Dispatch individual tools or use `dispatch_with_cancel` for cancellable scripts.
    pub fn registry(&self) -> &Arc<ModelToolRegistry> {
        &self.registry
    }

    /// Shut down builder-installed plugins, including MCP server connections.
    pub async fn shutdown(self) -> Result<()> {
        self.plugins.shutdown().await
    }
}

/// Configure the registry before freezing the script catalog.
///
/// ```no_run
/// # async fn example() -> anyhow::Result<()> {
/// let tools = uat_core::tools::standard_tool_registry(std::path::Path::new("."))?;
/// let runner = uat_core::code_exec::CodeExecRunner::from_registry(tools)
///     .tool_search(false).build().await?;
/// # Ok(()) }
/// ```
pub struct CodeExecRunnerBuilder {
    registry: ModelToolRegistry,
    plugins: PluginRegistry,
    tools: Vec<Arc<dyn ModelTool>>,
    workspace: Option<PathBuf>,
    binary: Option<PathBuf>,
    search: bool,
    #[cfg(feature = "mcp")]
    mcp: bool,
}

impl CodeExecRunnerBuilder {
    /// Register a tool. Use [`Self::catalog_source`] to expose a custom JS module.
    pub fn tool(mut self, tool: impl ModelTool + 'static) -> Self {
        self.tools.push(Arc::new(tool));
        self
    }

    /// Register shared tools of possibly different types.
    pub fn tools(mut self, tools: impl IntoIterator<Item = Arc<dyn ModelTool>>) -> Self {
        self.tools.extend(tools);
        self
    }

    /// Install a plugin through the same host and descriptor checks as workspace tools.
    pub fn plugin(mut self, plugin: impl Plugin + 'static) -> Self {
        self.plugins.add(plugin);
        self
    }

    /// Add script modules using script-only entries with `module.member` calls.
    pub fn catalog_source(mut self, source: Arc<dyn ToolCatalogSource>) -> Self {
        self.registry.add_catalog_source(source);
        self
    }

    /// Enable workspace tools, including shell execution, apply_patch and write_binary.
    pub fn workspace_tools(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.workspace = Some(cwd.into());
        self
    }

    /// Enable `write_binary` separately or override its workspace path base.
    pub fn hidden_write_binary(mut self, cwd: &Path) -> Self {
        self.binary = Some(cwd.to_owned());
        self
    }

    /// Register `tool_search` (default true). `tool_describe` is always available.
    pub fn tool_search(mut self, enabled: bool) -> Self {
        self.search = enabled;
        self
    }

    /// Opt into UAT configuration and environment files and server startup at build time.
    /// Project discovery uses the workspace or the process working directory.
    #[cfg(feature = "mcp")]
    pub fn mcp(mut self, enabled: bool) -> Self {
        self.mcp = enabled;
        self
    }

    /// Install tools and plugins, then bind the script engine to their frozen catalog.
    pub async fn build(mut self) -> Result<CodeExecRunner> {
        for tool in self.tools {
            self.registry.register_arc(tool)?;
        }
        if let Some(cwd) = &self.workspace {
            self.plugins.extend_from(&workspace_plugins(cwd));
        }
        if let Some(cwd) = self.binary.as_deref().or(self.workspace.as_deref()) {
            crate::builtins::register_hidden_tools(&mut self.registry, cwd)?;
        }
        let environment = AgentEnvironment::in_memory();
        #[cfg(feature = "mcp")]
        let environment = if self.mcp {
            let directory = crate::config::config_directory()?;
            let cwd = self.workspace.as_deref().unwrap_or(Path::new("."));
            self.plugins.add(crate::tools::mcp_plugin(
                cwd,
                &directory,
                &Default::default(),
            ));
            AgentEnvironment::load(&directory).await?
        } else {
            environment
        };
        self.plugins.install(&mut PluginHost::new(
            &mut self.registry,
            Arc::new(environment),
        ))?;
        let catalog = Arc::new(self.registry.catalog().await?);
        let script = CodeExecTool::new(catalog.clone());
        self.registry.register(script.clone())?;
        if self.search {
            self.registry.register(ToolSearchTool::new(catalog))?;
        }
        let registry = Arc::new(self.registry);
        script.bind(Arc::downgrade(&registry));
        Ok(CodeExecRunner {
            registry,
            plugins: self.plugins,
        })
    }
}
