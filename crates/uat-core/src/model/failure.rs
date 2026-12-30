#[cfg(feature = "model")]
use chrono::{DateTime, Utc};
#[cfg(feature = "model")]
use http::HeaderMap;
#[cfg(feature = "model")]
use rig::completion::CompletionError;
use std::fmt;
use std::time::Duration;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ModelFailureKind {
    ContextOverflow,
    RateLimit,
    Timeout,
    Network,
    Server,
    Conflict,
    EmptyResponse,
    Authentication,
    Quota,
    Client,
    MalformedToolInput,
    Other,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ModelFailurePhase {
    Request,
    Stream,
    Response,
}

#[derive(Debug)]
pub struct ModelFailure {
    kind: ModelFailureKind,
    phase: ModelFailurePhase,
    status: Option<http::StatusCode>,
    retry_after: Option<Duration>,
    provider_request_id: Option<String>,
    message: String,
}

impl ModelFailure {
    /// Construct a classified model failure with `Request` phase and no HTTP metadata.
    pub fn new(kind: ModelFailureKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            phase: ModelFailurePhase::Request,
            status: None,
            retry_after: None,
            provider_request_id: None,
            message: message.into(),
        }
    }

    #[cfg(feature = "model")]
    pub(super) fn from_completion_error(
        error: CompletionError,
        phase: ModelFailurePhase,
        provider: &str,
    ) -> Self {
        let status = error.provider_response_status();
        let headers = error.provider_response_headers();
        let provider_request_id = error
            .provider_request_id()
            .map(str::to_string)
            .or_else(|| request_id_from_headers(headers));
        let message = error.to_string();
        let diagnostic = error.provider_response_body().unwrap_or(&message);
        let retry_after =
            parse_retry_after(headers).or_else(|| parse_google_retry_info(diagnostic));
        let kind = classify_model_failure(&error, status, diagnostic, provider);
        Self {
            kind,
            phase,
            status,
            retry_after,
            provider_request_id,
            message,
        }
    }

    #[cfg(feature = "model")]
    pub(crate) fn empty_response() -> Self {
        Self {
            kind: ModelFailureKind::EmptyResponse,
            phase: ModelFailurePhase::Response,
            status: None,
            retry_after: None,
            provider_request_id: None,
            message: "model returned no assistant content".to_string(),
        }
    }

    pub fn kind(&self) -> ModelFailureKind {
        self.kind
    }

    pub fn phase(&self) -> ModelFailurePhase {
        self.phase
    }

    pub fn status(&self) -> Option<http::StatusCode> {
        self.status
    }

    pub fn retry_after(&self) -> Option<Duration> {
        self.retry_after
    }

    pub fn provider_request_id(&self) -> Option<&str> {
        self.provider_request_id.as_deref()
    }
}

impl fmt::Display for ModelFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let phase = match self.phase {
            ModelFailurePhase::Request => "request",
            ModelFailurePhase::Stream => "stream",
            ModelFailurePhase::Response => "response",
        };
        write!(formatter, "model {phase} failed: {}", self.message)?;
        if let Some(request_id) = self
            .provider_request_id
            .as_deref()
            .filter(|request_id| !self.message.contains(request_id))
        {
            write!(formatter, " (request id: {request_id})")?;
        }
        Ok(())
    }
}

impl std::error::Error for ModelFailure {}

