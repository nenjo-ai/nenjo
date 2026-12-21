//! Reliability wrapper providing exponential-backoff retries, provider fallback,
//! API key rotation, and model failover.

use crate::ModelProvider;
use crate::native::{
    NativeMediaJob, NativeMediaRequest, NativeMediaResponse, ProviderMediaCapabilities,
};
use async_trait::async_trait;
use futures_util::future::{Either, select};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

/// Local admission failures must not trigger provider retries or failover.
#[derive(Debug, thiserror::Error)]
pub enum ProviderAdmissionError {
    #[error("{pool}: queue is full (maximum {limit} waiting requests)")]
    QueueFull { pool: String, limit: usize },
    #[error(
        "{pool}: queue deadline exceeded after {seconds} seconds (capacity {limit}, waited {waited_ms}ms)"
    )]
    QueueTimeout {
        pool: String,
        seconds: u64,
        limit: usize,
        waited_ms: u64,
    },
}

/// Check if an error is non-retryable (client errors that won't resolve with retries).
fn is_non_retryable(err: &anyhow::Error) -> bool {
    if let Some(reqwest_err) = err.downcast_ref::<reqwest::Error>()
        && let Some(status) = reqwest_err.status()
    {
        let code = status.as_u16();
        return status.is_client_error() && code != 429 && code != 408;
    }
    let msg = err.to_string();
    for word in msg.split(|c: char| !c.is_ascii_digit()) {
        if let Ok(code) = word.parse::<u16>()
            && (400..500).contains(&code)
        {
            return code != 429 && code != 408;
        }
    }
    false
}

/// Check if an error is a rate-limit (429) error.
fn is_rate_limited(err: &anyhow::Error) -> bool {
    if let Some(reqwest_err) = err.downcast_ref::<reqwest::Error>()
        && let Some(status) = reqwest_err.status()
    {
        return status.as_u16() == 429;
    }
    let msg = err.to_string();
    msg.contains("429")
        && (msg.contains("Too Many") || msg.contains("rate") || msg.contains("limit"))
}

/// Try to extract a Retry-After value (in milliseconds) from an error message.
/// Looks for patterns like `Retry-After: 5` or `retry_after: 2.5` in the error string.
fn parse_retry_after_ms(err: &anyhow::Error) -> Option<u64> {
    let msg = err.to_string();
    let lower = msg.to_lowercase();

    // Look for "retry-after: <number>" or "retry_after: <number>"
    for prefix in &[
        "retry-after:",
        "retry_after:",
        "retry-after ",
        "retry_after ",
    ] {
        if let Some(pos) = lower.find(prefix) {
            let after = &msg[pos + prefix.len()..];
            let num_str: String = after
                .trim()
                .chars()
                .take_while(|c| c.is_ascii_digit() || *c == '.')
                .collect();
            if let Ok(secs) = num_str.parse::<f64>()
                && secs.is_finite()
                && secs >= 0.0
            {
                let millis = Duration::from_secs_f64(secs).as_millis();
                if let Ok(value) = u64::try_from(millis) {
                    return Some(value);
                }
            }
        }
    }
    None
}

fn stream_event_prevents_retry(event: &super::ProviderStreamEvent) -> bool {
    matches!(
        event,
        super::ProviderStreamEvent::TextDelta(_)
            | super::ProviderStreamEvent::ReasoningDelta(_)
            | super::ProviderStreamEvent::ProviderToolStarted(_)
            | super::ProviderStreamEvent::ProviderToolCompleted(_)
    )
}

/// Provider wrapper with retry, fallback, auth rotation, and model failover.
pub struct ReliableProvider {
    providers: Vec<(String, Box<dyn ModelProvider>)>,
    max_retries: u32,
    base_backoff_ms: u64,
    /// Extra API keys for rotation (index tracks round-robin position).
    api_keys: Vec<String>,
    key_index: AtomicUsize,
    /// Per-model fallback chains: model_name → [fallback_model_1, fallback_model_2, ...]
    model_fallbacks: HashMap<String, Vec<String>>,
}

impl ReliableProvider {
    pub fn new(
        providers: Vec<(String, Box<dyn ModelProvider>)>,
        max_retries: u32,
        base_backoff_ms: u64,
    ) -> Self {
        Self {
            providers,
            max_retries,
            base_backoff_ms: base_backoff_ms.max(50),
            api_keys: Vec::new(),
            key_index: AtomicUsize::new(0),
            model_fallbacks: HashMap::new(),
        }
    }

    /// Set additional API keys for round-robin rotation on rate-limit errors.
    pub fn with_api_keys(mut self, keys: Vec<String>) -> Self {
        self.api_keys = keys;
        self
    }

    /// Set per-model fallback chains.
    pub fn with_model_fallbacks(mut self, fallbacks: HashMap<String, Vec<String>>) -> Self {
        self.model_fallbacks = fallbacks;
        self
    }

    /// Build the list of models to try: [original, fallback1, fallback2, ...]
    fn model_chain<'a>(&'a self, model: &'a str) -> Vec<&'a str> {
        let mut chain = vec![model];
        if let Some(fallbacks) = self.model_fallbacks.get(model) {
            chain.extend(fallbacks.iter().map(|s| s.as_str()));
        }
        chain
    }

