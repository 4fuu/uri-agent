use super::*;
use crate::agent::{AgentStatus, TurnOutcome};
use crate::model::{AssistantContent, FinishReason, ModelDelta, ModelRequest, ModelResponse};
use crate::plugin::{ModelTool, ModelToolDescriptor, ModelToolOutput, PluginHost};
use async_trait::async_trait;
use rig::message::{ToolCall, ToolCallId, ToolFunction};
use serde_json::json;
use std::path::Path;
use std::time::Duration;
use tokio::sync::{Notify, mpsc};
use tokio_util::sync::CancellationToken;

struct Lookup;

#[async_trait]
impl ModelTool for Lookup {
    fn descriptor(&self) -> ModelToolDescriptor {
        ModelToolDescriptor {
            name: "lookup".into(),
            description: "Look up a value.".into(),
            parameters: json!({"type":"object", "properties":{}, "required":[], "additionalProperties":false}),
        }
    }

    async fn execute(&self, _: &Value) -> Result<ModelToolOutput> {
        Ok("found-47".into())
    }
}

impl Plugin for Lookup {
    fn model_tool_descriptors(&self) -> Vec<ModelToolDescriptor> {
        vec![self.descriptor()]
    }

    fn register(&self, host: &mut PluginHost<'_>) -> Result<()> {
        host.model_tools.register(Lookup)
    }
}

struct LookupBackend;

#[async_trait]
impl ModelBackend for LookupBackend {
    async fn complete(
        &self,
        request: ModelRequest,
        _: mpsc::UnboundedSender<ModelDelta>,
    ) -> Result<ModelResponse> {
        ensure!(request.tools.iter().any(|tool| tool.name == "lookup"));
        ensure!(!request.tools.iter().any(|tool| tool.name == "bash"));
        let history = serde_json::to_string(&request.history)?;
        let (content, finish) = if history.contains("done: found-47") {
            (AssistantContent::text("resumed"), FinishReason::Stop)
        } else if history.contains("found-47") {
            (AssistantContent::text("done: found-47"), FinishReason::Stop)
        } else {
            ensure!(
                request.history.len() == 1,
                "missing lookup result: {history}"
            );
            (
                AssistantContent::ToolCall(ToolCall::new(
                    ToolCallId::new("lookup-1").unwrap(),
                    ToolFunction::new("lookup".into(), json!({})),
                )),
                FinishReason::ToolCalls,
            )
        };
        Ok(ModelResponse {
            content: vec![content],
            usage: None,
            context_tokens: None,
            finish_reason: Some(finish),
        })
    }
}

fn spec(cwd: &Path) -> AgentSpec {
    AgentSpec::root("test", "fixture", Default::default(), cwd)
}

#[tokio::test(flavor = "current_thread")]
async fn isolated_tool_turn_and_resume() -> Result<()> {
    // Isolate process-wide home/config overrides from parallel tests.
    if std::env::var_os("UAT_ISOLATION_CHILD").is_none() {
        let sentinel = tempfile::tempdir()?;
        let mut command = std::process::Command::new(std::env::current_exe()?);
        for name in ["UAT_CONFIG_DIR", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "HOME"] {
            command.env(name, sentinel.path());
        }
        let status = command
            .env("UAT_ISOLATION_CHILD", "1")
            .args([
                "--exact",
                "agent::builder::tests::isolated_tool_turn_and_resume",
            ])
            .status()?;
        assert!(status.success());
        assert_eq!(sentinel.path().read_dir()?.count(), 0);
        return Ok(());
    }
    let project = tempfile::tempdir()?;
    let cwd = project.path().canonicalize()?;
    let storage = tempfile::tempdir()?;
    let data = storage.path().join("app");
    let builder = || {
        AgentHost::builder()
            .working_directory(&cwd)
            .data_directory(&data)
            .builtin_plugins(false)
            .local_tools_only(true)
            .plugin(Lookup)
            .model_backend(Arc::new(LookupBackend), ModelLimits::default())
    };
    let host = builder().build().await?;
    let handle = host.open_root(None, spec(&cwd)).await?;
    let mut completions = handle.services().runtime.subscribe_turn_completions();
    let result = handle.run_turn("hi").await?;
    assert_eq!(result.outcome, TurnOutcome::Completed);
    assert_eq!(result.text.as_deref(), Some("done: found-47"));
    assert_eq!(
        result.submission_id,
        completions.recv().await?.submission_id
    );
    assert_eq!(result.session_id, handle.session_id());
    assert_eq!(host.session_database_path(), data.join("sessions.db"));
    assert!(host.session_database_path().is_file());
    assert_eq!(host.sessions().await?[0].id, result.session_id);
    handle.close().await;
    drop(handle);
    drop(host);
    let host = builder().build().await?;
    assert_eq!(
        host.persisted_session_spec(&result.session_id).await?,
        Some(spec(&cwd))
    );
    let resumed = host.open_root(Some(&result.session_id), spec(&cwd)).await?;
    assert_eq!(
        resumed.run_turn("again").await?.text.as_deref(),
        Some("resumed")
    );
    resumed.close().await;
    assert_eq!(cwd.read_dir()?.count(), 0);
    assert_eq!(storage.path().read_dir()?.count(), 1);
    assert!(!data.join("config").exists());
    Ok(())
}

