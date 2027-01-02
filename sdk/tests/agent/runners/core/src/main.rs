use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::io::Read;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use uat_core::prelude::{
    AgentHost, AgentSpec, DirectModelBuilder, ThinkingLevel, TurnOutcome,
};

#[derive(Deserialize)]
struct RunSpec {
    model: String,
    endpoint: String,
    key: String,
    cwd: PathBuf,
    data: PathBuf,
    prompt: String,
    tools: Vec<String>,
    #[serde(default = "default_timeout_ms")]
    timeout_ms: u64,
}

fn default_timeout_ms() -> u64 {
    90_000
}

#[derive(Serialize)]
struct RunResult {
    status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    session_id: Option<String>,
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() -> Result<()> {
    let mut raw = String::new();
    std::io::stdin().read_to_string(&mut raw)?;
    let spec: RunSpec = serde_json::from_str(&raw).context("invalid RunSpec JSON on stdin")?;
    if spec.cwd == spec.data {
        bail!("data directory must differ from cwd");
    }
    std::fs::create_dir_all(&spec.data)?;
    let cwd = spec.cwd.canonicalize()?;

    let backend = DirectModelBuilder::new(&spec.model, &spec.endpoint, &spec.key)
        .build()
        .await?;
    let limits = backend.limits().clone();

    let host = AgentHost::builder()
        .working_directory(&cwd)
        .data_directory(&spec.data)
        .builtin_plugins(true)
        .mcp(false)
        .local_tools_only(true)
        .model_backend(Arc::new(backend), limits)
        .build()
        .await?;

    let selection = AgentSpec::root("custom", &spec.model, ThinkingLevel::Off, &cwd)
        .with_tools(spec.tools.iter().cloned());
    let agent = host.open_root(None, selection).await?;
    let session_id = agent.session_id().to_string();
    let cancel = CancellationToken::new();
    let turn = agent.settle_turn(spec.prompt, cancel.clone());
    let settled = tokio::time::timeout(Duration::from_millis(spec.timeout_ms), turn).await;

    let output = match settled {
        Ok(Ok(turn)) => {
            let session_id = Some(turn.session_id.clone());
            match turn.outcome {
                TurnOutcome::Completed => RunResult {
                    status: "completed",
                    text: turn.text,
                    error: None,
                    session_id,
                },
                TurnOutcome::Cancelled => RunResult {
                    status: "cancelled",
                    text: None,
                    error: None,
                    session_id,
                },
                TurnOutcome::Failed(message) => RunResult {
                    status: "failed",
                    text: None,
                    error: Some(message),
                    session_id,
                },
                TurnOutcome::Archived => RunResult {
                    status: "failed",
                    text: None,
                    error: Some("session archived".to_string()),
                    session_id,
                },
            }
        }
        Ok(Err(error)) => RunResult {
            status: "failed",
            text: None,
            error: Some(format!("{error:#}")),
            session_id: Some(session_id),
        },
        Err(_) => {
            cancel.cancel();
            RunResult {
                status: "timeout",
                text: None,
                error: Some(format!("turn exceeded {} ms", spec.timeout_ms)),
                session_id: Some(session_id),
            }
        }
    };

    agent.close().await;
    drop(host);
    println!("{}", serde_json::to_string(&output)?);
    Ok(())
}
