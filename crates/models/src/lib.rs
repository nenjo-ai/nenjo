//! # nenjo-providers
//!
//! LLM provider trait, types, and implementations for the Nenjo agent platform.
//!
//! This crate provides:
//! - The [`ModelProvider`] trait for LLM integrations
//! - Message types: [`ChatMessage`], [`ChatRequest`], [`ChatResponse`], [`ToolCall`]
//! - Provider implementations: Anthropic, OpenAI, Gemini, Ollama, OpenRouter,
//!   vLLM, and generic OpenAI-compatible providers
//! - Reliability wrappers: [`ReliableProvider`] (retry/fallback), [`RouterProvider`] (model routing)

pub mod anthropic;
pub mod artifact_input;
mod audio_data_uri;
pub mod capabilities;
pub mod compaction;
pub mod compatible;
pub mod gemini;
pub mod native;
pub mod ollama;
pub mod openai;
mod openai_chat;
mod openai_multimodal;
mod openai_responses;
mod openai_tools;
pub mod openrouter;
pub mod reliable;
mod request_logging;
pub mod responses;
pub mod router;
mod sse;
pub mod traits;
pub mod vllm;
pub mod xai;

// Re-export core types at crate root.
pub use compaction::{CompactionLevel, ContextUsageSource};

pub use artifact_input::{
    ArtifactInputTransport, PreparedArtifact, PreparedArtifactError, PreparedArtifactInputs,
};
pub use capabilities::{
    ASSIGNABLE_OPERATION_CAPABILITIES, CapabilityModalityHints, ModelCapabilityId,
    ModelExecutionMode, ModelModality, assignable_operation_modality_hints,
    is_assignable_operation_capability, is_known_capability, validate_model_capabilities,
};
pub use native::{
    EditImageRequest, EditVideoRequest, ExtendVideoRequest, GenerateImageRequest,
    GenerateSpeechRequest, GenerateVideoRequest, ImageToVideoRequest, MediaCapabilitiesProvider,
    MediaExecutionMode, MediaInputAsset, MediaOperation, MediaOutputAsset, MediaOutputFormat,
    MediaToolSpec, ModelMediaCapabilities, NativeMediaJob, NativeMediaJobStatus,
    NativeMediaRequest, NativeMediaResponse, NativeModelToolId, ProviderMediaCapabilities,
    ProviderNativeModelToolSpec, ReferenceToVideoRequest, TranscribeAudioRequest,
    TranscriptSegment,
};
pub use nenjo_tool_api::{sanitize_tool_name, sanitize_tool_name_lenient};
pub use traits::{
    ArtifactAnalysisAssignmentSource, ArtifactAnalysisAssignmentSourceParseError,
    ArtifactAnalysisMessage, ArtifactAnalyzerProvenance, ArtifactId, ArtifactInput,
    ArtifactInputSource, ArtifactInstruction, ArtifactRef, ArtifactSize, ChatMessage, ChatRequest,
    ChatResponse, ChatRole, ChatRoleParseError, ConversationMessage, FinishReason, MediaType,
    ModelProvider, ProviderStreamEvent, ProviderToolTrace, RuntimeContextAuthority,
    RuntimeContextMessage, RuntimeContextScope, Sha256Digest, TokenUsage, ToolCall, ToolCategory,
    ToolOutput, ToolOutputPart, ToolResultMessage, ToolSpec, UnresolvedArtifactInputError,
    one_shot,
};

// Re-export provider implementations.
pub use anthropic::AnthropicProvider;
pub use compatible::{AuthStyle, OpenAiCompatibleProvider};
pub use gemini::GeminiProvider;
pub use ollama::OllamaProvider;
pub use openai::OpenAiProvider;
pub use openrouter::OpenRouterProvider;
pub use reliable::ReliableProvider;
pub use responses::{
    ReasoningEffort, ResponseTermination, ResponseTerminationError, ResponsesOptions,
};
pub use router::RouterProvider;
pub use vllm::{VLLM_DEFAULT_BASE_URL, VllmApi, VllmProvider, VllmStreaming};
pub use xai::{XAI_DEFAULT_BASE_URL, XAiProvider};

use std::sync::Arc;

use anyhow::Result;

/// Maps a model provider name (for example, `"openai"` or `"anthropic"`) to
/// an LLM provider implementation.
///
/// Implementations are responsible for API key resolution and any runtime
/// configuration needed to construct concrete [`ModelProvider`] instances.
pub trait ModelProviderFactory: Send + Sync {
    fn create(&self, provider_name: &str) -> Result<Arc<dyn ModelProvider>>;

    /// Create a provider with an optional base URL override.
    ///
    /// Used for self-hosted or OpenAI-compatible providers where the caller
    /// configures a custom endpoint. The default implementation ignores the
    /// URL and delegates to [`create`](Self::create).
    fn create_with_base_url(
        &self,
        provider_name: &str,
        base_url: Option<&str>,
    ) -> Result<Arc<dyn ModelProvider>> {
        let _ = base_url;
        self.create(provider_name)
    }
}

