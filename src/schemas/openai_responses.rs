//! OpenAI Responses API schema definitions.
//!
//! The Responses API (`POST /v1/responses`) is OpenAI's newer surface used by
//! `client.responses.create(...)`. Amazon Bedrock's OpenAI-compatible endpoint
//! exposes GPT models only through this API (not Chat Completions), so we accept
//! it here and translate to/from the internal Chat Completions representation
//! that already drives the Bedrock Converse pipeline.
//!
//! Reference shape:
//! ```jsonc
//! // request
//! { "model": "...", "input": "..." | [items], "instructions": "...",
//!   "max_output_tokens": 1024, "temperature": 0.7, "stream": false }
//! // response
//! { "id": "resp_...", "object": "response", "status": "completed",
//!   "output": [{ "type": "message", "role": "assistant",
//!                "content": [{ "type": "output_text", "text": "..." }] }],
//!   "output_text": "...", "usage": { "input_tokens": .., "output_tokens": .. } }
//! ```

use serde::{Deserialize, Serialize};

// ============================================================================
// Request Types
// ============================================================================

/// OpenAI Responses API request.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResponsesRequest {
    /// Model ID (e.g. "openai.gpt-5.5", "gpt-4o").
    pub model: String,

    /// Input: a plain string prompt or a list of typed input items.
    pub input: ResponsesInput,

    /// System / developer instructions applied to the whole request.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,

    /// Maximum number of output tokens to generate.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<i32>,

    /// Sampling temperature.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,

    /// Top-p sampling.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f32>,

    /// Whether to stream the response as SSE events.
    #[serde(default)]
    pub stream: bool,
}

/// Responses API `input` field — string or list of input items.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ResponsesInput {
    Text(String),
    Items(Vec<ResponsesInputItem>),
}

/// A single input item (a message turn).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResponsesInputItem {
    /// Role: "user", "assistant", "system", or "developer".
    pub role: String,

    /// Content: a plain string or a list of typed content parts.
    pub content: ResponsesItemContent,
}

/// Content of an input item — string or list of parts.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ResponsesItemContent {
    Text(String),
    Parts(Vec<ResponsesContentPart>),
}

impl ResponsesItemContent {
    /// Flatten content into a single string, joining text parts.
    pub fn to_text(&self) -> String {
        match self {
            ResponsesItemContent::Text(s) => s.clone(),
            ResponsesItemContent::Parts(parts) => parts
                .iter()
                .filter_map(|p| p.text.clone())
                .collect::<Vec<_>>()
                .join("\n"),
        }
    }
}

/// A typed content part. We only consume the text; other part types
/// (e.g. images) are tolerated but their text is None.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResponsesContentPart {
    /// Part type, e.g. "input_text" / "output_text" / "text".
    #[serde(rename = "type")]
    pub part_type: String,

    /// Text payload (present for textual parts).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

// ============================================================================
// Response Types
// ============================================================================

/// OpenAI Responses API response.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResponsesResponse {
    /// Unique response ID (e.g. "resp_...").
    pub id: String,

    /// Object type — always "response".
    pub object: String,

    /// Unix timestamp of creation.
    pub created_at: i64,

    /// Model used.
    pub model: String,

    /// Status — "completed", "incomplete", etc.
    pub status: String,

    /// Output items produced by the model.
    pub output: Vec<ResponsesOutputItem>,

    /// Convenience field aggregating all output text (mirrors SDK behavior).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_text: Option<String>,

    /// Token usage statistics.
    pub usage: ResponsesUsage,
}

/// An output item. We emit assistant message items.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResponsesOutputItem {
    /// Item type — "message".
    #[serde(rename = "type")]
    pub item_type: String,

    /// Item ID (e.g. "msg_...").
    pub id: String,

    /// Item status — "completed".
    pub status: String,

    /// Role — "assistant".
    pub role: String,

    /// Output content parts.
    pub content: Vec<ResponsesOutputContent>,
}

/// An output content part.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResponsesOutputContent {
    /// Content type — "output_text".
    #[serde(rename = "type")]
    pub content_type: String,

    /// Text payload.
    pub text: String,

    /// Citations / annotations (always empty here).
    pub annotations: Vec<serde_json::Value>,
}

/// Token usage for the Responses API.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResponsesUsage {
    pub input_tokens: i32,
    pub output_tokens: i32,
    pub total_tokens: i32,
}

// ============================================================================
// Utility
// ============================================================================

/// Generate a unique response ID.
pub fn generate_response_id() -> String {
    format!("resp_{}", uuid::Uuid::new_v4().simple())
}

/// Generate a unique output message ID.
pub fn generate_message_id() -> String {
    format!("msg_{}", uuid::Uuid::new_v4().simple())
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_string_input() {
        let req: ResponsesRequest = serde_json::from_str(
            r#"{"model": "openai.gpt-5.5", "input": "Hello"}"#,
        )
        .unwrap();
        match req.input {
            ResponsesInput::Text(t) => assert_eq!(t, "Hello"),
            _ => panic!("expected text input"),
        }
        assert!(!req.stream);
    }

    #[test]
    fn test_parse_item_input() {
        let req: ResponsesRequest = serde_json::from_str(
            r#"{"model": "m", "input": [{"role": "user", "content": "hi"}]}"#,
        )
        .unwrap();
        match req.input {
            ResponsesInput::Items(items) => {
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].role, "user");
                assert_eq!(items[0].content.to_text(), "hi");
            }
            _ => panic!("expected items input"),
        }
    }

    #[test]
    fn test_parse_item_content_parts() {
        let req: ResponsesRequest = serde_json::from_str(
            r#"{"model": "m", "input": [{"role": "user", "content": [
                {"type": "input_text", "text": "a"},
                {"type": "input_text", "text": "b"}
            ]}]}"#,
        )
        .unwrap();
        if let ResponsesInput::Items(items) = req.input {
            assert_eq!(items[0].content.to_text(), "a\nb");
        } else {
            panic!("expected items");
        }
    }

    #[test]
    fn test_response_id_prefixes() {
        assert!(generate_response_id().starts_with("resp_"));
        assert!(generate_message_id().starts_with("msg_"));
    }
}