#[cfg(feature = "code-exec")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn script_archive_returns_no_answer() -> Result<()> {
    struct Archive;
    #[async_trait]
    impl ModelBackend for Archive {
        async fn complete(
            &self,
            request: ModelRequest,
            _: mpsc::UnboundedSender<ModelDelta>,
        ) -> Result<ModelResponse> {
            ensure!(request.history.len() == 1, "archive did not stop the turn");
            Ok(ModelResponse {
                content: vec![AssistantContent::ToolCall(ToolCall::new(
                    ToolCallId::new("archive-1").unwrap(),
                    ToolFunction::new("code_exec".into(), json!({"code":"sessions.archive();"})),
                ))],
                usage: None,
                context_tokens: None,
                finish_reason: Some(FinishReason::ToolCalls),
            })
        }
    }
    let root = tempfile::tempdir()?;
    let host = AgentHost::builder()
        .working_directory(root.path())
        .data_directory(root.path())
        .builtin_plugins(false)
        .model_backend(Arc::new(Archive), ModelLimits::default())
        .build()
        .await?;
    let handle = host.open_root(None, spec(root.path())).await?;
    let result = handle.run_turn("archive").await?;
    assert_eq!(result.outcome, TurnOutcome::Archived);
    assert_eq!(result.text, None);
    assert!(handle.is_archived().await);
    handle.close().await;
    Ok(())
}

#[tokio::test]
async fn factory_fallback_uses_database_parent_for_config() -> Result<()> {
    let root = tempfile::tempdir()?;
    let db = root.path().join("store/custom.sqlite");
    let host = AgentHost::builder()
        .working_directory(root.path())
        .session_database_path(&db)
        .model_backend_factory(|spec| async move {
            assert_eq!(spec.model, "fixture");
            Ok(None)
        })
        .build()
        .await?;
    assert!(db.exists());
    let config = root.path().join("store/config");
    assert!(!config.exists());
    let handle = host.open_root(None, spec(root.path())).await?;
    assert!(config.join("settings.json").is_file());
    assert!(config.join("auth.json").is_file());
    assert!(!config.join("environment.json").exists());
    handle.close().await;
    Ok(())
}

#[tokio::test]
async fn concurrent_close_waits_for_shared_cleanup_even_if_first_caller_leaves() -> Result<()> {
    struct BlockingCleanup(Arc<Notify>, Arc<Notify>);
    #[async_trait]
    impl Plugin for BlockingCleanup {
        async fn shutdown(&self) -> Result<()> {
            self.0.notify_one();
            self.1.notified().await;
            Ok(())
        }
    }
    let root = tempfile::tempdir()?;
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let host = AgentHost::builder()
        .working_directory(root.path())
        .data_directory(root.path())
        .builtin_plugins(false)
        .plugin(BlockingCleanup(started.clone(), release.clone()))
        .model_backend(Arc::new(LookupBackend), ModelLimits::default())
        .build()
        .await?;
    let handle = host.open_root(None, spec(root.path())).await?;
    let mut first = Box::pin(handle.close());
    assert!(futures_util::poll!(&mut first).is_pending());
    tokio::time::timeout(Duration::from_secs(5), started.notified()).await?;
    let other = handle.clone();
    let mut second = Box::pin(other.close());
    assert!(futures_util::poll!(&mut second).is_pending());
    drop(first);
    release.notify_one();
    tokio::time::timeout(Duration::from_secs(5), second).await?;
    assert!(host.active(handle.session_id()).await.is_none());
    assert!(futures_util::poll!(Box::pin(started.notified())).is_pending());
    Ok(())
}

