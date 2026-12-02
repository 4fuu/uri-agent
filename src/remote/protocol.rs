use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const PROTOCOL_VERSION: u32 = 1;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AllocationMode {
    Direct,
    Allocated,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum AllocatorClientMessage {
    Hello {
        version: u32,
        token: String,
        name: Option<String>,
        capabilities: Vec<String>,
    },
    MachineRegister {
        machine: MachineRegistration,
    },
    MachineReport {
        machine_id: String,
        state: String,
        external_id: Option<String>,
        details: Option<Value>,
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
pub struct MachineRegistration {
    pub id: String,
    pub external_id: Option<String>,
    pub state: String,
    pub spec: Value,
    #[serde(default)]
    pub labels: Value,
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
        machine_id: Option<String>,
        allocation_mode: AllocationMode,
        workspace_id: String,
        capabilities: Vec<String>,
    },
    ToolResult {
        request_id: String,
        binding_generation: i64,
        output: String,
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
        workspace_id: String,
        binding_generation: i64,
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
    pub machine: Option<Value>,
    #[serde(default)]
    pub workspace: Option<Value>,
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
