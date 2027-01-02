//! Direct provider configuration for embedded model clients.

use super::rig_backend::{RigBackend, RigRequestOptions};
use super::{ModelBackend, ModelDelta, ModelRequest, ModelResponse};
use crate::catalog::{CatalogModel, ModelCatalog, ModelLimits, ThinkingLevel};
use crate::config::AuthKind;
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use http::{HeaderMap, HeaderName, HeaderValue};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use tokio::sync::mpsc;

const DEFAULT_API: &str = "openai-completions";
const DEFAULT_PROVIDER: &str = "custom";
const SUPPORTED_APIS: [&str; 4] = [
    "openai-completions",
    "openai-responses",
    "anthropic-messages",
    "google-generative-ai",
];

/// Builds a provider backend from an explicit model, endpoint, and API key
/// without reading or writing UAT configuration files.
#[derive(Clone)]
pub struct DirectModelBuilder {
    model: CatalogModel,
    api_key: String,
    thinking: ThinkingLevel,
    headers: Vec<(String, String)>,
    context_window: Option<usize>,
    max_output_tokens: Option<u64>,
    session_id: Option<String>,
    strip_x_api_key: bool,
}

impl DirectModelBuilder {
    pub fn new(
        model: impl Into<String>,
        base_url: impl Into<String>,
        api_key: impl Into<String>,
    ) -> Self {
        let model = model.into();
        Self {
            model: CatalogModel {
                name: model.clone(),
                id: model,
                api: DEFAULT_API.to_string(),
                provider: DEFAULT_PROVIDER.to_string(),
                base_url: base_url.into().trim().to_string(),
                headers: BTreeMap::new(),
                metadata: BTreeMap::new(),
            },
            api_key: api_key.into(),
            thinking: ThinkingLevel::Off,
            headers: Vec::new(),
            context_window: None,
            max_output_tokens: None,
            session_id: None,
            strip_x_api_key: false,
        }
    }

    /// Loads a catalog model definition from `directory` without refreshing
    /// it over the network or writing to disk.
    pub async fn from_catalog(
        directory: &Path,
        provider: &str,
        model_id: &str,
        api_key: impl Into<String>,
    ) -> Result<Self> {
        let catalog = ModelCatalog::load(directory, true).await?;
        let model = catalog.model(provider, model_id).await.ok_or_else(|| {
            anyhow::anyhow!(
                "model {provider}/{model_id} is not available in the model catalog at {}",
                directory.display()
            )
        })?;
        Ok(Self {
            model,
            api_key: api_key.into(),
            thinking: ThinkingLevel::Off,
            headers: Vec::new(),
            context_window: None,
            max_output_tokens: None,
            session_id: None,
            strip_x_api_key: false,
        })
    }

    /// Sets the provider protocol: `"openai-completions"` (the default),
    /// `"openai-responses"`, `"anthropic-messages"`, or
    /// `"google-generative-ai"`.
    pub fn api(mut self, api: impl Into<String>) -> Self {
        self.model.api = api.into();
        self
    }

    pub fn provider(mut self, provider: impl Into<String>) -> Self {
        self.model.provider = provider.into();
        self
    }

    /// Override only image input support. Without this call the catalog decides.
    pub fn image_input(mut self, enabled: bool) -> Self {
        let mut inputs = self
            .model
            .metadata
            .get("input")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_else(|| vec![Value::from("text")]);
        inputs.retain(|input| input != "image");
        if enabled {
            inputs.push(Value::from("image"));
        }
        self.model
            .metadata
            .insert("input".into(), Value::Array(inputs));
        self
    }

    /// Requests a thinking level. Non-off levels mark the model as reasoning
    /// and allow the requested level through request clamping.
    pub fn thinking(mut self, level: ThinkingLevel) -> Self {
        self.thinking = level;
        self
    }

    /// Adds a header sent verbatim with every request; a later header with the
    /// same name replaces an earlier one.
    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    pub fn headers<I, K, V>(mut self, headers: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        for (name, value) in headers {
            self.headers.push((name.into(), value.into()));
        }
        self
    }