    /// Advance to the next API key and return it, or None if no extra keys configured.
    fn rotate_key(&self) -> Option<&str> {
        if self.api_keys.is_empty() {
            return None;
        }
        let idx = self.key_index.fetch_add(1, Ordering::Relaxed) % self.api_keys.len();
        Some(&self.api_keys[idx])
    }

    /// Compute backoff duration, respecting Retry-After if present.
    fn compute_backoff(&self, base: u64, err: &anyhow::Error) -> u64 {
        if let Some(retry_after) = parse_retry_after_ms(err) {
            // Use Retry-After but cap at 30s to avoid indefinite waits
            retry_after.min(30_000).max(base)
        } else {
            base
        }
    }
}

#[async_trait]
impl ModelProvider for ReliableProvider {
    async fn warmup(&self) -> anyhow::Result<()> {
        for (name, provider) in &self.providers {
            tracing::info!(provider = name, "Warming up provider connection pool");
            if let Err(e) = provider.warmup().await {
                tracing::warn!(provider = name, "Warmup failed (non-fatal): {e}");
            }
        }
        Ok(())
    }

    async fn chat(
        &self,
        request: super::ChatRequest<'_>,
        model: &str,
        temperature: f64,
    ) -> anyhow::Result<super::ChatResponse> {
        request.ensure_artifacts_prepared()?;
        let models = self.model_chain(model);
        let mut failures = Vec::new();

        for current_model in &models {
            for (provider_name, provider) in &self.providers {
                let mut backoff_ms = self.base_backoff_ms;

                for attempt in 0..=self.max_retries {
                    match provider.chat(request, current_model, temperature).await {
                        Ok(resp) => {
                            if attempt > 0 || *current_model != model {
                                tracing::info!(
                                    provider = provider_name,
                                    model = *current_model,
                                    attempt,
                                    original_model = model,
                                    "Provider recovered (failover/retry)"
                                );
                            }
                            return Ok(resp);
                        }
                        Err(e) => {
                            if e.downcast_ref::<ProviderAdmissionError>().is_some()
                                || e.downcast_ref::<crate::ResponseTerminationError>()
                                    .is_some()
                            {
                                return Err(e);
                            }
                            let non_retryable = is_non_retryable(&e);
                            let rate_limited = is_rate_limited(&e);

                            failures.push(format!(
                                "{provider_name}/{current_model} attempt {}/{}: {e}",
                                attempt + 1,
                                self.max_retries + 1
                            ));

                            if rate_limited && let Some(new_key) = self.rotate_key() {
                                tracing::info!(
                                    provider = provider_name,
                                    "Rate limited, rotated API key (key ending ...{})",
                                    &new_key[new_key.len().saturating_sub(4)..]
                                );
                            }

                            if non_retryable {
                                tracing::warn!(
                                    provider = provider_name,
                                    model = *current_model,
                                    error = ?e,
                                    "Non-retryable error, moving on"
                                );
                                break;
                            }

                            if attempt < self.max_retries {
                                let wait = self.compute_backoff(backoff_ms, &e);
                                tracing::warn!(
                                    provider = provider_name,
                                    model = *current_model,
                                    attempt = attempt + 1,
                                    backoff_ms = wait,
                                    error = ?e,
                                    "Provider call failed, retrying"
                                );
                                tokio::time::sleep(Duration::from_millis(wait)).await;
                                backoff_ms = (backoff_ms.saturating_mul(2)).min(10_000);
                            }
                        }
                    }
                }

                tracing::warn!(
                    provider = provider_name,
                    model = *current_model,
                    "Exhausted retries, trying next provider/model"
                );
            }
        }

        anyhow::bail!(
            "All providers/models failed. Attempts:\n{}",
            failures.join("\n")
        )
    }