#[tokio::test]
async fn shutdown_panic_does_not_skip_hooks_or_leave_a_closed_session() -> Result<()> {
    struct Cleanup(Option<Arc<Notify>>);
    #[async_trait]
    impl Plugin for Cleanup {
        async fn shutdown(&self) -> Result<()> {
            self.0.as_ref().expect("shutdown panic").notify_one();
            Ok(())
        }
    }
    let root = tempfile::tempdir()?;
    let done = Arc::new(Notify::new());
    let host = AgentHost::builder()
        .working_directory(root.path())
        .data_directory(root.path())
        .builtin_plugins(false)
        .plugin(Cleanup(Some(done.clone())))
        .plugin(Cleanup(None))
        .model_backend(Arc::new(LookupBackend), ModelLimits::default())
        .build()
        .await?;
    let handle = host.open_root(None, spec(root.path())).await?;
    handle.services().runtime.session().persist().await?;
    handle.close().await;
    let reopened = host
        .open_root(Some(handle.session_id()), spec(root.path()))
        .await?;
    assert_eq!(
        (
            futures_util::poll!(Box::pin(done.notified())).is_ready(),
            reopened.status().await
        ),
        (true, AgentStatus::Idle)
    );
    reopened.close().await;
    Ok(())
}

#[tokio::test]
async fn close_interrupts_pending_backend_preparation() -> Result<()> {
    struct Preparing(Notify);
    #[async_trait]
    impl ModelBackend for Preparing {
        async fn prepare(&self) -> Result<()> {
            self.0.notify_one();
            std::future::pending().await
        }
        async fn complete(
            &self,
            _: ModelRequest,
            _: mpsc::UnboundedSender<ModelDelta>,
        ) -> Result<ModelResponse> {
            unreachable!()
        }
    }
    let root = tempfile::tempdir()?;
    let backend = Arc::new(Preparing(Notify::new()));
    let host = AgentHost::builder()
        .working_directory(root.path())
        .data_directory(root.path())
        .builtin_plugins(false)
        .model_backend(backend.clone(), ModelLimits::default())
        .build()
        .await?;
    let handle = host.open_root(None, spec(root.path())).await?;
    let mut run = Box::pin(handle.run_turn("prepare"));
    tokio::select! { _ = &mut run => panic!("turn finished before preparation"), _ = backend.0.notified() => {} }
    tokio::time::timeout(Duration::from_secs(5), handle.close()).await?;
    assert_eq!(
        run.await.unwrap_err().to_string(),
        "turn interrupted by shutdown"
    );
    assert!(
        handle
            .services()
            .runtime
            .session()
            .pending_inputs()
            .await?
            .is_empty()
    );
    Ok(())
}

struct BlockingBackend(Notify);

#[async_trait]
impl ModelBackend for BlockingBackend {
    async fn complete(
        &self,
        _: ModelRequest,
        _deltas: mpsc::UnboundedSender<ModelDelta>,
    ) -> Result<ModelResponse> {
        self.0.notify_one();
        std::future::pending().await
    }
}

#[tokio::test(flavor = "current_thread")]
async fn cancellation_settles_and_wakes_idle_waiters() -> Result<()> {
    let root = tempfile::tempdir()?;
    let backend = Arc::new(BlockingBackend(Notify::new()));
    let host = AgentHost::builder()
        .working_directory(root.path())
        .data_directory(root.path())
        .model_backend(backend.clone(), ModelLimits::default())
        .mcp(false)
        .build()
        .await?;
    let handle = host.open_root(None, spec(root.path())).await?;
    let runtime = &handle.services().runtime;
    runtime.wait_until_idle().await;
    let token = CancellationToken::new();
    let run = handle.run_turn_with_options("wait", |_| {}, token.clone());
    let interrupt = async {
        backend.0.notified().await;
        assert_eq!(handle.status().await, AgentStatus::Running);
        token.cancel();
        runtime.wait_until_idle().await;
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(run, interrupt)
    })
    .await?;
    assert!(result.unwrap_err().to_string().contains("cancelled"));
    assert_eq!(handle.status().await, AgentStatus::Idle);
    handle.close().await;
    Ok(())
}

#[cfg(feature = "mcp")]
#[tokio::test]
async fn mcp_can_be_disabled_without_removing_workspace_tools() -> Result<()> {
    let root = tempfile::tempdir()?;
    for enabled in [false, true] {
        let host = AgentHost::builder()
            .working_directory(root.path())
            .data_directory(root.path())
            .mcp(enabled)
            .model_backend(Arc::new(LookupBackend), ModelLimits::default())
            .build()
            .await?;
        let handle = host.open_root(None, spec(root.path())).await?;
        let tools = handle.services().plugins.model_tool_descriptors()?;
        assert_eq!(tools.iter().any(|tool| tool.name == "mcp"), enabled);
        assert!(tools.iter().any(|tool| tool.name == "bash"));
        handle.close().await;
    }
    Ok(())
}
