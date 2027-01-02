use super::{AgentHost, AgentHostInner, AgentSpec, ControlPlane, ModelLimits, PluginRegistry};
use crate::catalog::ModelCatalog;
use crate::config::{AgentEnvironment, ConfigManager, config_directory};
use crate::model::ModelBackend;
use crate::plugin::{Plugin, ToolAuthorization, ToolAuthorizer};
use crate::session::Session;
use anyhow::{Context, Result, ensure};
use futures_util::future::BoxFuture;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::OnceCell;

#[cfg(test)]
mod tests;

type Backend = (Arc<dyn ModelBackend>, ModelLimits);
pub(super) type BackendFactory =
    Box<dyn Fn(AgentSpec) -> BoxFuture<'static, Result<Option<Backend>>> + Send + Sync>;

/// Configures a host. Set a data directory to isolate sessions and configuration from the CLI.
#[derive(Default)]
pub struct AgentHostBuilder {
    cwd: Option<PathBuf>,
    database_path: Option<PathBuf>,
    data_directory: Option<PathBuf>,
    manager: Option<Arc<ConfigManager>>,
    environment: Option<Arc<AgentEnvironment>>,
    catalog: Option<Arc<ModelCatalog>>,
    control: Option<Arc<ControlPlane>>,
    factory: Option<BackendFactory>,
    tool_authorizer: Option<ToolAuthorizer>,
    extra_plugins: PluginRegistry,
    disable_builtins: bool,
    disable_project_instructions: bool,
    disable_mcp: bool,
    extra_mcp: BTreeMap<String, Value>,
    #[cfg(feature = "mcp")]
    explicit_mcp: Option<BTreeMap<String, Value>>,
    #[cfg(all(unix, feature = "mcp"))]
    mcp_guard: Option<PathBuf>,
    local_tools_only: bool,
}

impl AgentHostBuilder {
    /// Start with the standard session store and built-in plugins.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the project directory. Defaults to the current directory at build time.
    pub fn working_directory(mut self, path: impl Into<PathBuf>) -> Self {
        self.cwd = Some(path.into());
        self
    }

