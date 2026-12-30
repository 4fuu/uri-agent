use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub const ROOT_AGENT_DEPTH: u8 = 1;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SubmitKind {
    Prompt,
    Steer,
}

/// One ordered prompt block accepted by the HTTP API and ACP.
///
/// The wire shape matches ACP content blocks: `text` blocks carry text and
/// `image` blocks carry base64 data plus a MIME type. Images are inline data;
/// callers that have a file or URL read or download it before composing the
/// prompt.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PromptContent {
    Text {
        text: String,
    },
    Image {
        data: String,
        #[serde(rename = "mimeType")]
        mime_type: String,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct AgentPrompt {
    /// Display text for pending queues, ACP notifications, and session events.
    /// It is `[image]` when the prompt contains only image blocks.
    pub text: String,
    /// Ordered content sent to the model.
    pub content: Vec<PromptContent>,
}

impl From<&str> for AgentPrompt {
    fn from(text: &str) -> Self {
        Self::text(text)
    }
}

impl From<String> for AgentPrompt {
    fn from(text: String) -> Self {
        Self::text(text)
    }
}

impl AgentPrompt {
    pub fn text(text: impl Into<String>) -> Self {
        let text = text.into();
        Self {
            content: vec![PromptContent::Text { text: text.clone() }],
            text,
        }
    }

    pub fn from_content(content: Vec<PromptContent>) -> Self {
        let text = content
            .iter()
            .filter_map(|part| match part {
                PromptContent::Text { text } => Some(text.as_str()),
                PromptContent::Image { .. } => None,
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        let text = if text.trim().is_empty()
            && content
                .iter()
                .any(|part| matches!(part, PromptContent::Image { .. }))
        {
            let images = content
                .iter()
                .filter(|part| matches!(part, PromptContent::Image { .. }))
                .count();
            if images == 1 {
                "[image]".to_string()
            } else {
                format!("[{images} images]")
            }
        } else {
            text
        };
        Self { text, content }
    }

    /// Validate the content that every frontend can send. The runtime repeats
    /// this check before converting to the model representation.
    pub fn validate(&self) -> Result<()> {
        if self.content.is_empty() {
            anyhow::bail!("message has no content");
        }
        let mut has_payload = false;
        for part in &self.content {
            match part {
                PromptContent::Text { text } => {
                    has_payload |= !text.trim().is_empty();
                }
                PromptContent::Image { data, mime_type } => {
                    let data = data.split_whitespace().collect::<String>();
                    if data.is_empty() {
                        anyhow::bail!("image data cannot be empty");
                    }
                    if image_media_type(mime_type).is_none() {
                        anyhow::bail!(
                            "unsupported image MIME type {mime_type:?}; use image/png, image/jpeg, image/gif, image/webp, image/heic, image/heif, or image/svg+xml"
                        );
                    }
                    let decoded = base64::Engine::decode(
                        &base64::engine::general_purpose::STANDARD,
                        data.as_bytes(),
                    )
                    .map_err(|error| anyhow::anyhow!("image data is not valid base64: {error}"))?;
                    if decoded.len() > MAX_PROMPT_IMAGE_BYTES {
                        anyhow::bail!(
                            "image is {} bytes; the maximum is {MAX_PROMPT_IMAGE_BYTES} bytes",
                            decoded.len()
                        );
                    }
                    has_payload = true;
                }
            }
        }
        if !has_payload {
            anyhow::bail!("message has no text or image content");
        }
        Ok(())
    }
}

const MAX_PROMPT_IMAGE_BYTES: usize = 20 * 1024 * 1024;

pub(crate) fn image_media_type(mime_type: &str) -> Option<rig::message::ImageMediaType> {
    use rig::message::MimeType as _;

    let mime_type = mime_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    rig::message::ImageMediaType::from_mime_type(&mime_type)
        .or_else(|| (mime_type == "image/jpg").then_some(rig::message::ImageMediaType::JPEG))
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "mode", content = "content", rename_all = "snake_case")]
pub enum SystemPromptSelection {
    #[default]
    Inherit,
    Append(String),
    Replace(String),
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "mode", content = "names", rename_all = "snake_case")]
pub enum CapabilitySelection {
    #[default]
    All,
    Only(Vec<String>),
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentSpec {
    pub provider: String,
    pub model: String,
    pub thinking: ThinkingLevel,
    pub working_directory: PathBuf,
    pub parent_session_id: Option<String>,
    pub system_prompt: SystemPromptSelection,
    pub tools: CapabilitySelection,
    pub max_output_tokens: Option<usize>,
    #[serde(default)]
    depth: u8,
}

impl AgentSpec {
    pub fn root(
        provider: impl Into<String>,
        model: impl Into<String>,
        thinking: ThinkingLevel,
        working_directory: impl Into<PathBuf>,
    ) -> Self {
        Self {
            provider: provider.into(),
            model: model.into(),
            thinking,
            working_directory: working_directory.into(),
            parent_session_id: None,
            system_prompt: SystemPromptSelection::Inherit,
            tools: CapabilitySelection::All,
            max_output_tokens: None,
            depth: ROOT_AGENT_DEPTH,
        }
    }

    pub fn new(
        provider: impl Into<String>,
        model: impl Into<String>,
        thinking: ThinkingLevel,
        working_directory: impl Into<PathBuf>,
        parent_session_id: impl Into<String>,
    ) -> Self {
        Self {
            provider: provider.into(),
            model: model.into(),
            thinking,
            working_directory: working_directory.into(),
            parent_session_id: Some(parent_session_id.into()),
            system_prompt: SystemPromptSelection::Inherit,
            tools: CapabilitySelection::All,
            max_output_tokens: None,
            depth: 0,
        }
    }

    #[cfg(all(test, feature = "agent"))]
    pub(crate) fn assign_depth(&mut self, depth: u8) {
        self.depth = depth;
    }

    pub fn append_system_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.system_prompt = SystemPromptSelection::Append(prompt.into());
        self
    }

    pub fn replace_system_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.system_prompt = SystemPromptSelection::Replace(prompt.into());
        self
    }

    pub fn with_tools(mut self, tools: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.tools = CapabilitySelection::Only(tools.into_iter().map(Into::into).collect());
        self
    }

    pub fn with_max_output_tokens(mut self, max_output_tokens: usize) -> Self {
        self.max_output_tokens = Some(max_output_tokens);
        self
    }

    pub fn depth(&self) -> u8 {
        self.depth
    }
}

