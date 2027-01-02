use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::io::{self, Read, Write};
use uat_core::catalog::ModelCost;
use uat_core::runtime::{ModelPricing, TaskBudget};
use uat_core::types::{PromptContent, SystemPromptSelection, ThinkingLevel};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Budget {
    max_model_calls: Option<u64>,
    max_tokens: Option<u64>,
    max_cost_usd: Option<f64>,
    #[serde(default)]
    pricing: Pricing,
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum Pricing {
    Mode(String),
    Rates(std::collections::BTreeMap<String, f64>),
}

impl Default for Pricing {
    fn default() -> Self {
        Self::Mode("auto".into())
    }
}

impl Budget {
    pub fn task(&self) -> anyhow::Result<TaskBudget> {
        let budget = TaskBudget {
            max_model_calls: self.max_model_calls,
            max_tokens: self.max_tokens,
            max_cost_usd: self.max_cost_usd,
            pricing: match &self.pricing {
                Pricing::Mode(mode) if mode == "auto" => ModelPricing::Auto,
                Pricing::Mode(mode) if mode == "unknown" => ModelPricing::Unknown,
                Pricing::Rates(rates) if rates.len() == 4 => {
                    let rate = |key: &str| {
                        rates
                            .get(key)
                            .copied()
                            .ok_or_else(|| anyhow::anyhow!("missing rate {key}"))
                    };
                    ModelPricing::Known(ModelCost {
                        input: rate("input")?,
                        output: rate("output")?,
                        cache_read: rate("cache_read")?,
                        cache_write: rate("cache_write")?,
                        ..Default::default()
                    })
                }
                _ => anyhow::bail!("invalid budget pricing"),
            },
        };
        budget.validate()?;
        Ok(budget)
    }
}

fn load_project_instructions() -> bool {
    true
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentOptions {
    pub model: String,
    pub endpoint: String,
    pub key: String,
    pub cwd: String,
    pub data: String,
    pub resume: Option<String>,
    #[serde(default)]
    pub tools: Vec<String>,
    #[serde(default)]
    pub custom_tools: Vec<CustomTool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub explicit_mcp: Option<std::collections::BTreeMap<String, serde_json::Value>>,
    #[serde(default = "load_project_instructions")]
    pub project_instructions: bool,
    #[serde(default)]
    pub system_prompt: SystemPromptSelection,
    pub api: Option<String>,
    pub provider: Option<String>,
    #[serde(default)]
    pub thinking: ThinkingLevel,
    pub context_window: Option<usize>,
    pub max_output_tokens: Option<usize>,
    #[serde(default)]
    pub headers: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub image_input: bool,
    #[serde(
        default,
        deserialize_with = "Hooks::parse",
        skip_serializing_if = "Option::is_none"
    )]
    pub hooks: Option<Hooks>,
    #[serde(default)]
    pub queue: bool,
    #[serde(default)]
    pub reconcile_only: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Hooks {
    pub before_input: bool,
    pub before_model: bool,
    pub timeout_ms: u64,
}

impl Default for Hooks {
    fn default() -> Self {
        Self {
            before_input: false,
            before_model: false,
            timeout_ms: 30_000,
        }
    }
}

impl Hooks {
    fn parse<'de, D: serde::Deserializer<'de>>(input: D) -> Result<Option<Self>, D::Error> {
        use serde::de::Error;
        let fields = serde_json::Map::deserialize(input)?;
        let hooks: Self = serde_json::from_value(fields.into()).map_err(D::Error::custom)?;
        if !(1..=600_000).contains(&hooks.timeout_ms) {
            return Err(D::Error::custom("invalid hook timeout"));
        }
        Ok(Some(hooks))
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CustomTool {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Image {
    pub mime_type: String,
    pub data: String,
}

#[derive(Serialize, Deserialize)]
pub enum Answer {
    Decision(bool),
    Success { content: String, images: Vec<Image> },
    Error(String),
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u32)]
pub enum RequestKind {
    Approval = 2,
    Callback = 3,
    Hook = 4,
}

#[derive(Serialize, Deserialize)]
pub struct Request {
    pub model: String,
    pub endpoint: String,
    pub key: String,
    pub cwd: String,
    pub data: String,
    pub resume: Option<String>,
    pub persistent: bool,
    pub read: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
pub enum Open {
    Agent { v3: Box<AgentOptions> },
    Manage { manage: Management },
    Legacy(Request),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Management {
    pub cwd: String,
    pub data: String,
    pub command: SessionCommand,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum SessionCommand {
    List {
        after: Option<String>,
        limit: Option<usize>,
    },
    History {
        session_id: String,
        after: Option<String>,
        limit: Option<usize>,
    },
    Fork {
        session_id: String,
        through: Id,
    },
    Rename {
        session_id: String,
        name: String,
    },
    Archive {
        session_id: String,
    },
    Restore {
        session_id: String,
    },
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Id(pub u64);

impl TryFrom<String> for Id {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        value
            .parse::<u64>()
            .ok()
            .filter(|n| *n != 0 && n.to_string() == value)
            .map(Id)
            .ok_or("invalid task ID")
    }
}

impl From<Id> for String {
    fn from(id: Id) -> String {
        id.0.to_string()
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Command {
    Get {
        input_id: Id,
    },
    Wait {
        input_id: Id,
    },
    List {
        after_input_id: Option<Id>,
        limit: Option<usize>,
    },
    Cancel {
        op_id: Option<Id>,
        input_id: Option<Id>,
    },
    Reconcile {},
    ContextStatus {},
    ContextWindows {},
}

#[derive(Serialize, Deserialize)]
pub enum Control {
    Submit {
        id: u64,
        prompt: String,
    },
    Input {
        id: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        mode: Option<uat_core::types::SubmitKind>,
        content: Vec<PromptContent>,
        output_schema: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        budget: Option<Budget>,
    },
    Command {
        id: u64,
        command: Command,
    },
    Cancel(u64),
    Answer {
        id: u64,
        request: u64,
        answer: Answer,
    },
    Close,
}

#[derive(Serialize, Deserialize)]
pub enum Reply {
    Ready(String),
    ReadyV3(String),
    Accepted {
        id: u64,
        input_id: u64,
        kind: uat_core::types::SubmitKind,
    },
    Task {
        id: u64,
        status: i32,
        json: Option<String>,
    },
    Result {
        id: u64,
        result: Result<String, i32>,
    },
    Update {
        id: u64,
        json: String,
    },
    Request {
        id: u64,
        request: u64,
        kind: RequestKind,
        json: String,
    },
    Settled {
        id: u64,
        result: Result<String, i32>,
    },
    Closed,
}

pub const HELLO: &[u8] = b"UAT/2\n";
pub const FAILED: i32 = 2;
pub const CANCELLED: i32 = 3;
pub const INVALID_OUTPUT: i32 = 6;
pub const INVALID_SCHEMA: i32 = 7;
pub const BUDGET_EXCEEDED: i32 = 8;
pub const HOOK_DENIED: i32 = 9;
pub const HOOK_TIMEOUT: i32 = 10;
pub const MAX_FRAME: usize = 4 * 1024 * 1024;

pub fn encode(value: &impl Serialize) -> io::Result<Vec<u8>> {
    struct Frame(Vec<u8>);
    impl Write for Frame {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if bytes.len() > MAX_FRAME + 4 - self.0.len() {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            self.0.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut frame = Frame(vec![0; 4]);
    serde_json::to_writer(&mut frame, value)?;
    let len = (frame.0.len() - 4) as u32;
    frame.0[..4].copy_from_slice(&len.to_be_bytes());
    Ok(frame.0)
}

pub fn decode<T: DeserializeOwned>(mut input: impl Read) -> io::Result<T> {
    let mut size = [0; 4];
    input.read_exact(&mut size)?;
    let len = u32::from_be_bytes(size) as usize;
    if !(1..=MAX_FRAME).contains(&len) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut bytes = vec![0; len];
    input.read_exact(&mut bytes)?;
    Ok(serde_json::from_slice(&bytes)?)
}
