use rig::completion::ToolDefinition;
use rig::message::Message;
use serde_json::Value;

pub const DEFAULT_ROLLOVER_RESERVE_TOKENS: usize = 16_384;
pub const MAX_HANDOFF_TOKENS: usize = 4_096;
const IMAGE_TOKENS: usize = 1_200;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RolloverSettings {
    pub enabled: bool,
    pub reserve_tokens: usize,
}

impl Default for RolloverSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            reserve_tokens: DEFAULT_ROLLOVER_RESERVE_TOKENS,
        }
    }
}

impl RolloverSettings {
    pub fn reserve_for(self, context_window: usize) -> usize {
        self.reserve_tokens.min(context_window / 4)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ContextAccuracy {
    Api,
    Hybrid,
    Estimated,
    Unknown,
}

#[derive(Clone, Copy, Debug)]
pub struct ContextUsage {
    pub tokens: usize,
    pub accuracy: ContextAccuracy,
}

pub fn estimate_tokens(system_prompt: &str, history: &[Message]) -> usize {
    estimate_request_tokens(system_prompt, history, &[])
}

pub fn estimate_request_tokens(
    system_prompt: &str,
    history: &[Message],
    tools: &[ToolDefinition],
) -> usize {
    text_tokens(system_prompt)
        .saturating_add(history.iter().map(estimate_message_tokens).sum::<usize>())
        .saturating_add(
            tools
                .iter()
                .filter_map(|tool| serde_json::to_value(tool).ok())
                .map(|tool| estimate_json_tokens(&tool))
                .sum::<usize>(),
        )
}

pub fn context_usage(
    system_prompt: &str,
    history: &[Message],
    tools: &[ToolDefinition],
    latest_api_usage: Option<(usize, usize)>,
    after_boundary: bool,
) -> ContextUsage {
    if let Some((message_index, tokens)) = latest_api_usage.filter(|(_, tokens)| *tokens > 0) {
        let trailing = history
            .get(message_index.saturating_add(1)..)
            .unwrap_or_default();
        let trailing_tokens = trailing.iter().map(estimate_message_tokens).sum::<usize>();
        return ContextUsage {
            tokens: tokens.saturating_add(trailing_tokens),
            accuracy: if trailing.is_empty() {
                ContextAccuracy::Api
            } else {
                ContextAccuracy::Hybrid
            },
        };
    }
    ContextUsage {
        tokens: estimate_request_tokens(system_prompt, history, tools),
        accuracy: if after_boundary {
            ContextAccuracy::Unknown
        } else {
            ContextAccuracy::Estimated
        },
    }
}

pub fn should_rollover_usage(
    context_tokens: usize,
    context_window: usize,
    settings: RolloverSettings,
) -> bool {
    settings.enabled
        && context_tokens > context_window.saturating_sub(settings.reserve_for(context_window))
}

fn text_tokens(text: &str) -> usize {
    let (ascii, non_ascii) = text.chars().fold((0usize, 0usize), |counts, character| {
        if character.is_ascii() {
            (counts.0 + 1, counts.1)
        } else {
            (counts.0, counts.1 + 1)
        }
    });
    ascii_tokens(ascii).saturating_add(non_ascii)
}

fn ascii_tokens(ascii: usize) -> usize {
    (ascii.saturating_mul(2)).div_ceil(7)
}

pub fn estimate_text_tokens(text: &str) -> usize {
    text_tokens(text)
}

fn estimate_message_tokens(message: &Message) -> usize {
    serde_json::to_value(message)
        .map(|message| estimate_json_tokens(&message))
        .unwrap_or_default()
}

fn estimate_json_tokens(value: &Value) -> usize {
    match value {
        Value::Object(fields) if fields.get("type").and_then(Value::as_str) == Some("image") => {
            IMAGE_TOKENS
        }
        Value::Object(fields) => fields
            .iter()
            .map(|(key, value)| text_tokens(key).saturating_add(estimate_json_tokens(value)))
            .sum(),
        Value::Array(values) => values.iter().map(estimate_json_tokens).sum(),
        Value::String(text) => text_tokens(text),
        Value::Number(number) => text_tokens(&number.to_string()),
        Value::Bool(_) | Value::Null => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rig::message::UserContent;

    #[test]
    fn request_estimate_includes_registered_tools() {
        let history = vec![Message::user("hello")];
        let without_tools = estimate_request_tokens("system", &history, &[]);
        let with_tools = estimate_request_tokens(
            "system",
            &history,
            &[ToolDefinition {
                name: "read".to_string(),
                description: "Read a file".to_string(),
                parameters: serde_json::json!({"type": "object"}),
            }],
        );
        assert!(with_tools > without_tools);
    }

    #[test]
    fn ascii_text_is_estimated_at_three_and_a_half_characters_per_token() {
        assert_eq!(estimate_text_tokens(""), 0);
        assert_eq!(estimate_text_tokens("1234567"), 2);
    }

    #[test]
    fn api_usage_is_the_baseline_and_only_trailing_messages_are_estimated() {
        let history = vec![Message::user("hello"), Message::assistant("hi")];
        let usage = context_usage("system", &history, &[], Some((0, 10_000)), false);
        assert_eq!(usage.tokens, 10_000 + estimate_tokens("", &history[1..]));
        assert_eq!(usage.accuracy, ContextAccuracy::Hybrid);
    }

    #[test]
    fn image_estimate_does_not_scale_with_base64_size() {
        let small = Message::User {
            content: vec![UserContent::image_base64("AA==", None, None)],
        };
        let large = Message::User {
            content: vec![UserContent::image_base64("A".repeat(100_000), None, None)],
        };
        assert_eq!(estimate_tokens("", &[small]), estimate_tokens("", &[large]));
    }
}