impl<T> ModelProviderFactory for Arc<T>
where
    T: ModelProviderFactory + ?Sized,
{
    fn create(&self, provider_name: &str) -> Result<Arc<dyn ModelProvider>> {
        self.as_ref().create(provider_name)
    }

    fn create_with_base_url(
        &self,
        provider_name: &str,
        base_url: Option<&str>,
    ) -> Result<Arc<dyn ModelProvider>> {
        self.as_ref().create_with_base_url(provider_name, base_url)
    }
}

/// Typed variant of [`ModelProviderFactory`] using a generic associated model
/// provider type.
///
/// The lifetime parameter leaves room for factories that return providers
/// borrowing factory-owned shared state, while today's blanket implementation
/// preserves the existing `Arc<dyn ModelProvider>` behavior.
pub trait TypedModelProviderFactory: Send + Sync {
    type Provider<'a>: ModelProvider + Send + Sync + ?Sized + 'a
    where
        Self: 'a;

    fn create_typed(&self, provider_name: &str) -> Result<Arc<Self::Provider<'static>>>;

    fn create_typed_with_base_url(
        &self,
        provider_name: &str,
        base_url: Option<&str>,
    ) -> Result<Arc<Self::Provider<'static>>> {
        let _ = base_url;
        self.create_typed(provider_name)
    }
}

impl<T> TypedModelProviderFactory for T
where
    T: ModelProviderFactory + ?Sized + 'static,
{
    type Provider<'a>
        = dyn ModelProvider + 'static
    where
        Self: 'a;

    fn create_typed(&self, provider_name: &str) -> Result<Arc<Self::Provider<'static>>> {
        self.create(provider_name)
    }

    fn create_typed_with_base_url(
        &self,
        provider_name: &str,
        base_url: Option<&str>,
    ) -> Result<Arc<Self::Provider<'static>>> {
        self.create_with_base_url(provider_name, base_url)
    }
}

// ── Thinking/reasoning helpers ───────────────────────────────────

/// Strip `<think>…</think>` blocks from model output.
///
/// Reasoning models (DeepSeek-reasoner, MiniMax, etc.) emit chain-of-thought
/// wrapped in `<think>` tags. This content is large, not useful for downstream
/// consumers, and wastes bandwidth on the event bus. Call this on
/// `ChatResponse.text` before the text enters the message history or event
/// stream.
pub fn strip_thinking(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut remaining = text;

    while let Some(start) = remaining.find("<think>") {
        result.push_str(&remaining[..start]);
        if let Some(end) = remaining[start..].find("</think>") {
            remaining = &remaining[start + end + "</think>".len()..];
        } else {
            // Unclosed <think> tag — drop everything after it
            return result.trim().to_string();
        }
    }
    result.push_str(remaining);
    result.trim().to_string()
}

// ── Error helpers ───────────────────────────────────────────────

const MAX_API_ERROR_CHARS: usize = 200;

fn is_secret_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':')
}

fn token_end(input: &str, from: usize) -> usize {
    let mut end = from;
    for (i, c) in input[from..].char_indices() {
        if is_secret_char(c) {
            end = from + i + c.len_utf8();
        } else {
            break;
        }
    }
    end
}

/// Scrub known secret-like token prefixes from provider error strings.
pub fn scrub_secret_patterns(input: &str) -> String {
    const PREFIXES: [&str; 3] = ["sk-", "xoxb-", "xoxp-"];
    let mut scrubbed = input.to_string();
    for prefix in PREFIXES {
        let mut search_from = 0;
        loop {
            let Some(rel) = scrubbed[search_from..].find(prefix) else {
                break;
            };
            let start = search_from + rel;
            let content_start = start + prefix.len();
            let end = token_end(&scrubbed, content_start);
            if end == content_start {
                search_from = content_start;
                continue;
            }
            scrubbed.replace_range(start..end, "[REDACTED]");
            search_from = start + "[REDACTED]".len();
        }
    }
    scrubbed
}

/// Sanitize API error text by scrubbing secrets and truncating length.
pub fn sanitize_api_error(input: &str) -> String {
    let scrubbed = scrub_secret_patterns(input);
    if scrubbed.chars().count() <= MAX_API_ERROR_CHARS {
        return scrubbed;
    }
    let mut end = MAX_API_ERROR_CHARS;
    while end > 0 && !scrubbed.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &scrubbed[..end])
}

/// A request was rejected because the prompt exceeded the model's maximum
/// context length (HTTP 400 input-token overflow). Plain retries cannot fix
/// this; the caller must shrink the prompt (e.g. by compacting history).
#[derive(Debug, thiserror::Error)]
#[error(
    "{provider} rejected the request: prompt exceeds the model's maximum context length ({detail})"
)]
pub struct ContextOverflowError {
    pub provider: String,
    pub detail: String,
}