    pub fn context_window(mut self, tokens: usize) -> Self {
        self.context_window = Some(tokens);
        self
    }

    pub fn max_output_tokens(mut self, tokens: u64) -> Self {
        self.max_output_tokens = Some(tokens);
        self
    }

    pub fn session_id(mut self, id: impl Into<String>) -> Self {
        self.session_id = Some(id.into());
        self
    }

    /// Removes the provider client's `x-api-key` header before sending, for
    /// gateways that authenticate only through `Authorization` or custom
    /// headers.
    pub fn strip_x_api_key(mut self, strip: bool) -> Self {
        self.strip_x_api_key = strip;
        self
    }

    pub fn catalog_model(&self) -> CatalogModel {
        let mut model = self.model.clone();
        if model.name.trim().is_empty() {
            model.name = model.id.clone();
        }
        if let Some(tokens) = self.context_window {
            model
                .metadata
                .insert("contextWindow".to_string(), Value::from(tokens));
        }
        if let Some(tokens) = self.max_output_tokens {
            model
                .metadata
                .insert("maxTokens".to_string(), Value::from(tokens));
        }
        apply_thinking_metadata(&mut model.metadata, self.thinking);
        model
    }

    pub fn limits(&self) -> ModelLimits {
        self.catalog_model().limits()
    }

    pub async fn build(&self) -> Result<DirectModelBackend> {
        self.validate()?;
        let model = self.catalog_model();
        let backend = RigBackend::new_with_options(
            &model,
            &self.api_key,
            &BTreeMap::new(),
            AuthKind::ApiKey,
            self.thinking,
            self.session_id.as_deref(),
            RigRequestOptions {
                extra_headers: self.header_map()?,
                strip_x_api_key: self.strip_x_api_key,
            },
        )
        .await?;
        Ok(DirectModelBackend {
            inner: Arc::new(backend),
            limits: model.limits(),
            api: model.api,
        })
    }

    pub async fn build_shared(&self) -> Result<Arc<dyn ModelBackend>> {
        Ok(Arc::new(self.build().await?))
    }

    fn validate(&self) -> Result<()> {
        if self.model.id.trim().is_empty() {
            bail!("model id must not be empty");
        }
        if self.model.base_url.trim().is_empty() {
            bail!("base_url must not be empty");
        }
        validate_api(&self.model.api)?;
        if self.context_window == Some(0) {
            bail!("context_window must be greater than zero");
        }
        if self.max_output_tokens == Some(0) {
            bail!("max_output_tokens must be greater than zero");
        }
        Ok(())
    }

    fn header_map(&self) -> Result<HeaderMap> {
        let mut headers = HeaderMap::new();
        for (name, value) in &self.headers {
            let header_name = HeaderName::from_bytes(name.as_bytes())
                .with_context(|| format!("invalid HTTP header name {name:?}"))?;
            let header_value = HeaderValue::from_str(value)
                .with_context(|| format!("invalid value for HTTP header {name:?}"))?;
            headers.insert(header_name, header_value);
        }
        Ok(headers)
    }
}

/// A model backend built by [`DirectModelBuilder`] that keeps its limits
/// available alongside the [`ModelBackend`] implementation.
pub struct DirectModelBackend {
    inner: Arc<dyn ModelBackend>,
    limits: ModelLimits,
    api: String,
}

impl DirectModelBackend {
    pub fn limits(&self) -> &ModelLimits {
        &self.limits
    }

    pub fn api(&self) -> &str {
        &self.api
    }
}

#[async_trait]
impl ModelBackend for DirectModelBackend {
    async fn prepare(&self) -> Result<()> {
        self.inner.prepare().await
    }

    async fn complete(
        &self,
        request: ModelRequest,
        deltas: mpsc::UnboundedSender<ModelDelta>,
    ) -> Result<ModelResponse> {
        self.inner.complete(request, deltas).await
    }