    /// Override the SQLite file for sessions and the default control plane.
    pub fn session_database_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.database_path = Some(path.into());
        self
    }

    /// Store sessions in `sessions.db` and fallback configuration in `config/` under this directory.
    pub fn data_directory(mut self, dir: impl Into<PathBuf>) -> Self {
        self.data_directory = Some(dir.into());
        self
    }

    /// Use one shared backend for all sessions, bypassing configured model resolution.
    pub fn model_backend(self, backend: Arc<dyn ModelBackend>, limits: ModelLimits) -> Self {
        self.model_backend_factory(move |_| {
            std::future::ready(Ok(Some((backend.clone(), limits.clone()))))
        })
    }

    /// Choose a backend from the restored session spec. Return `Ok(None)` to load configured settings.
    pub fn model_backend_factory<F, Fut>(mut self, factory: F) -> Self
    where
        F: Fn(AgentSpec) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Option<(Arc<dyn ModelBackend>, ModelLimits)>>> + Send + 'static,
    {
        self.factory = Some(Box::new(move |spec| Box::pin(factory(spec))));
        self
    }

    /// Check every registered call, including calls inside `code_exec`. Only `Ok(true)`
    /// permits execution. Cancellation drops a pending future. By default no check runs.
    pub fn tool_authorizer<F, Fut>(mut self, authorize: F) -> Self
    where
        F: Fn(ToolAuthorization) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<bool>> + Send + 'static,
    {
        self.tool_authorizer = Some(Arc::new(move |call| Box::pin(authorize(call))));
        self
    }

    /// Install an additional plugin in each session.
    pub fn plugin(mut self, plugin: impl Plugin + 'static) -> Self {
        self.extra_plugins.add(plugin);
        self
    }

    /// Install a shared plugin. Each session calls shutdown when closed.
    pub fn plugin_arc(mut self, plugin: Arc<dyn Plugin>) -> Self {
        self.extra_plugins.add_arc(plugin);
        self
    }

    /// Enable project instructions, workspace tools and built-in MCP support (default true).
    pub fn builtin_plugins(mut self, enabled: bool) -> Self {
        self.disable_builtins = !enabled;
        self
    }

    /// Load AGENTS.md at startup when built-ins are enabled (default true).
    pub fn project_instructions(mut self, enabled: bool) -> Self {
        self.disable_project_instructions = !enabled;
        self
    }

    /// Enable MCP when compiled in and built-in plugins are enabled (default true).
    pub fn mcp(mut self, enabled: bool) -> Self {
        self.disable_mcp = !enabled;
        self
    }

    /// Supply default MCP servers. Per-open options override entries by name.
    pub fn extra_mcp(mut self, servers: BTreeMap<String, Value>) -> Self {
        self.extra_mcp = servers;
        self
    }

    /// Explicit-only MCP server map used when MCP is enabled via `.mcp(true)`.
    /// Ignores global/project `mcp.json` and `extra_mcp`; `.mcp(false)` disables all MCP.
    #[cfg(feature = "mcp")]
    pub fn explicit_mcp(mut self, servers: BTreeMap<String, Value>) -> Self {
        self.explicit_mcp = Some(servers);
        self
    }

    /// Use the SDK worker's `--guard-mcp` supervisor for explicit stdio servers.
    #[cfg(all(unix, feature = "mcp"))]
    pub fn mcp_guard(mut self, worker: PathBuf) -> Self {
        self.mcp_guard = Some(worker);
        self
    }

    /// Skip remote executor routing for workspace tools (default false).
    pub fn local_tools_only(mut self, enabled: bool) -> Self {
        self.local_tools_only = enabled;
        self
    }

    /// Share an existing control plane and its session mutation lock.
    pub fn control_plane(mut self, control: Arc<ControlPlane>) -> Self {
        self.control = Some(control);
        self
    }

    /// Use this manager and its configuration directory for configured models and MCP.
    pub fn config_manager(mut self, manager: Arc<ConfigManager>) -> Self {
        self.manager = Some(manager);
        self
    }

    /// Supply the environment available to plugins.
    pub fn environment(mut self, environment: Arc<AgentEnvironment>) -> Self {
        self.environment = Some(environment);
        self
    }

    /// Supply the model catalog instead of loading one from disk.
    pub fn catalog(mut self, catalog: Arc<ModelCatalog>) -> Self {
        self.catalog = Some(catalog);
        self
    }

    /// Open the host. Without custom storage, sessions use the CLI database and configuration
    /// defaults to the user config directory. Custom storage or a backend selects an in-memory
    /// environment instead of loading `environment.json`. Injected backends only need a
    /// disk catalog, settings and credentials on factory fallback.
    pub async fn build(self) -> Result<AgentHost> {
        let cwd = self.cwd.map_or_else(std::env::current_dir, Ok)?;
        let cwd = cwd
            .canonicalize()
            .with_context(|| format!("cannot resolve working directory {}", cwd.display()))?;
        ensure!(cwd.is_dir(), "not a working directory: {}", cwd.display());
        let custom_storage = self.database_path.is_some() || self.data_directory.is_some();
        let database_path = match (self.database_path, &self.data_directory) {
            (Some(path), _) => path,
            (None, Some(dir)) => dir.join("sessions.db"),
            (None, None) => Session::default_database_path(&cwd),
        };
        if let Some(dir) = &self.data_directory {
            tokio::fs::create_dir_all(dir).await?;
        }
        if custom_storage && let Some(parent) = database_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let config_dir = if let Some(manager) = &self.manager {
            manager.directory().to_owned()
        } else if custom_storage {
            self.data_directory
                .as_deref()
                .or_else(|| database_path.parent())
                .context("missing database parent")?
                .join("config")
        } else {
            config_directory()?
        };
        let environment = match self.environment {
            Some(environment) => environment,
            None if custom_storage || self.factory.is_some() => {
                Arc::new(AgentEnvironment::in_memory())
            }
            None => Arc::new(AgentEnvironment::load(&config_dir).await?),
        };
        let catalog = match self.catalog {
            None if self.factory.is_none() => {
                Some(Arc::new(ModelCatalog::load(&config_dir, false).await?))
            }
            catalog => catalog,
        };
        let control = match self.control {
            Some(control) => control,
            None if custom_storage => Arc::new(ControlPlane::open_at(&database_path).await?),
            None => Arc::new(ControlPlane::open(&cwd).await?),
        };
        Ok(AgentHost {
            inner: Arc::new(AgentHostInner {
                manager: OnceCell::new_with(self.manager),
                config_dir,
                environment,
                catalog: OnceCell::new_with(catalog),
                control,
                cwd,
                database_path,
                factory: self.factory,
                tool_authorizer: self.tool_authorizer,
                extra_plugins: self.extra_plugins,
                builtin_plugins: !self.disable_builtins,
                project_instructions: !self.disable_project_instructions,
                #[cfg(feature = "mcp")]
                mcp_enabled: !self.disable_mcp,
                #[cfg(feature = "mcp")]
                extra_mcp: self.extra_mcp,
                #[cfg(feature = "mcp")]
                explicit_mcp: self.explicit_mcp,
                #[cfg(all(unix, feature = "mcp"))]
                mcp_guard: self.mcp_guard,
                local_tools_only: self.local_tools_only,
                active: Default::default(),
                open_lock: Default::default(),
                name_lock: Default::default(),
            }),
        })
    }
}