/// Recognize an input-token overflow in a failed HTTP response body.
///
/// Matches the shapes returned by vLLM and OpenAI-compatible servers:
/// a 400 status with an error mentioning both the context-length limit and
/// input tokens (e.g. `"maximum context length is 262144 tokens ... param
/// input_tokens"`).
pub fn context_overflow_error(
    provider: &str,
    status: u16,
    body: &str,
) -> Option<ContextOverflowError> {
    if status != 400 {
        return None;
    }
    let lowered = body.to_ascii_lowercase();
    let mentions_limit = lowered.contains("context length");
    let mentions_input_tokens =
        lowered.contains("input_tokens") || lowered.contains("input tokens");
    (mentions_limit && mentions_input_tokens).then(|| ContextOverflowError {
        provider: provider.to_string(),
        detail: sanitize_api_error(body),
    })
}

/// Build a sanitized provider error from a failed HTTP response.
pub async fn api_error(provider: &str, response: reqwest::Response) -> anyhow::Error {
    let status = response.status();
    let body = response
        .text()
        .await
        .unwrap_or_else(|_| "<failed to read provider error body>".to_string());
    if let Some(overflow) = context_overflow_error(provider, status.as_u16(), &body) {
        return overflow.into();
    }
    let sanitized = sanitize_api_error(&body);
    anyhow::anyhow!("{provider} API error ({status}): {sanitized}")
}

#[cfg(test)]
mod test_support {
    use super::*;
    use serde::Serialize;

    #[test]
    fn strip_thinking_removes_think_block() {
        let input = "<think>\nLet me reason about this...\n</think>\nHello!";
        assert_eq!(strip_thinking(input), "Hello!");
    }

    #[test]
    fn strip_thinking_multiple_blocks() {
        let input = "<think>first</think>A<think>second</think>B";
        assert_eq!(strip_thinking(input), "AB");
    }

    #[test]
    fn strip_thinking_no_tags() {
        assert_eq!(strip_thinking("Just regular text"), "Just regular text");
    }

    #[test]
    fn strip_thinking_empty_think_block() {
        assert_eq!(strip_thinking("<think></think>Hello"), "Hello");
    }

    #[test]
    fn strip_thinking_unclosed_tag() {
        let input = "Before<think> Reasoning that never ends...";
        assert_eq!(strip_thinking(input), "Before");
    }

    #[test]
    fn context_overflow_error_matches_vllm_overflow_body() {
        let body = r#"{"error":{"message":"This model's maximum context length is 262144 tokens. However, you requested 0 output tokens and your prompt contains at least 262145 input tokens, for a total of at least 262145 tokens. Please reduce the length of the input prompt or the number of requested output tokens. (parameter=input_tokens, value=262145)","type":"BadRequestError","param":"input_tokens","code":400}}"#;
        let overflow = context_overflow_error("vllm", 400, body).expect("should detect overflow");
        assert_eq!(overflow.provider, "vllm");
        assert!(overflow.detail.contains("maximum context length"));
    }

    #[test]
    fn context_overflow_error_ignores_other_statuses_and_bodies() {
        assert!(
            context_overflow_error("vllm", 404, r#"{"error":{"message":"model not found"}}"#)
                .is_none()
        );
        assert!(
            context_overflow_error(
                "vllm",
                400,
                r#"{"error":{"message":"invalid tool schema","param":"tools"}}"#
            )
            .is_none()
        );
        assert!(
            context_overflow_error("vllm", 500, "maximum context length input_tokens").is_none()
        );
    }

    #[test]
    fn context_overflow_error_is_the_downcast_type_seen_by_callers() {
        let overflow =
            context_overflow_error("vllm", 400, "context length exceeded (input_tokens)")
                .expect("should detect overflow");
        let error: anyhow::Error = overflow.into();
        assert!(error.downcast_ref::<ContextOverflowError>().is_some());
    }

    #[test]
    fn strip_thinking_only_thinking() {
        let input = "<think>All reasoning, no output</think>";
        assert_eq!(strip_thinking(input), "");
    }

    pub(crate) fn assert_serialized_prefix<T: Serialize>(first: &[T], later: &[T]) {
        assert!(
            later.len() >= first.len(),
            "later request is shorter than its prefix"
        );
        let expected = serde_json::to_vec(first).expect("serialize first provider-native prefix");
        let actual = serde_json::to_vec(&later[..first.len()])
            .expect("serialize later provider-native prefix");
        assert_eq!(
            actual,
            expected,
            "provider-native prefix changed\nfirst: {}\nlater: {}",
            String::from_utf8_lossy(&expected),
            String::from_utf8_lossy(&actual),
        );
    }

    pub(crate) fn assert_serialized_equal<T: Serialize>(first: &T, later: &T) {
        let expected = serde_json::to_vec(first).expect("serialize first provider value");
        let actual = serde_json::to_vec(later).expect("serialize later provider value");
        assert_eq!(
            actual,
            expected,
            "provider-native bytes changed\nfirst: {}\nlater: {}",
            String::from_utf8_lossy(&expected),
            String::from_utf8_lossy(&actual),
        );
    }
}