    fn accepts_image_input(&self) -> bool {
        self.inner.accepts_image_input()
    }

    fn desired_max_output_tokens(&self) -> usize {
        self.inner.desired_max_output_tokens()
    }
}

fn validate_api(api: &str) -> Result<()> {
    if SUPPORTED_APIS.contains(&api) {
        return Ok(());
    }
    let supported = SUPPORTED_APIS
        .iter()
        .map(|api| format!("\"{api}\""))
        .collect::<Vec<_>>()
        .join(", ");
    match api {
        "antigravity" => bail!(
            "model API \"antigravity\" requires Google OAuth and a configuration directory; use an API-key protocol instead: {supported}"
        ),
        "openai-codex-responses" => bail!(
            "model API \"openai-codex-responses\" requires ChatGPT/Codex subscription OAuth; use an API-key protocol instead: {supported}"
        ),
        "pi-messages" => bail!(
            "model API \"pi-messages\" requires stored UAT credentials; use an API-key protocol instead: {supported}"
        ),
        other => bail!("unsupported model API {other:?}; expected one of {supported}"),
    }
}

fn apply_thinking_metadata(metadata: &mut BTreeMap<String, Value>, level: ThinkingLevel) {
    if !level.enabled() {
        return;
    }
    metadata.insert("reasoning".to_string(), Value::Bool(true));
    let mapped = metadata
        .get("thinkingLevelMap")
        .and_then(Value::as_object)
        .and_then(|map| map.get(level.as_str()));
    let supported = match mapped {
        Some(Value::Null) => false,
        Some(_) => true,
        None => !matches!(level, ThinkingLevel::Xhigh | ThinkingLevel::Max),
    };
    if supported {
        return;
    }
    let map = metadata
        .entry("thinkingLevelMap".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if let Some(map) = map.as_object_mut() {
        map.insert(
            level.as_str().to_string(),
            Value::String(level.as_str().to_string()),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::failure::ModelFailurePhase;
    use crate::model::{ModelFailureKind, model_failure, model_failure_kind, model_retry_policy};
    use crate::test_http::{self, MockResponse};
    use rig::message::{AssistantContent, Message};
    use serde_json::json;

    fn sse(events: Vec<Value>) -> String {
        let mut body = events
            .into_iter()
            .map(|event| format!("data: {event}\n\n"))
            .collect::<String>();
        body.push_str("data: [DONE]\n\n");
        body
    }

    async fn complete_text(backend: &DirectModelBackend) -> Result<ModelResponse> {
        let (deltas, _) = mpsc::unbounded_channel();
        backend
            .complete(
                ModelRequest::new("system", vec![Message::user("hello")]),
                deltas,
            )
            .await
    }

    #[tokio::test]
    async fn completes_text_and_streams_deltas() {
        let body = sse(vec![
            json!({
                "id": "chatcmpl-1",
                "model": "mock-model",
                "choices": [{
                    "index": 0,
                    "delta": {"role": "assistant", "content": "hello from mock"},
                    "finish_reason": null
                }]
            }),
            json!({
                "id": "chatcmpl-1",
                "model": "mock-model",
                "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]
            }),
        ]);
        let server =
            test_http::serve(vec![MockResponse::text(200, "text/event-stream", body)]).await;
        let backend = DirectModelBuilder::new("mock-model", server.url("v1"), "test-key")
            .build()
            .await
            .unwrap();
        let (deltas, mut received) = mpsc::unbounded_channel();
        let response = backend
            .complete(
                ModelRequest::new("system", vec![Message::user("hello")]),
                deltas,
            )
            .await
            .unwrap();
        let mut streamed = Vec::new();
        while let Ok(delta) = received.try_recv() {
            streamed.push(delta);
        }
        server.requests().await;

        assert!(
            response
                .content
                .iter()
                .any(|content| matches!(content, AssistantContent::Text(text) if text.text == "hello from mock"))
        );
        assert!(
            streamed
                .iter()
                .any(|delta| matches!(delta, ModelDelta::Text(text) if text == "hello from mock"))
        );
        assert_eq!(
            response.finish_reason,
            Some(rig::completion::FinishReason::Stop)
        );
    }

    #[tokio::test]
    async fn completes_tool_call() {
        let body = sse(vec![
            json!({
                "id": "chatcmpl-1",
                "model": "mock-model",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "role": "assistant",
                        "tool_calls": [{
                            "index": 0,
                            "id": "call_1",
                            "type": "function",
                            "function": {"name": "read", "arguments": ""}
                        }]
                    },
                    "finish_reason": null
                }]
            }),
            json!({
                "id": "chatcmpl-1",
                "model": "mock-model",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "function": {"arguments": "{\"path\":\"README.md\"}"}
                        }]
                    },
                    "finish_reason": null
                }]
            }),
            json!({
                "id": "chatcmpl-1",
                "model": "mock-model",
                "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]
            }),
        ]);
        let server =
            test_http::serve(vec![MockResponse::text(200, "text/event-stream", body)]).await;
        let backend = DirectModelBuilder::new("mock-model", server.url("v1"), "test-key")
            .build()
            .await
            .unwrap();
        let response = complete_text(&backend).await.unwrap();
        server.requests().await;

        let call = response
            .content
            .iter()
            .find_map(|content| match content {
                AssistantContent::ToolCall(call) => Some(call),
                _ => None,
            })
            .expect("response should contain a tool call");
        assert_eq!(call.function.name, "read");
        assert_eq!(call.function.arguments, json!({"path": "README.md"}));
    }

    #[tokio::test]
    async fn classifies_provider_failures() {
        for (status, body, expected) in [
            (
                401,
                r#"{"error":{"message":"invalid api key"}}"#,
                ModelFailureKind::Authentication,
            ),
            (
                429,
                r#"{"error":{"message":"rate limit reached"}}"#,
                ModelFailureKind::RateLimit,
            ),
            (
                400,
                r#"{"error":{"message":"This model's maximum context length is 8192 tokens","code":"context_length_exceeded"}}"#,
                ModelFailureKind::ContextOverflow,
            ),
            (
                500,
                r#"{"error":{"message":"internal failure"}}"#,
                ModelFailureKind::Server,
            ),
        ] {
            let server = test_http::serve(vec![MockResponse::json(status, body.to_string())]).await;
            let backend = DirectModelBuilder::new("mock-model", server.url("v1"), "test-key")
                .build()
                .await
                .unwrap();
            let error = complete_text(&backend).await.err().unwrap();
            server.requests().await;

            assert_eq!(
                model_failure_kind(&error),
                Some(expected),
                "status {status}"
            );
            let failure = model_failure(&error).unwrap();
            assert_eq!(failure.kind(), expected);
            assert!(matches!(
                failure.phase(),
                ModelFailurePhase::Request | ModelFailurePhase::Stream
            ));
            assert_eq!(failure.status(), http::StatusCode::from_u16(status).ok());
        }
    }

    #[tokio::test]
    async fn empty_response_is_preserved_in_the_error_chain() {
        let body = sse(vec![json!({
            "id": "chatcmpl-1",
            "model": "mock-model",
            "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]
        })]);
        let server =
            test_http::serve(vec![MockResponse::text(200, "text/event-stream", body)]).await;
        let backend = DirectModelBuilder::new("mock-model", server.url("v1"), "test-key")
            .build()
            .await
            .unwrap();
        let error = complete_text(&backend).await.err().unwrap();
        server.requests().await;

        assert_eq!(
            model_failure_kind(&error),
            Some(ModelFailureKind::EmptyResponse)
        );
        assert_eq!(
            model_failure(&error).unwrap().phase(),
            ModelFailurePhase::Response
        );
    }

    #[tokio::test]
    async fn sends_custom_headers_verbatim() {
        let body = sse(vec![json!({
            "id": "chatcmpl-1",
            "model": "mock-model",
            "choices": [{
                "index": 0,
                "delta": {"role": "assistant", "content": "ok"},
                "finish_reason": null
            }]
        })]);
        let server =
            test_http::serve(vec![MockResponse::text(200, "text/event-stream", body)]).await;
        let backend = DirectModelBuilder::new("mock-model", server.url("v1"), "test-key")
            .header("X-Custom-Header", "custom-value")
            .headers([("X-Literal", "$HOME")])
            .build()
            .await
            .unwrap();
        complete_text(&backend).await.unwrap();
        let requests = server.requests().await;
        let request = requests[0].to_ascii_lowercase();

        assert!(request.contains("x-custom-header: custom-value"));
        assert!(request.contains("x-literal: $home"));
    }

    #[tokio::test]
    async fn applies_thinking_level_to_requests() {
        let body = sse(vec![json!({
            "id": "chatcmpl-1",
            "model": "mock-model",
            "choices": [{
                "index": 0,
                "delta": {"role": "assistant", "content": "ok"},
                "finish_reason": null
            }]
        })]);
        let server =
            test_http::serve(vec![MockResponse::text(200, "text/event-stream", body)]).await;
        let builder = DirectModelBuilder::new("mock-model", server.url("v1"), "test-key")
            .thinking(ThinkingLevel::High);
        let model = builder.catalog_model();
        assert_eq!(model.metadata.get("reasoning"), Some(&Value::Bool(true)));
        let backend = builder.build().await.unwrap();
        complete_text(&backend).await.unwrap();
        let requests = server.requests().await;
        let (_, body) = requests[0].split_once("\r\n\r\n").unwrap();
        let payload: Value = serde_json::from_str(body).unwrap();

        assert_eq!(payload["reasoning_effort"], "high");
    }

    #[tokio::test]
    async fn builds_each_supported_api_key_protocol() {
        for api in SUPPORTED_APIS {
            let builder =
                DirectModelBuilder::new("mock-model", "https://example.test/v1", "test-key")
                    .api(api);
            let backend = builder.build().await.unwrap();
            assert_eq!(backend.api(), api);
            assert_eq!(backend.limits().context_window, 128_000);
            assert_eq!(backend.limits().max_tokens, 16_384);
            assert_eq!(backend.desired_max_output_tokens(), 16_384);
            let shared: Arc<dyn ModelBackend> = builder.build_shared().await.unwrap();
            assert_eq!(shared.desired_max_output_tokens(), 16_384);
        }
    }

    #[tokio::test]
    async fn direct_image_input_requires_opt_in() {
        let builder = DirectModelBuilder::new("mock-model", "https://example.test/v1", "test-key");
        assert!(!builder.build().await.unwrap().accepts_image_input());
        let enabled = builder.image_input(true);
        assert!(enabled.build().await.unwrap().accepts_image_input());
        assert!(enabled.catalog_model().accepts_input("text"));
    }

    #[test]
    fn limits_reflect_configured_window_and_output_tokens() {
        let builder = DirectModelBuilder::new("mock-model", "https://example.test/v1", "test-key")
            .context_window(32_000)
            .max_output_tokens(4_096);
        let limits = builder.limits();
        assert_eq!(limits.context_window, 32_000);
        assert_eq!(limits.max_tokens, 4_096);
        let model = builder.catalog_model();
        assert_eq!(model.context_window(), 32_000);
        assert_eq!(model.max_tokens(), 4_096);
    }

    #[tokio::test]
    async fn rejects_unsupported_protocols_and_invalid_inputs() {
        let error = DirectModelBuilder::new("mock-model", "http://127.0.0.1:9/v1", "test-key")
            .api("antigravity")
            .build()
            .await
            .err()
            .unwrap();
        assert!(error.to_string().contains("antigravity"));
        assert!(error.to_string().contains("openai-completions"));

        let error = DirectModelBuilder::new("mock-model", "http://127.0.0.1:9/v1", "test-key")
            .api("pi-messages")
            .build()
            .await
            .err()
            .unwrap();
        assert!(error.to_string().contains("pi-messages"));

        let error = DirectModelBuilder::new("mock-model", "http://127.0.0.1:9/v1", "test-key")
            .api("bogus")
            .build()
            .await
            .err()
            .unwrap();
        assert!(
            error
                .to_string()
                .contains("unsupported model API \"bogus\"")
        );

        let error = DirectModelBuilder::new(" ", "http://127.0.0.1:9/v1", "test-key")
            .build()
            .await
            .err()
            .unwrap();
        assert!(error.to_string().contains("model id"));

        let error = DirectModelBuilder::new("mock-model", "  ", "test-key")
            .build()
            .await
            .err()
            .unwrap();
        assert!(error.to_string().contains("base_url"));

        let error = DirectModelBuilder::new("mock-model", "http://127.0.0.1:9/v1", "test-key")
            .context_window(0)
            .build()
            .await
            .err()
            .unwrap();
        assert!(error.to_string().contains("context_window"));

        let error = DirectModelBuilder::new("mock-model", "http://127.0.0.1:9/v1", "test-key")
            .max_output_tokens(0)
            .build()
            .await
            .err()
            .unwrap();
        assert!(error.to_string().contains("max_output_tokens"));

        let error = DirectModelBuilder::new("mock-model", "http://127.0.0.1:9/v1", "test-key")
            .header("bad header", "value")
            .build()
            .await
            .err()
            .unwrap();
        assert!(error.to_string().contains("invalid HTTP header name"));
    }

    #[tokio::test]
    async fn builds_from_an_offline_catalog() {
        let body = sse(vec![json!({
            "id": "chatcmpl-1",
            "model": "catalog-model",
            "choices": [{
                "index": 0,
                "delta": {"role": "assistant", "content": "catalog ok"},
                "finish_reason": null
            }]
        })]);
        let server =
            test_http::serve(vec![MockResponse::text(200, "text/event-stream", body)]).await;
        let root = tempfile::tempdir().unwrap();
        let models = json!({
            "providers": {
                "mock-provider": {
                    "baseUrl": server.url("v1"),
                    "api": "openai-completions",
                    "models": [{
                        "id": "catalog-model",
                        "name": "Catalog Model",
                        "input": ["text", "image", "audio"],
                        "contextWindow": 64_000,
                        "maxTokens": 8_192
                    }]
                }
            }
        });
        tokio::fs::write(root.path().join("models.json"), models.to_string())
            .await
            .unwrap();

        let builder = DirectModelBuilder::from_catalog(
            root.path(),
            "mock-provider",
            "catalog-model",
            "test-key",
        )
        .await
        .unwrap();
        let model = builder.catalog_model();
        assert_eq!(model.provider, "mock-provider");
        assert_eq!(model.api, "openai-completions");
        assert_eq!(builder.limits().context_window, 64_000);
        assert_eq!(builder.limits().max_tokens, 8_192);
        assert!(model.accepts_input("image"));
        let without_images = builder.clone().image_input(false).catalog_model();
        assert!(!without_images.accepts_input("image"));
        assert!(without_images.accepts_input("audio"));
        assert!(without_images.accepts_input("text"));

        let backend = builder.build().await.unwrap();
        let response = complete_text(&backend).await.unwrap();
        server.requests().await;
        assert!(response.content.iter().any(
            |content| matches!(content, AssistantContent::Text(text) if text.text == "catalog ok")
        ));

        let error = DirectModelBuilder::from_catalog(
            root.path(),
            "mock-provider",
            "missing-model",
            "test-key",
        )
        .await
        .err()
        .unwrap();
        assert!(error.to_string().contains("not available"));
    }

    #[tokio::test]
    async fn direct_builder_does_not_touch_the_configuration_directory() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let config = root.path().join("config");
        let xdg_config = root.path().join("xdg-config");
        let xdg_data = root.path().join("xdg-data");
        let names = ["HOME", "UAT_CONFIG_DIR", "XDG_CONFIG_HOME", "XDG_DATA_HOME"];
        let values = [&home, &config, &xdg_config, &xdg_data];
        let previous = names.map(|name| (name, std::env::var_os(name)));
        let _guard = EnvGuard { previous };
        // SAFETY: this test restores every overridden variable before returning.
        unsafe {
            for (name, value) in names.iter().zip(values) {
                std::env::set_var(name, value);
            }
        }

        let body = sse(vec![json!({
            "id": "chatcmpl-1",
            "model": "mock-model",
            "choices": [{
                "index": 0,
                "delta": {"role": "assistant", "content": "no disk"},
                "finish_reason": null
            }]
        })]);
        let server =
            test_http::serve(vec![MockResponse::text(200, "text/event-stream", body)]).await;
        let backend = DirectModelBuilder::new("mock-model", server.url("v1"), "test-key")
            .build()
            .await
            .unwrap();
        complete_text(&backend).await.unwrap();
        server.requests().await;

        let mut entries = Vec::new();
        collect_paths(root.path(), &mut entries);
        assert!(entries.is_empty(), "unexpected files created: {entries:?}");
    }

    fn collect_paths(path: &Path, entries: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(path).unwrap() {
            let entry = entry.unwrap();
            entries.push(entry.path());
            if entry.file_type().unwrap().is_dir() {
                collect_paths(&entry.path(), entries);
            }
        }
    }

    struct EnvGuard {
        previous: [(&'static str, Option<std::ffi::OsString>); 4],
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            // SAFETY: restores the variables captured before this test ran.
            unsafe {
                for (name, value) in &self.previous {
                    match value {
                        Some(value) => std::env::set_var(name, value),
                        None => std::env::remove_var(name),
                    }
                }
            }
        }
    }

    #[test]
    fn request_builder_conveniences_estimate_context() {
        let tools = vec![rig::completion::ToolDefinition {
            name: "read".to_string(),
            description: "Read a file".to_string(),
            parameters: json!({"type": "object"}),
        }];
        let plain = ModelRequest::new("system", vec![Message::user("hello")]);
        let plain_context = plain.estimated_context;
        assert_eq!(
            plain_context,
            crate::context_meter::estimate_tokens(&plain.system, &plain.history)
        );
        assert!(plain.tools.is_empty());
        assert_eq!(plain.max_output_tokens, None);

        let with_tools = plain.with_tools(tools).with_max_output_tokens(512);
        assert_eq!(
            with_tools.estimated_context,
            crate::context_meter::estimate_request_tokens(
                &with_tools.system,
                &with_tools.history,
                &with_tools.tools
            )
        );
        assert!(with_tools.estimated_context > plain_context);
        assert_eq!(with_tools.max_output_tokens, Some(512));
    }

    #[test]
    fn timeout_classification_survives_into_anyhow() {
        let failure = super::super::failure::ModelFailure::from_completion_error(
            rig::completion::CompletionError::ResponseError("request timed out".to_string()),
            ModelFailurePhase::Stream,
            "custom",
        );
        let error = anyhow::Error::new(failure).context("outer wrapper");
        assert_eq!(model_failure_kind(&error), Some(ModelFailureKind::Timeout));
        assert_eq!(
            model_failure(&error).unwrap().phase(),
            ModelFailurePhase::Stream
        );
        assert!(model_retry_policy(ModelFailureKind::Timeout).is_some());
        assert!(model_failure(&anyhow::anyhow!("not a model failure")).is_none());
    }

    #[test]
    fn thinking_metadata_keeps_max_level_supported() {
        let model = DirectModelBuilder::new("mock-model", "https://example.test/v1", "test-key")
            .thinking(ThinkingLevel::Max)
            .catalog_model();
        assert!(model.supports_thinking_level(ThinkingLevel::Max));
        assert!(model.reasoning());
        assert_eq!(model.metadata["thinkingLevelMap"]["max"], json!("max"));
    }
}