#[derive(Clone, Debug)]
pub enum SessionChoice {
    New,
    Latest,
    Existing(String),
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ThinkingLevel {
    #[default]
    Off,
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl ThinkingLevel {
    pub const ALL: [Self; 7] = [
        Self::Off,
        Self::Minimal,
        Self::Low,
        Self::Medium,
        Self::High,
        Self::Xhigh,
        Self::Max,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
        }
    }

    pub const fn enabled(self) -> bool {
        !matches!(self, Self::Off)
    }

    pub const fn budget(self) -> u64 {
        match self {
            Self::Off => 0,
            Self::Minimal => 1_024,
            Self::Low => 2_048,
            Self::Medium => 8_192,
            Self::High | Self::Xhigh | Self::Max => 16_384,
        }
    }
}

impl std::fmt::Display for ThinkingLevel {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl std::str::FromStr for ThinkingLevel {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        match value.to_ascii_lowercase().as_str() {
            "off" => Ok(Self::Off),
            "minimal" => Ok(Self::Minimal),
            "low" => Ok(Self::Low),
            "medium" => Ok(Self::Medium),
            "high" => Ok(Self::High),
            "xhigh" => Ok(Self::Xhigh),
            "max" => Ok(Self::Max),
            _ => bail!(
                "thinking level must be one of off, minimal, low, medium, high, xhigh, or max"
            ),
        }
    }
}