#[cfg(feature = "model")]
fn classify_model_failure(
    error: &CompletionError,
    status: Option<http::StatusCode>,
    diagnostic: &str,
    provider: &str,
) -> ModelFailureKind {
    let diagnostic = diagnostic.to_ascii_lowercase();
    if contains_any(
        &diagnostic,
        &[
            "insufficient_quota",
            "quota exceeded",
            "usage limit reached",
            "monthly usage limit",
            "available balance",
            "out of budget",
            "billing",
        ],
    ) {
        return ModelFailureKind::Quota;
    }
    if status.is_none_or(|status| status.is_success()) {
        if contains_any(
            &diagnostic,
            &[
                "rate_limit_error",
                "rate_limit_exceeded",
                "too_many_requests",
                "resource_exhausted",
                "rate limit",
                "too many requests",
            ],
        ) {
            return ModelFailureKind::RateLimit;
        }
        if contains_any(
            &diagnostic,
            &[
                "overloaded_error",
                "server_error",
                "internal_server_error",
                "service_unavailable",
                "api_error",
                "service unavailable",
                "temporarily unavailable",
                "server is overloaded",
                "currently experiencing high demand",
                "model is at capacity",
                "server_busy",
                "servers are currently busy",
            ],
        ) {
            return ModelFailureKind::Server;
        }
    }
    match status {
        Some(http::StatusCode::UNAUTHORIZED | http::StatusCode::FORBIDDEN) => {
            ModelFailureKind::Authentication
        }
        Some(http::StatusCode::REQUEST_TIMEOUT) => ModelFailureKind::Timeout,
        Some(http::StatusCode::CONFLICT) => ModelFailureKind::Conflict,
        Some(http::StatusCode::TOO_MANY_REQUESTS) => ModelFailureKind::RateLimit,
        Some(http::StatusCode::PAYLOAD_TOO_LARGE) => ModelFailureKind::ContextOverflow,
        Some(status) if status.is_server_error() => ModelFailureKind::Server,
        Some(status) if status.is_client_error() => {
            if looks_like_context_overflow(&diagnostic)
                || looks_like_cerebras_bodyless_overflow(&diagnostic, provider)
            {
                ModelFailureKind::ContextOverflow
            } else {
                ModelFailureKind::Client
            }
        }
        _ if looks_like_context_overflow(&diagnostic)
            || looks_like_cerebras_bodyless_overflow(&diagnostic, provider) =>
        {
            ModelFailureKind::ContextOverflow
        }
        _ if looks_like_malformed_tool_input(&diagnostic) => ModelFailureKind::MalformedToolInput,
        _ if looks_like_timeout(&diagnostic) => ModelFailureKind::Timeout,
        _ if looks_like_network_failure(&diagnostic) => ModelFailureKind::Network,
        _ => match error {
            CompletionError::HttpError(rig::http_client::Error::Instance(_))
            | CompletionError::HttpError(rig::http_client::Error::StreamEnded) => {
                ModelFailureKind::Network
            }
            _ => ModelFailureKind::Other,
        },
    }
}

#[cfg(feature = "model")]
pub(crate) fn looks_like_context_overflow(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    if contains_any(
        &message,
        &[
            "rate limit",
            "too many requests",
            "throttling error",
            "service unavailable",
        ],
    ) {
        return false;
    }
    contains_any(
        &message,
        &[
            "prompt is too long",
            "request_too_large",
            "input is too long for requested model",
            "exceeds the context window",
            "maximum context length",
            // Strata reports overflow as "prompt (N tokens) + max tokens (N)
            // exceeds the context (N)" or "... leaves no room to answer in
            // the context (N)"; both must trigger rollover, while its
            // output-limit phrasing "exceeds the output limit" must not.
            "exceeds the context (",
            "leaves no room to answer",
            "input token count",
            "maximum prompt length",
            "reduce the length of the messages",
            "maximum allowed input length",
            "longer than the model's context length",
            "exceeds the available context size",
            "greater than the context length",
            "context window exceeds limit",
            "exceeded model token limit",
            "model_context_window_exceeded",
            "prompt too long",
            "prompt exceeds max length",
            "configured context size",
            "range of input length should be",
            "context_length_exceeded",
            "context length exceeded",
            "too many tokens",
            "token limit exceeded",
        ],
    )
}

/// Bodyless 400/413 responses only read as context overflow for Cerebras;
/// other providers return bodyless client errors for unrelated reasons.
#[cfg(feature = "model")]
pub(crate) fn looks_like_cerebras_bodyless_overflow(message: &str, provider: &str) -> bool {
    if provider != "cerebras" {
        return false;
    }
    let message = message.to_ascii_lowercase();
    message.starts_with("400 status code (no body)")
        || message.starts_with("413 status code (no body)")
}

#[cfg(feature = "model")]
fn looks_like_timeout(message: &str) -> bool {
    contains_any(
        message,
        &[
            "timed out",
            "timeout",
            "deadline exceeded",
            "operation timed out",
        ],
    )
}

