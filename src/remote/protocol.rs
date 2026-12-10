use crate::plugin::ModelToolImage;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Component, Path};

/// Wire version for both the allocator and executor sockets.
pub const PROTOCOL_VERSION: u32 = 2;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum AllocatorClientMessage {
    Hello {
        version: u32,
        token: String,
        name: Option<String>,
        capabilities: Vec<String>,
    },
    CommandResult {
        command_id: String,
        ok: bool,
        state: Option<String>,
        result: Option<Value>,
        error: Option<String>,
    },
    Pong {
        nonce: String,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum AllocatorServerMessage {
    HelloAck { allocator_id: String, version: u32 },
    Command { command: Value },
    Ping { nonce: String },
    Error { message: String },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ExecutorClientMessage {
    Hello {
        version: u32,
        token: String,
        executor_id: Option<String>,
        cwd: String,
        capabilities: Vec<String>,
    },
    ToolResult {
        request_id: String,
        binding_generation: i64,
        output: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ModelToolImage>,
        failed: bool,
        outcome_unknown: bool,
    },
    ToolProgress {
        request_id: String,
        binding_generation: i64,
        sequence: u64,
        channel: String,
        data: String,
    },
    Pong {
        nonce: String,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ExecutorServerMessage {
    HelloAck {
        executor_id: String,
        session_id: String,
        version: u32,
    },
    ToolCall {
        request_id: String,
        binding_generation: i64,
        tool: String,
        arguments: Value,
        deadline_ms: u64,
    },
    ToolCancel {
        request_id: String,
        binding_generation: i64,
    },
    Ping {
        nonce: String,
    },
    Error {
        message: String,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct AdapterCommand {
    pub command_id: String,
    pub idempotency_key: String,
    pub op: String,
    #[serde(default)]
    pub session: Option<Value>,
    #[serde(default)]
    pub executor: Option<Value>,
    #[serde(default)]
    pub options: Value,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct AdapterResponse {
    pub command_id: String,
    pub ok: bool,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub result: Option<Value>,
    #[serde(default)]
    pub error: Option<String>,
}

/// Accept only absolute, usable directories as an executor cwd.
///
/// The executor owns the final canonical-path check. The control plane uses
/// this for values reported by an allocator before it stores them.
pub fn validate_remote_cwd(path: &str) -> Result<()> {
    let path = path.trim();
    if path.is_empty() {
        anyhow::bail!("executor cwd cannot be empty");
    }
    if !Path::new(path).is_absolute() {
        anyhow::bail!("executor cwd must be an absolute path");
    }
    let has_component = Path::new(path)
        .components()
        .any(|component| matches!(component, Component::Normal(_)));
    let is_unc_share = matches!(
        Path::new(path).components().next(),
        Some(Component::Prefix(prefix))
            if matches!(
                prefix.kind(),
                std::path::Prefix::UNC(_, _) | std::path::Prefix::VerbatimUNC(_, _)
            )
    );
    if !has_component && !is_unc_share {
        anyhow::bail!("{path} is not a usable executor cwd");
    }
    let normalized = path.trim_end_matches(['/', '\\']);
    if normalized.is_empty() {
        anyhow::bail!("/ is not a usable executor cwd");
    }
    for denied in ["/proc", "/sys", "/dev", "/boot", "/etc"] {
        if normalized == denied || normalized.starts_with(&format!("{denied}/")) {
            anyhow::bail!("{normalized} is not a usable executor cwd");
        }
    }
    Ok(())
}

/// Validate and remove trailing separators so allocator and executor agree on
/// one spelling of the same remote directory.
pub fn normalize_remote_cwd(path: &str) -> Result<String> {
    let path = path.trim();
    validate_remote_cwd(path)?;
    let normalized = path.trim_end_matches(['/', '\\']);
    if normalized.is_empty() {
        anyhow::bail!("/ is not a usable executor cwd");
    }
    Ok(normalized.to_string())
}