    async fn chat_stream(
        &self,
        request: super::ChatRequest<'_>,
        model: &str,
        temperature: f64,
        events: tokio::sync::mpsc::Sender<super::ProviderStreamEvent>,
    ) -> anyhow::Result<super::ChatResponse> {
        request.ensure_artifacts_prepared()?;
        let models = self.model_chain(model);
        let mut failures = Vec::new();

        for current_model in &models {
            for (provider_name, provider) in &self.providers {
                let mut backoff_ms = self.base_backoff_ms;

                for attempt in 0..=self.max_retries {
                    let (attempt_events_tx, mut attempt_events_rx) = tokio::sync::mpsc::channel(64);
                    let mut provider_call = Box::pin(provider.chat_stream(
                        request,
                        current_model,
                        temperature,
                        attempt_events_tx,
                    ));
                    let mut emitted_event = false;
                    let result = loop {
                        let event = Box::pin(attempt_events_rx.recv());
                        let selected = select(provider_call, event).await;
                        match selected {
                            Either::Left((result, pending_event)) => {
                                drop(pending_event);
                                break result;
                            }
                            Either::Right((Some(event), pending_provider_call)) => {
                                emitted_event |= stream_event_prevents_retry(&event);
                                events.send(event).await.map_err(|_| {
                                    anyhow::anyhow!("provider stream consumer closed")
                                })?;
                                provider_call = pending_provider_call;
                            }
                            Either::Right((None, pending_provider_call)) => {
                                break pending_provider_call.await;
                            }
                        }
                    };
                    while let Ok(event) = attempt_events_rx.try_recv() {
                        emitted_event |= stream_event_prevents_retry(&event);
                        events
                            .send(event)
                            .await
                            .map_err(|_| anyhow::anyhow!("provider stream consumer closed"))?;
                    }
                    match result {
                        Ok(resp) => {
                            if attempt > 0 || *current_model != model {
                                tracing::info!(
                                    provider = provider_name,
                                    model = *current_model,
                                    attempt,
                                    original_model = model,
                                    "Provider streaming call recovered (failover/retry)"
                                );
                            }
                            return Ok(resp);
                        }
                        Err(e) => {
                            if e.downcast_ref::<ProviderAdmissionError>().is_some()
                                || e.downcast_ref::<crate::ResponseTerminationError>()
                                    .is_some()
                            {
                                return Err(e);
                            }
                            let non_retryable = is_non_retryable(&e);
                            let rate_limited = is_rate_limited(&e);

                            failures.push(format!(
                                "{provider_name}/{current_model} streaming attempt {}/{}: {e}",
                                attempt + 1,
                                self.max_retries + 1
                            ));

                            if emitted_event {
                                tracing::warn!(
                                    provider = provider_name,
                                    model = *current_model,
                                    error = ?e,
                                    "Streaming call failed after emitting output; suppressing retry to prevent duplicated deltas"
                                );
                                return Err(e.context(format!(
                                    "{provider_name}/{current_model} streaming call failed after emitting output; retry suppressed to prevent duplicated output"
                                )));
                            }

                            if rate_limited && let Some(new_key) = self.rotate_key() {
                                tracing::info!(
                                    provider = provider_name,
                                    "Rate limited, rotated API key (key ending ...{})",
                                    &new_key[new_key.len().saturating_sub(4)..]
                                );
                            }

                            if non_retryable {
                                tracing::warn!(
                                    provider = provider_name,
                                    model = *current_model,
                                    error = ?e,
                                    "Non-retryable streaming error, moving on"
                                );
                                break;
                            }

                            if attempt < self.max_retries {
                                let wait = self.compute_backoff(backoff_ms, &e);
                                events
                                    .send(super::ProviderStreamEvent::RetryScheduled {
                                        provider: provider_name.clone(),
                                        model: (*current_model).to_string(),
                                        attempt: attempt + 1,
                                        max_attempts: self.max_retries + 1,
                                        delay_ms: wait,
                                        code: if rate_limited {
                                            "rate_limited".to_string()
                                        } else {
                                            "provider_unavailable".to_string()
                                        },
                                        message: if rate_limited {
                                            "The provider is rate limited. Retrying shortly."
                                                .to_string()
                                        } else {
                                            "The provider request failed. Retrying shortly."
                                                .to_string()
                                        },
                                    })
                                    .await
                                    .map_err(|_| {
                                        anyhow::anyhow!("provider stream consumer closed")
                                    })?;
                                tracing::warn!(
                                    provider = provider_name,
                                    model = *current_model,
                                    attempt = attempt + 1,
                                    backoff_ms = wait,
                                    error = ?e,
                                    "Provider streaming call failed, retrying"
                                );
                                tokio::time::sleep(Duration::from_millis(wait)).await;
                                backoff_ms = (backoff_ms.saturating_mul(2)).min(10_000);
                            }
                        }
                    }
                }

                tracing::warn!(
                    provider = provider_name,
                    model = *current_model,
                    "Exhausted streaming retries, trying next provider/model"
                );
            }
        }

        anyhow::bail!(
            "All providers/models failed. Attempts:\n{}",
            failures.join("\n")
        )
    }

    fn context_window(&self, model: &str) -> Option<usize> {
        self.providers
            .first()
            .and_then(|(_, p)| p.context_window(model))
    }

    fn supports_native_tools(&self) -> bool {
        self.providers
            .first()
            .map(|(_, p)| p.supports_native_tools())
            .unwrap_or(false)
    }

    fn supports_developer_role(&self, model: &str) -> bool {
        self.providers
            .first()
            .map(|(_, p)| p.supports_developer_role(model))
            .unwrap_or(false)
    }

    fn artifact_input_transport(
        &self,
        model: &str,
        capability: super::ModelCapabilityId,
        media_type: &super::MediaType,
    ) -> super::ArtifactInputTransport {
        self.providers
            .first()
            .map(|(_, provider)| provider.artifact_input_transport(model, capability, media_type))
            .unwrap_or(super::ArtifactInputTransport::Unsupported)
    }

    fn media_capabilities(&self) -> Option<ProviderMediaCapabilities> {
        self.providers
            .first()
            .and_then(|(_, p)| p.media_capabilities())
    }

    async fn submit_media(
        &self,
        request: NativeMediaRequest,
    ) -> anyhow::Result<NativeMediaResponse> {
        let Some((provider_name, provider)) = self.providers.first() else {
            anyhow::bail!("no provider configured for media operation");
        };

        provider
            .submit_media(request)
            .await
            .map_err(|err| anyhow::anyhow!("{provider_name} media operation failed: {err}"))
    }