/// The streaming assembler's own defect report: the provider finished the
/// turn (`tool_calls` or `stop`) but a tool call's accumulated arguments
/// never parsed as JSON. Hosted models produce such samples stochistically —
/// an invalid escape or a self-truncated payload — so a fresh attempt is the
/// recovery, not a session abort.
#[cfg(feature = "model")]
fn looks_like_malformed_tool_input(message: &str) -> bool {
    message.contains("arrived with malformed json input")
}

#[cfg(feature = "model")]
fn looks_like_network_failure(message: &str) -> bool {
    contains_any(
        message,
        &[
            "connection lost",
            "connection reset",
            "connection refused",
            "connection closed",
            "socket hang up",
            "broken pipe",
            "network error",
            "network connection",
            "error sending request",
            "error decoding response body",
            "unexpected eof",
            "premature end",
            "stream ended",
            "incomplete message",
            // ERR_HTTP2_STREAM_CANCEL: the pending stream was canceled before
            // the request was ever sent, so a retry is safe.
            "pending stream has been canceled",
            "dns error",
            "failed to lookup address",
            "enotfound",
            "eai_again",
        ],
    )
}

#[cfg(feature = "model")]
fn contains_any(message: &str, patterns: &[&str]) -> bool {
    patterns.iter().any(|pattern| message.contains(pattern))
}

#[cfg(feature = "model")]
fn request_id_from_headers(headers: Option<&HeaderMap>) -> Option<String> {
    let headers = headers?;
    ["x-request-id", "request-id", "x-goog-request-id"]
        .iter()
        .find_map(|name| headers.get(*name)?.to_str().ok())
        .filter(|request_id| !request_id.is_empty())
        .map(str::to_string)
}

#[cfg(feature = "model")]
fn parse_retry_after(headers: Option<&HeaderMap>) -> Option<Duration> {
    parse_retry_after_at(headers, Utc::now())
}

#[cfg(feature = "model")]
pub(super) fn parse_retry_after_at(
    headers: Option<&HeaderMap>,
    now: DateTime<Utc>,
) -> Option<Duration> {
    let headers = headers?;
    if let Some(milliseconds) = headers
        .get("retry-after-ms")
        .and_then(|value| value.to_str().ok())
        .and_then(parse_nonnegative_number)
    {
        return Duration::try_from_secs_f64(milliseconds / 1_000.0).ok();
    }
    let value = headers
        .get(http::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim();
    if let Some(seconds) = parse_nonnegative_number(value) {
        return Duration::try_from_secs_f64(seconds).ok();
    }
    let requested = DateTime::parse_from_rfc2822(value)
        .ok()?
        .with_timezone(&Utc);
    requested.signed_duration_since(now).to_std().ok()
}

#[cfg(feature = "model")]
fn parse_nonnegative_number(value: &str) -> Option<f64> {
    value
        .parse::<f64>()
        .ok()
        .filter(|value| value.is_finite() && *value >= 0.0)
}

#[cfg(feature = "model")]
fn parse_google_retry_info(body: &str) -> Option<Duration> {
    fn find(value: &serde_json::Value) -> Option<Duration> {
        match value {
            serde_json::Value::Object(object) => {
                let is_retry_info = object
                    .get("@type")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|kind| kind.ends_with("google.rpc.RetryInfo"));
                if is_retry_info
                    && let Some(delay) = object
                        .get("retryDelay")
                        .and_then(serde_json::Value::as_str)
                        .and_then(|delay| delay.strip_suffix('s'))
                        .and_then(parse_nonnegative_number)
                        .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
                {
                    return Some(delay);
                }
                object.values().find_map(find)
            }
            serde_json::Value::Array(values) => values.iter().find_map(find),
            _ => None,
        }
    }

    serde_json::from_str(body).ok().as_ref().and_then(find)
}

#[cfg(all(test, feature = "model"))]
mod tests {
    use super::*;

    #[test]
    fn google_rpc_retry_info_is_used_when_headers_are_absent() {
        let body = r#"{
            "error": {"details": [{
                "@type": "type.googleapis.com/google.rpc.RetryInfo",
                "retryDelay": "3.250s"
            }]}
        }"#;
        assert_eq!(
            parse_google_retry_info(body),
            Some(Duration::from_millis(3_250))
        );
        assert_eq!(parse_google_retry_info("not JSON"), None);
    }
}