    async fn poll_media_job(&self, job: &NativeMediaJob) -> anyhow::Result<NativeMediaResponse> {
        if let Some((_, provider)) = self
            .providers
            .iter()
            .find(|(provider_name, _)| provider_name == &job.provider)
        {
            return provider.poll_media_job(job).await;
        }

        let Some((provider_name, provider)) = self.providers.first() else {
            anyhow::bail!("no provider configured for media job polling");
        };

        provider
            .poll_media_job(job)
            .await
            .map_err(|err| anyhow::anyhow!("{provider_name} media job poll failed: {err}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::traits::{ChatRequest, ChatResponse, ConversationMessage, TokenUsage, one_shot};
    use crate::{
        AuthStyle, OpenAiCompatibleProvider, ProviderStreamEvent, ProviderToolTrace, ToolSpec,
    };
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn capture_two_retry_bodies() -> (String, tokio::sync::oneshot::Receiver<Vec<Vec<u8>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind retry fixture");
        let address = listener.local_addr().unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let mut bodies = Vec::new();
            for attempt in 0..2 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let header_end = loop {
                    let mut chunk = [0_u8; 4096];
                    let read = stream.read(&mut chunk).await.unwrap();
                    assert!(read > 0);
                    request.extend_from_slice(&chunk[..read]);
                    if let Some(index) = request.windows(4).position(|part| part == b"\r\n\r\n") {
                        break index + 4;
                    }
                };
                let headers = String::from_utf8(request[..header_end].to_vec()).unwrap();
                let content_length = headers
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().unwrap())
                    })
                    .unwrap();
                while request.len() - header_end < content_length {
                    let mut chunk = [0_u8; 4096];
                    let read = stream.read(&mut chunk).await.unwrap();
                    assert!(read > 0);
                    request.extend_from_slice(&chunk[..read]);
                }
                bodies.push(request[header_end..header_end + content_length].to_vec());
                let (status, body) = if attempt == 0 {
                    ("500 Internal Server Error", r#"{"error":"temporary"}"#)
                } else {
                    ("200 OK", r#"{"choices":[{"message":{"content":"ok"}}]}"#)
                };
                stream
                    .write_all(
                        format!(
                            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                            body.len()
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
            }
            tx.send(bodies).unwrap();
        });
        (format!("http://{address}/v1"), rx)
    }

    #[tokio::test]
    async fn reliable_provider_retries_with_identical_native_message_and_tool_bytes() {
        let (base_url, captured) = capture_two_retry_bodies().await;
        let provider = ReliableProvider::new(
            vec![(
                "compatible".into(),
                Box::new(OpenAiCompatibleProvider::new(
                    "compatible",
                    &base_url,
                    Some("key"),
                    AuthStyle::Bearer,
                )) as Box<dyn ModelProvider>,
            )],
            1,
            1,
        );
        let messages = vec![
            ConversationMessage::system("system"),
            ConversationMessage::runtime_context(crate::RuntimeContextMessage::turn_data(
                "runtime-context",
            )),
            ConversationMessage::user("hello"),
        ];
        let tools = vec![ToolSpec {
            name: "app.example/lookup".into(),
            description: "Lookup".into(),
            parameters: serde_json::json!({"type":"object"}),
            category: Default::default(),
        }];

        let response = provider
            .chat(
                ChatRequest {
                    messages: &messages,
                    tools: Some(&tools),
                    native_tools: None,
                    prepared_artifacts: None,
                },
                "model",
                0.0,
            )
            .await
            .unwrap();
        assert_eq!(response.text.as_deref(), Some("ok"));
        let bodies = captured.await.unwrap();
        assert_eq!(bodies.len(), 2);
        assert_eq!(bodies[0], bodies[1]);
    }

    struct MockProvider {
        calls: Arc<AtomicUsize>,
        fail_until_attempt: usize,
        response: &'static str,
        error: &'static str,
    }

    struct TerminalProvider {
        calls: Arc<AtomicUsize>,
        reason: crate::ResponseTermination,
    }

    #[async_trait::async_trait]
    impl ModelProvider for TerminalProvider {
        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: f64,
        ) -> anyhow::Result<ChatResponse> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Err(crate::ResponseTerminationError {
                reason: self.reason,
                response_id: Some("resp-terminal".into()),
                usage: TokenUsage {
                    output_tokens: 12,
                    ..Default::default()
                },
                message: "generation stopped".into(),
            }
            .into())
        }
    }

    #[tokio::test]
    async fn terminal_generation_errors_never_retry_or_fall_back_even_without_deltas() {
        for streaming in [false, true] {
            for reason in [
                crate::ResponseTermination::OutputLimit,
                crate::ResponseTermination::ContentFilter,
                crate::ResponseTermination::Cancelled,
                crate::ResponseTermination::Failed,
                crate::ResponseTermination::Incomplete,
            ] {
                let calls = Arc::new(AtomicUsize::new(0));
                let fallback_calls = Arc::new(AtomicUsize::new(0));
                let provider = ReliableProvider::new(
                    vec![
                        (
                            "primary".into(),
                            Box::new(TerminalProvider {
                                calls: calls.clone(),
                                reason,
                            }),
                        ),
                        (
                            "fallback".into(),
                            Box::new(MockProvider {
                                calls: fallback_calls.clone(),
                                fail_until_attempt: 0,
                                response: "unexpected",
                                error: "unused",
                            }),
                        ),
                    ],
                    3,
                    1,
                )
                .with_model_fallbacks(HashMap::from([("test".into(), vec!["other-model".into()])]));
                let messages = [ConversationMessage::user("hello")];
                let request = ChatRequest {
                    messages: &messages,
                    tools: None,
                    native_tools: None,
                    prepared_artifacts: None,
                };
                let result = if streaming {
                    let (tx, _rx) = tokio::sync::mpsc::channel(8);
                    provider.chat_stream(request, "test", 0.0, tx).await
                } else {
                    provider.chat(request, "test", 0.0).await
                };
                let error = result
                    .unwrap_err()
                    .downcast::<crate::ResponseTerminationError>()
                    .unwrap();
                assert_eq!(error.reason, reason);
                assert_eq!(error.response_id.as_deref(), Some("resp-terminal"));
                assert_eq!(error.usage.output_tokens, 12);
                assert_eq!(calls.load(Ordering::SeqCst), 1);
                assert_eq!(fallback_calls.load(Ordering::SeqCst), 0);
            }
        }
    }

    #[async_trait]
    impl ModelProvider for MockProvider {
        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: f64,
        ) -> anyhow::Result<ChatResponse> {
            let attempt = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            if attempt <= self.fail_until_attempt {
                anyhow::bail!(self.error);
            }
            Ok(ChatResponse {
                text: Some(self.response.to_string()),
                tool_calls: vec![],
                provider_tool_calls: vec![],
                usage: TokenUsage::default(),
                finish_reason: crate::FinishReason::Stop,
            })
        }
    }

    struct StreamingMockProvider {
        chat_calls: Arc<AtomicUsize>,
        stream_calls: Arc<AtomicUsize>,
    }

    struct PartialStreamingFailure {
        calls: Arc<AtomicUsize>,
    }

    struct CapacityThenRecovery {
        calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl ModelProvider for CapacityThenRecovery {
        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: f64,
        ) -> anyhow::Result<ChatResponse> {
            unreachable!("the streaming path must not fall back to chat")
        }

        async fn chat_stream(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: f64,
            events: tokio::sync::mpsc::Sender<ProviderStreamEvent>,
        ) -> anyhow::Result<ChatResponse> {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            events
                .send(ProviderStreamEvent::CapacityWaiting { limit: 1 })
                .await
                .ok();
            events
                .send(ProviderStreamEvent::CapacityAcquired)
                .await
                .ok();
            if call == 0 {
                anyhow::bail!("temporary provider failure");
            }
            Ok(ChatResponse {
                text: Some("recovered".into()),
                tool_calls: Vec::new(),
                provider_tool_calls: Vec::new(),
                usage: TokenUsage::default(),
                finish_reason: crate::FinishReason::Stop,
            })
        }
    }

    #[async_trait]
    impl ModelProvider for PartialStreamingFailure {
        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: f64,
        ) -> anyhow::Result<ChatResponse> {
            unreachable!("the streaming path must not fall back to chat")
        }

        async fn chat_stream(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: f64,
            events: tokio::sync::mpsc::Sender<ProviderStreamEvent>,
        ) -> anyhow::Result<ChatResponse> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let _ = events
                .send(ProviderStreamEvent::TextDelta("partial".to_string()))
                .await;
            anyhow::bail!("stream disconnected")
        }
    }

    #[async_trait]
    impl ModelProvider for StreamingMockProvider {
        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: f64,
        ) -> anyhow::Result<ChatResponse> {
            self.chat_calls.fetch_add(1, Ordering::SeqCst);
            Ok(ChatResponse {
                text: Some("non-streaming".to_string()),
                tool_calls: vec![],
                provider_tool_calls: vec![],
                usage: TokenUsage::default(),
                finish_reason: crate::FinishReason::Stop,
            })
        }

        async fn chat_stream(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: f64,
            events: tokio::sync::mpsc::Sender<ProviderStreamEvent>,
        ) -> anyhow::Result<ChatResponse> {
            self.stream_calls.fetch_add(1, Ordering::SeqCst);
            events
                .send(ProviderStreamEvent::ProviderToolStarted(
                    ProviderToolTrace {
                        id: "provider-tool-1".to_string(),
                        name: "web_search".to_string(),
                        provider: "xai".to_string(),
                        input: serde_json::json!({"query": "test"}),
                        output: None,
                        citations: vec![],
                    },
                ))
                .await
                .ok();
            Ok(ChatResponse {
                text: Some("streaming".to_string()),
                tool_calls: vec![],
                provider_tool_calls: vec![],
                usage: TokenUsage::default(),
                finish_reason: crate::FinishReason::Stop,
            })
        }
    }

    /// Mock that records which model was used for each call.
    struct ModelAwareMock {
        calls: Arc<AtomicUsize>,
        models_seen: std::sync::Mutex<Vec<String>>,
        fail_models: Vec<&'static str>,
        response: &'static str,
    }

    #[async_trait]
    impl ModelProvider for ModelAwareMock {
        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            model: &str,
            _temperature: f64,
        ) -> anyhow::Result<ChatResponse> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.models_seen.lock().unwrap().push(model.to_string());
            if self.fail_models.contains(&model) {
                anyhow::bail!("500 model {} unavailable", model);
            }
            Ok(ChatResponse {
                text: Some(self.response.to_string()),
                tool_calls: vec![],
                provider_tool_calls: vec![],
                usage: TokenUsage::default(),
                finish_reason: crate::FinishReason::Stop,
            })
        }
    }

    // ── Existing tests (preserved) ──

    #[tokio::test]
    async fn succeeds_without_retry() {
        let calls = Arc::new(AtomicUsize::new(0));
        let provider = ReliableProvider::new(
            vec![(
                "primary".into(),
                Box::new(MockProvider {
                    calls: Arc::clone(&calls),
                    fail_until_attempt: 0,
                    response: "ok",
                    error: "boom",
                }),
            )],
            2,
            1,
        );

        let result = one_shot(&provider, None, "hello", "test", 0.0)
            .await
            .unwrap();
        assert_eq!(result, "ok");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn retries_then_recovers() {
        let calls = Arc::new(AtomicUsize::new(0));
        let provider = ReliableProvider::new(
            vec![(
                "primary".into(),
                Box::new(MockProvider {
                    calls: Arc::clone(&calls),
                    fail_until_attempt: 1,
                    response: "recovered",
                    error: "temporary",
                }),
            )],
            2,
            1,
        );

        let result = one_shot(&provider, None, "hello", "test", 0.0)
            .await
            .unwrap();
        assert_eq!(result, "recovered");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn falls_back_after_retries_exhausted() {
        let primary_calls = Arc::new(AtomicUsize::new(0));
        let fallback_calls = Arc::new(AtomicUsize::new(0));

        let provider = ReliableProvider::new(
            vec![
                (
                    "primary".into(),
                    Box::new(MockProvider {
                        calls: Arc::clone(&primary_calls),
                        fail_until_attempt: usize::MAX,
                        response: "never",
                        error: "primary down",
                    }),
                ),
                (
                    "fallback".into(),
                    Box::new(MockProvider {
                        calls: Arc::clone(&fallback_calls),
                        fail_until_attempt: 0,
                        response: "from fallback",
                        error: "fallback down",
                    }),
                ),
            ],
            1,
            1,
        );

        let result = one_shot(&provider, None, "hello", "test", 0.0)
            .await
            .unwrap();
        assert_eq!(result, "from fallback");
        assert_eq!(primary_calls.load(Ordering::SeqCst), 2);
        assert_eq!(fallback_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn returns_aggregated_error_when_all_providers_fail() {
        let provider = ReliableProvider::new(
            vec![
                (
                    "p1".into(),
                    Box::new(MockProvider {
                        calls: Arc::new(AtomicUsize::new(0)),
                        fail_until_attempt: usize::MAX,
                        response: "never",
                        error: "p1 error",
                    }),
                ),
                (
                    "p2".into(),
                    Box::new(MockProvider {
                        calls: Arc::new(AtomicUsize::new(0)),
                        fail_until_attempt: usize::MAX,
                        response: "never",
                        error: "p2 error",
                    }),
                ),
            ],
            0,
            1,
        );

        let err = one_shot(&provider, None, "hello", "test", 0.0)
            .await
            .expect_err("all providers should fail");
        let msg = err.to_string();
        assert!(msg.contains("All providers/models failed"));
        assert!(msg.contains("p1"));
        assert!(msg.contains("p2"));
    }

    #[test]
    fn non_retryable_detects_common_patterns() {
        assert!(is_non_retryable(&anyhow::anyhow!("400 Bad Request")));
        assert!(is_non_retryable(&anyhow::anyhow!("401 Unauthorized")));
        assert!(is_non_retryable(&anyhow::anyhow!("403 Forbidden")));
        assert!(is_non_retryable(&anyhow::anyhow!("404 Not Found")));
        assert!(!is_non_retryable(&anyhow::anyhow!("429 Too Many Requests")));
        assert!(!is_non_retryable(&anyhow::anyhow!("408 Request Timeout")));
        assert!(!is_non_retryable(&anyhow::anyhow!(
            "500 Internal Server Error"
        )));
        assert!(!is_non_retryable(&anyhow::anyhow!("502 Bad Gateway")));
        assert!(!is_non_retryable(&anyhow::anyhow!("timeout")));
        assert!(!is_non_retryable(&anyhow::anyhow!("connection reset")));
    }

    #[tokio::test]
    async fn skips_retries_on_non_retryable_error() {
        let primary_calls = Arc::new(AtomicUsize::new(0));
        let fallback_calls = Arc::new(AtomicUsize::new(0));

        let provider = ReliableProvider::new(
            vec![
                (
                    "primary".into(),
                    Box::new(MockProvider {
                        calls: Arc::clone(&primary_calls),
                        fail_until_attempt: usize::MAX,
                        response: "never",
                        error: "401 Unauthorized",
                    }),
                ),
                (
                    "fallback".into(),
                    Box::new(MockProvider {
                        calls: Arc::clone(&fallback_calls),
                        fail_until_attempt: 0,
                        response: "from fallback",
                        error: "fallback err",
                    }),
                ),
            ],
            3,
            1,
        );

        let result = one_shot(&provider, None, "hello", "test", 0.0)
            .await
            .unwrap();
        assert_eq!(result, "from fallback");
        // Primary should have been called only once (no retries)
        assert_eq!(primary_calls.load(Ordering::SeqCst), 1);
        assert_eq!(fallback_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn chat_retries_then_recovers() {
        let calls = Arc::new(AtomicUsize::new(0));
        let provider = ReliableProvider::new(
            vec![(
                "primary".into(),
                Box::new(MockProvider {
                    calls: Arc::clone(&calls),
                    fail_until_attempt: 1,
                    response: "history ok",
                    error: "temporary",
                }),
            )],
            2,
            1,
        );

        let messages = vec![
            ConversationMessage::system("system"),
            ConversationMessage::user("hello"),
        ];
        let request = ChatRequest {
            messages: &messages,
            tools: None,
            native_tools: None,
            prepared_artifacts: None,
        };
        let result = provider.chat(request, "test", 0.0).await.unwrap();
        assert_eq!(result.text_or_empty(), "history ok");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn chat_stream_forwards_to_wrapped_provider_streaming_impl() {
        let chat_calls = Arc::new(AtomicUsize::new(0));
        let stream_calls = Arc::new(AtomicUsize::new(0));
        let provider = ReliableProvider::new(
            vec![(
                "xai".into(),
                Box::new(StreamingMockProvider {
                    chat_calls: Arc::clone(&chat_calls),
                    stream_calls: Arc::clone(&stream_calls),
                }) as Box<dyn ModelProvider>,
            )],
            0,
            1,
        );

        let messages = vec![ConversationMessage::user("hello")];
        let request = ChatRequest {
            messages: &messages,
            tools: None,
            native_tools: None,
            prepared_artifacts: None,
        };
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);

        let result = provider
            .chat_stream(request, "grok-4.3", 0.0, tx)
            .await
            .unwrap();

        assert_eq!(result.text_or_empty(), "streaming");
        assert_eq!(chat_calls.load(Ordering::SeqCst), 0);
        assert_eq!(stream_calls.load(Ordering::SeqCst), 1);

        let event = rx.recv().await.expect("provider stream event");
        match event {
            ProviderStreamEvent::ProviderToolStarted(trace) => {
                assert_eq!(trace.name, "web_search");
                assert_eq!(trace.provider, "xai");
            }
            other => panic!("unexpected provider stream event: {other:?}"),
        }
    }

    #[tokio::test]
    async fn chat_stream_does_not_retry_after_emitting_visible_output() {
        let calls = Arc::new(AtomicUsize::new(0));
        let provider = ReliableProvider::new(
            vec![(
                "vllm".into(),
                Box::new(PartialStreamingFailure {
                    calls: Arc::clone(&calls),
                }) as Box<dyn ModelProvider>,
            )],
            2,
            1,
        );
        let messages = vec![ConversationMessage::user("hello")];
        let request = ChatRequest {
            messages: &messages,
            tools: None,
            native_tools: None,
            prepared_artifacts: None,
        };
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);

        let error = provider
            .chat_stream(request, "test-model", 0.0, tx)
            .await
            .unwrap_err();

        assert!(error.to_string().contains("retry suppressed"));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(matches!(
            rx.try_recv(),
            Ok(ProviderStreamEvent::TextDelta(delta)) if delta == "partial"
        ));
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn capacity_events_do_not_suppress_a_safe_provider_retry() {
        let calls = Arc::new(AtomicUsize::new(0));
        let provider = ReliableProvider::new(
            vec![(
                "vllm".into(),
                Box::new(CapacityThenRecovery {
                    calls: Arc::clone(&calls),
                }) as Box<dyn ModelProvider>,
            )],
            1,
            1,
        );
        let messages = vec![ConversationMessage::user("hello")];
        let request = ChatRequest {
            messages: &messages,
            tools: None,
            native_tools: None,
            prepared_artifacts: None,
        };
        let (tx, _rx) = tokio::sync::mpsc::channel(64);

        let result = provider
            .chat_stream(request, "test-model", 0.0, tx)
            .await
            .unwrap();

        assert_eq!(result.text_or_empty(), "recovered");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn chat_falls_back() {
        let primary_calls = Arc::new(AtomicUsize::new(0));
        let fallback_calls = Arc::new(AtomicUsize::new(0));

        let provider = ReliableProvider::new(
            vec![
                (
                    "primary".into(),
                    Box::new(MockProvider {
                        calls: Arc::clone(&primary_calls),
                        fail_until_attempt: usize::MAX,
                        response: "never",
                        error: "primary down",
                    }),
                ),
                (
                    "fallback".into(),
                    Box::new(MockProvider {
                        calls: Arc::clone(&fallback_calls),
                        fail_until_attempt: 0,
                        response: "fallback ok",
                        error: "fallback err",
                    }),
                ),
            ],
            1,
            1,
        );

        let messages = vec![ConversationMessage::user("hello")];
        let request = ChatRequest {
            messages: &messages,
            tools: None,
            native_tools: None,
            prepared_artifacts: None,
        };
        let result = provider.chat(request, "test", 0.0).await.unwrap();
        assert_eq!(result.text_or_empty(), "fallback ok");
        assert_eq!(primary_calls.load(Ordering::SeqCst), 2);
        assert_eq!(fallback_calls.load(Ordering::SeqCst), 1);
    }

    // ── New tests: model failover ──

    #[tokio::test]
    async fn model_failover_tries_fallback_model() {
        let calls = Arc::new(AtomicUsize::new(0));
        let mock = Arc::new(ModelAwareMock {
            calls: Arc::clone(&calls),
            models_seen: std::sync::Mutex::new(Vec::new()),
            fail_models: vec!["claude-opus"],
            response: "ok from sonnet",
        });

        let mut fallbacks = HashMap::new();
        fallbacks.insert("claude-opus".to_string(), vec!["claude-sonnet".to_string()]);

        let provider = ReliableProvider::new(
            vec![(
                "anthropic".into(),
                Box::new(mock.clone()) as Box<dyn ModelProvider>,
            )],
            0, // no retries — force immediate model failover
            1,
        )
        .with_model_fallbacks(fallbacks);

        let result = one_shot(&provider, None, "hello", "claude-opus", 0.0)
            .await
            .unwrap();
        assert_eq!(result, "ok from sonnet");

        let seen = mock.models_seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0], "claude-opus");
        assert_eq!(seen[1], "claude-sonnet");
    }

    #[tokio::test]
    async fn model_failover_all_models_fail() {
        let calls = Arc::new(AtomicUsize::new(0));
        let mock = Arc::new(ModelAwareMock {
            calls: Arc::clone(&calls),
            models_seen: std::sync::Mutex::new(Vec::new()),
            fail_models: vec!["model-a", "model-b", "model-c"],
            response: "never",
        });

        let mut fallbacks = HashMap::new();
        fallbacks.insert(
            "model-a".to_string(),
            vec!["model-b".to_string(), "model-c".to_string()],
        );

        let provider = ReliableProvider::new(
            vec![(
                "p1".into(),
                Box::new(mock.clone()) as Box<dyn ModelProvider>,
            )],
            0,
            1,
        )
        .with_model_fallbacks(fallbacks);

        let err = one_shot(&provider, None, "hello", "model-a", 0.0)
            .await
            .expect_err("all models should fail");
        assert!(err.to_string().contains("All providers/models failed"));

        let seen = mock.models_seen.lock().unwrap();
        assert_eq!(seen.len(), 3);
    }

    #[tokio::test]
    async fn no_model_fallbacks_behaves_like_before() {
        let calls = Arc::new(AtomicUsize::new(0));
        let provider = ReliableProvider::new(
            vec![(
                "primary".into(),
                Box::new(MockProvider {
                    calls: Arc::clone(&calls),
                    fail_until_attempt: 0,
                    response: "ok",
                    error: "boom",
                }),
            )],
            2,
            1,
        );
        // No model_fallbacks set — should work exactly as before
        let result = one_shot(&provider, None, "hello", "test", 0.0)
            .await
            .unwrap();
        assert_eq!(result, "ok");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    // ── New tests: auth rotation ──

    #[tokio::test]
    async fn auth_rotation_cycles_keys() {
        let provider = ReliableProvider::new(
            vec![(
                "p".into(),
                Box::new(MockProvider {
                    calls: Arc::new(AtomicUsize::new(0)),
                    fail_until_attempt: 0,
                    response: "ok",
                    error: "",
                }),
            )],
            0,
            1,
        )
        .with_api_keys(vec!["key-a".into(), "key-b".into(), "key-c".into()]);

        // Rotate 5 times, verify round-robin
        let keys: Vec<&str> = (0..5).map(|_| provider.rotate_key().unwrap()).collect();
        assert_eq!(keys, vec!["key-a", "key-b", "key-c", "key-a", "key-b"]);
    }

    #[tokio::test]
    async fn auth_rotation_returns_none_when_empty() {
        let provider = ReliableProvider::new(vec![], 0, 1);
        assert!(provider.rotate_key().is_none());
    }

    // ── New tests: Retry-After parsing ──

    #[test]
    fn parse_retry_after_integer() {
        let err = anyhow::anyhow!("429 Too Many Requests, Retry-After: 5");
        assert_eq!(parse_retry_after_ms(&err), Some(5000));
    }

    #[test]
    fn parse_retry_after_float() {
        let err = anyhow::anyhow!("Rate limited. retry_after: 2.5 seconds");
        assert_eq!(parse_retry_after_ms(&err), Some(2500));
    }

    #[test]
    fn parse_retry_after_missing() {
        let err = anyhow::anyhow!("500 Internal Server Error");
        assert_eq!(parse_retry_after_ms(&err), None);
    }

    #[test]
    fn rate_limited_detection() {
        assert!(is_rate_limited(&anyhow::anyhow!("429 Too Many Requests")));
        assert!(is_rate_limited(&anyhow::anyhow!(
            "HTTP 429 rate limit exceeded"
        )));
        assert!(!is_rate_limited(&anyhow::anyhow!("401 Unauthorized")));
        assert!(!is_rate_limited(&anyhow::anyhow!(
            "500 Internal Server Error"
        )));
    }

    #[test]
    fn compute_backoff_uses_retry_after() {
        let provider = ReliableProvider::new(vec![], 0, 500);
        let err = anyhow::anyhow!("429 Retry-After: 3");
        assert_eq!(provider.compute_backoff(500, &err), 3000);
    }

    #[test]
    fn compute_backoff_caps_at_30s() {
        let provider = ReliableProvider::new(vec![], 0, 500);
        let err = anyhow::anyhow!("429 Retry-After: 120");
        assert_eq!(provider.compute_backoff(500, &err), 30_000);
    }

    #[test]
    fn compute_backoff_falls_back_to_base() {
        let provider = ReliableProvider::new(vec![], 0, 500);
        let err = anyhow::anyhow!("500 Server Error");
        assert_eq!(provider.compute_backoff(500, &err), 500);
    }

    // ── Arc<ModelAwareMock> Provider impl for test ──

    #[async_trait]
    impl ModelProvider for Arc<ModelAwareMock> {
        async fn chat(
            &self,
            request: ChatRequest<'_>,
            model: &str,
            temperature: f64,
        ) -> anyhow::Result<ChatResponse> {
            self.as_ref().chat(request, model, temperature).await
        }
    }
}
