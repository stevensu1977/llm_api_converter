//! Conversion helpers between format-specific types and Unified provider types.
//!
//! Provides bidirectional conversion:
//! - OpenAI ChatCompletionRequest ↔ UnifiedChatRequest
//! - Anthropic MessageRequest ↔ UnifiedChatRequest
//! - UnifiedChatResponse → OpenAI ChatCompletionResponse
//! - UnifiedChatResponse → Anthropic MessageResponse

use crate::schemas::anthropic::{
    ContentBlock as AnthropicContentBlock, MessageContent,
    MessageRequest, MessageResponse, StopReason, SystemContent, Usage as AnthropicUsage,
};
use crate::schemas::openai::{
    AssistantMessage, ChatCompletionResponse, ChatRole, Choice, CompletionUsage,
    CompletionTokensDetails, FunctionCall as OpenAIFunctionCall, PromptTokensDetails,
    ToolCall as OpenAIToolCall, current_timestamp,
};
use crate::services::provider::{
    StreamEvent, UnifiedChatRequest, UnifiedChatResponse, UnifiedContent, UnifiedContentBlock,
    UnifiedMessage, UnifiedTool, UnifiedUsage,
};

// ============================================================================
// OpenAI → Unified
// ============================================================================

pub fn openai_request_to_unified(
    req: &crate::schemas::openai::ChatCompletionRequest,
) -> UnifiedChatRequest {
    let mut system = None;
    let mut messages = Vec::new();

    for msg in &req.messages {
        if msg.role == ChatRole::System {
            // Extract system message text
            if let Some(ref content) = msg.content {
                system = Some(content.to_string_content());
            }
            continue;
        }

        let role = match msg.role {
            ChatRole::User => "user",
            ChatRole::Assistant => "assistant",
            ChatRole::Tool => "tool",
            ChatRole::System => continue,
        };

        let content = convert_openai_msg_to_unified(msg);
        messages.push(UnifiedMessage {
            role: role.to_string(),
            content,
        });
    }

    let tools = req.tools.as_ref().map(|tools| {
        tools
            .iter()
            .map(|t| UnifiedTool {
                name: t.function.name.clone(),
                description: t.function.description.clone(),
                input_schema: t
                    .function
                    .parameters
                    .clone()
                    .unwrap_or(serde_json::json!({"type": "object"})),
            })
            .collect()
    });

    let stop_sequences = req.stop.as_ref().map(|s| s.to_vec());

    UnifiedChatRequest {
        model: req.model.clone(),
        messages,
        max_tokens: req.max_completion_tokens.or(req.max_tokens),
        temperature: req.temperature.map(|t| t as f64),
        top_p: req.top_p.map(|t| t as f64),
        stop_sequences,
        stream: req.stream,
        tools,
        system,
    }
}

fn convert_openai_msg_to_unified(
    msg: &crate::schemas::openai::ChatMessage,
) -> UnifiedContent {
    // Tool result messages
    if msg.role == ChatRole::Tool {
        let tool_use_id = msg.tool_call_id.clone().unwrap_or_default();
        let text = msg
            .content
            .as_ref()
            .map(|c| c.to_string_content())
            .unwrap_or_default();
        return UnifiedContent::Blocks(vec![UnifiedContentBlock::ToolResult {
            tool_use_id,
            content: text,
        }]);
    }

    // Assistant messages with tool calls
    if msg.role == ChatRole::Assistant {
        if let Some(ref tool_calls) = msg.tool_calls {
            let mut blocks = Vec::new();
            if let Some(ref content) = msg.content {
                let text = content.to_string_content();
                if !text.is_empty() {
                    blocks.push(UnifiedContentBlock::Text { text });
                }
            }
            for tc in tool_calls {
                let input: serde_json::Value =
                    serde_json::from_str(&tc.function.arguments).unwrap_or_default();
                blocks.push(UnifiedContentBlock::ToolUse {
                    id: tc.id.clone(),
                    name: tc.function.name.clone(),
                    input,
                });
            }
            return UnifiedContent::Blocks(blocks);
        }
    }

    // Regular text content
    match &msg.content {
        Some(content) => UnifiedContent::Text(content.to_string_content()),
        None => UnifiedContent::Text(String::new()),
    }
}

// ============================================================================
// Unified → OpenAI Response
// ============================================================================

pub fn unified_response_to_openai(
    resp: UnifiedChatResponse,
    original_model: &str,
) -> ChatCompletionResponse {
    let mut text_parts = Vec::new();
    let mut tool_calls = Vec::new();

    for block in &resp.content {
        match block {
            UnifiedContentBlock::Text { text } => text_parts.push(text.clone()),
            UnifiedContentBlock::ToolUse { id, name, input } => {
                tool_calls.push(OpenAIToolCall {
                    id: id.clone(),
                    tool_type: "function".to_string(),
                    function: OpenAIFunctionCall {
                        name: name.clone(),
                        arguments: serde_json::to_string(input).unwrap_or_default(),
                    },
                });
            }
            _ => {}
        }
    }

    let content_text = text_parts.join("");
    let finish_reason = resp
        .stop_reason
        .unwrap_or_else(|| {
            if !tool_calls.is_empty() {
                "tool_calls".to_string()
            } else {
                "stop".to_string()
            }
        });

    // Build prompt_tokens_details if cache tokens exist
    let prompt_tokens_details = if resp.usage.cache_read_tokens.is_some() {
        Some(PromptTokensDetails {
            cached_tokens: resp.usage.cache_read_tokens.map(|t| t as i32),
            cached_tokens_details: None,
        })
    } else {
        None
    };

    // Build completion_tokens_details if cache write tokens exist
    let completion_tokens_details = if resp.usage.cache_write_tokens.is_some() {
        Some(CompletionTokensDetails {
            reasoning_tokens: None,
            cached_tokens: resp.usage.cache_write_tokens.map(|t| t as i32),
        })
    } else {
        None
    };

    ChatCompletionResponse {
        id: resp.id,
        object: "chat.completion".to_string(),
        created: current_timestamp(),
        model: original_model.to_string(),
        choices: vec![Choice {
            index: 0,
            message: AssistantMessage {
                role: ChatRole::Assistant,
                content: if content_text.is_empty() {
                    None
                } else {
                    Some(content_text)
                },
                tool_calls: if tool_calls.is_empty() {
                    None
                } else {
                    Some(tool_calls)
                },
            },
            finish_reason: Some(finish_reason),
            logprobs: None,
        }],
        usage: CompletionUsage {
            prompt_tokens: resp.usage.input_tokens as i32,
            completion_tokens: resp.usage.output_tokens as i32,
            total_tokens: (resp.usage.input_tokens + resp.usage.output_tokens) as i32,
            completion_tokens_details,
            prompt_tokens_details,
        },
        system_fingerprint: None,
    }
}

// ============================================================================
// Anthropic → Unified
// ============================================================================

pub fn anthropic_request_to_unified(req: &MessageRequest) -> UnifiedChatRequest {
    let system = req.system.as_ref().map(|s| match s {
        SystemContent::Text(text) => text.clone(),
        SystemContent::Messages(msgs) => msgs.iter().map(|m| m.text.clone()).collect::<Vec<_>>().join("\n"),
    });

    let messages = req
        .messages
        .iter()
        .map(|m| {
            let content = convert_anthropic_msg_to_unified(&m.content);
            UnifiedMessage {
                role: m.role.clone(),
                content,
            }
        })
        .collect();

    let tools = req.tools.as_ref().map(|tools| {
        tools
            .iter()
            .filter_map(|t| {
                // tools can be Tool or CodeExecutionTool (serde_json::Value)
                let name = t.get("name")?.as_str()?.to_string();
                let description = t.get("description").and_then(|d| d.as_str()).map(String::from);
                let input_schema = t
                    .get("input_schema")
                    .cloned()
                    .unwrap_or(serde_json::json!({"type": "object"}));
                Some(UnifiedTool {
                    name,
                    description,
                    input_schema,
                })
            })
            .collect()
    });

    UnifiedChatRequest {
        model: req.model.clone(),
        messages,
        max_tokens: Some(req.max_tokens),
        temperature: req.temperature.map(|t| t as f64),
        top_p: req.top_p.map(|t| t as f64),
        stop_sequences: req.stop_sequences.clone(),
        stream: req.stream,
        tools,
        system,
    }
}

fn convert_anthropic_msg_to_unified(content: &MessageContent) -> UnifiedContent {
    match content {
        MessageContent::Text(text) => UnifiedContent::Text(text.clone()),
        MessageContent::Blocks(blocks) => {
            let unified_blocks: Vec<UnifiedContentBlock> = blocks
                .iter()
                .filter_map(|b| match b {
                    AnthropicContentBlock::Text { text, .. } => {
                        Some(UnifiedContentBlock::Text { text: text.clone() })
                    }
                    AnthropicContentBlock::Image { source, .. } => {
                        Some(UnifiedContentBlock::Image {
                            source: crate::services::provider::ImageData {
                                media_type: source.media_type.clone(),
                                data: source.data.clone(),
                            },
                        })
                    }
                    AnthropicContentBlock::ToolUse { id, name, input, .. } => {
                        Some(UnifiedContentBlock::ToolUse {
                            id: id.clone(),
                            name: name.clone(),
                            input: input.clone(),
                        })
                    }
                    AnthropicContentBlock::ToolResult {
                        tool_use_id,
                        content,
                        ..
                    } => {
                        let text = match content {
                            crate::schemas::anthropic::ToolResultValue::Text(t) => t.clone(),
                            crate::schemas::anthropic::ToolResultValue::Blocks(blocks) => {
                                blocks
                                    .iter()
                                    .filter_map(|b| b.as_text().map(String::from))
                                    .collect::<Vec<_>>()
                                    .join("")
                            }
                        };
                        Some(UnifiedContentBlock::ToolResult {
                            tool_use_id: tool_use_id.clone(),
                            content: text,
                        })
                    }
                    // Skip thinking, redacted_thinking, server_tool_use, etc.
                    _ => None,
                })
                .collect();
            UnifiedContent::Blocks(unified_blocks)
        }
    }
}

// ============================================================================
// Unified → Anthropic Response
// ============================================================================

pub fn unified_response_to_anthropic(
    resp: UnifiedChatResponse,
    original_model: &str,
) -> MessageResponse {
    let content: Vec<AnthropicContentBlock> = resp
        .content
        .iter()
        .filter_map(|b| match b {
            UnifiedContentBlock::Text { text } => {
                Some(AnthropicContentBlock::Text {
                    text: text.clone(),
                    cache_control: None,
                })
            }
            UnifiedContentBlock::ToolUse { id, name, input } => {
                Some(AnthropicContentBlock::ToolUse {
                    id: id.clone(),
                    name: name.clone(),
                    input: input.clone(),
                    caller: None,
                })
            }
            _ => None,
        })
        .collect();

    let stop_reason = resp.stop_reason.as_deref().map(|r| match r {
        "stop" | "end_turn" => StopReason::EndTurn,
        "length" | "max_tokens" => StopReason::MaxTokens,
        "stop_sequence" => StopReason::StopSequence,
        "tool_calls" | "tool_use" => StopReason::ToolUse,
        _ => StopReason::EndTurn,
    });

    let has_tool_use = content.iter().any(|b| matches!(b, AnthropicContentBlock::ToolUse { .. }));
    let stop_reason = stop_reason.unwrap_or(if has_tool_use {
        StopReason::ToolUse
    } else {
        StopReason::EndTurn
    });

    MessageResponse {
        id: resp.id,
        response_type: "message".to_string(),
        role: "assistant".to_string(),
        content,
        model: original_model.to_string(),
        stop_reason: Some(stop_reason),
        stop_sequence: None,
        usage: AnthropicUsage {
            input_tokens: resp.usage.input_tokens as i32,
            output_tokens: resp.usage.output_tokens as i32,
            cache_creation_input_tokens: resp.usage.cache_write_tokens.map(|t| t as i32),
            cache_read_input_tokens: resp.usage.cache_read_tokens.map(|t| t as i32),
        },
    }
}

// ============================================================================
// StreamEvent → OpenAI SSE helpers
// ============================================================================

use crate::schemas::openai::{
    ChatCompletionChunk, ChunkChoice, ChunkDelta, FunctionCallDelta, ToolCallDelta,
};

pub fn stream_event_to_openai_chunk(
    event: &StreamEvent,
    completion_id: &str,
    model: &str,
    created: i64,
) -> Option<ChatCompletionChunk> {
    match event {
        StreamEvent::ContentDelta { text } => Some(ChatCompletionChunk {
            id: completion_id.to_string(),
            object: "chat.completion.chunk".to_string(),
            created,
            model: model.to_string(),
            choices: vec![ChunkChoice {
                index: 0,
                delta: ChunkDelta {
                    role: None,
                    content: Some(text.clone()),
                    tool_calls: None,
                },
                finish_reason: None,
                logprobs: None,
            }],
            system_fingerprint: None,
            usage: None,
        }),
        StreamEvent::ToolUseDelta {
            id,
            name,
            input_json,
        } => Some(ChatCompletionChunk {
            id: completion_id.to_string(),
            object: "chat.completion.chunk".to_string(),
            created,
            model: model.to_string(),
            choices: vec![ChunkChoice {
                index: 0,
                delta: ChunkDelta {
                    role: None,
                    content: None,
                    tool_calls: Some(vec![ToolCallDelta {
                        index: 0,
                        id: if id.is_empty() { None } else { Some(id.clone()) },
                        tool_type: if name.is_some() {
                            Some("function".to_string())
                        } else {
                            None
                        },
                        function: Some(FunctionCallDelta {
                            name: name.clone(),
                            arguments: input_json.clone(),
                        }),
                    }]),
                },
                finish_reason: None,
                logprobs: None,
            }],
            system_fingerprint: None,
            usage: None,
        }),
        StreamEvent::Stop { reason } => {
            let finish = match reason.as_str() {
                "end_turn" => "stop",
                "max_tokens" => "length",
                "tool_use" => "tool_calls",
                other => other,
            };
            Some(ChatCompletionChunk {
                id: completion_id.to_string(),
                object: "chat.completion.chunk".to_string(),
                created,
                model: model.to_string(),
                choices: vec![ChunkChoice {
                    index: 0,
                    delta: ChunkDelta::default(),
                    finish_reason: Some(finish.to_string()),
                    logprobs: None,
                }],
                system_fingerprint: None,
                usage: None,
            })
        }
        StreamEvent::Usage(usage) => {
            let prompt_tokens_details = if usage.cache_read_tokens.is_some() {
                Some(PromptTokensDetails {
                    cached_tokens: usage.cache_read_tokens.map(|t| t as i32),
                    cached_tokens_details: None,
                })
            } else {
                None
            };

            let completion_tokens_details = if usage.cache_write_tokens.is_some() {
                Some(CompletionTokensDetails {
                    reasoning_tokens: None,
                    cached_tokens: usage.cache_write_tokens.map(|t| t as i32),
                })
            } else {
                None
            };

            Some(ChatCompletionChunk {
                id: completion_id.to_string(),
                object: "chat.completion.chunk".to_string(),
                created,
                model: model.to_string(),
                choices: vec![],
                system_fingerprint: None,
                usage: Some(CompletionUsage {
                    prompt_tokens: usage.input_tokens as i32,
                    completion_tokens: usage.output_tokens as i32,
                    total_tokens: (usage.input_tokens + usage.output_tokens) as i32,
                    completion_tokens_details,
                    prompt_tokens_details,
                }),
            })
        }
        StreamEvent::Error(_) => None,
    }
}

// ============================================================================
// StreamEvent → Anthropic SSE helpers
// ============================================================================

pub fn stream_event_to_anthropic_sse(
    event: &StreamEvent,
    msg_id: &str,
    model: &str,
    block_index: &mut i32,
) -> Vec<(String, serde_json::Value)> {
    // Returns list of (event_type, data) pairs
    let mut events = Vec::new();

    match event {
        StreamEvent::ContentDelta { text } => {
            events.push((
                "content_block_delta".to_string(),
                serde_json::json!({
                    "type": "content_block_delta",
                    "index": *block_index,
                    "delta": {
                        "type": "text_delta",
                        "text": text
                    }
                }),
            ));
        }
        StreamEvent::ToolUseDelta {
            id,
            name,
            input_json,
        } => {
            if name.is_some() {
                // Tool use start — new content block
                events.push((
                    "content_block_start".to_string(),
                    serde_json::json!({
                        "type": "content_block_start",
                        "index": *block_index,
                        "content_block": {
                            "type": "tool_use",
                            "id": id,
                            "name": name,
                            "input": {}
                        }
                    }),
                ));
            }
            if let Some(ref json_str) = input_json {
                events.push((
                    "content_block_delta".to_string(),
                    serde_json::json!({
                        "type": "content_block_delta",
                        "index": *block_index,
                        "delta": {
                            "type": "input_json_delta",
                            "partial_json": json_str
                        }
                    }),
                ));
            }
        }
        StreamEvent::Stop { reason } => {
            let stop_reason = match reason.as_str() {
                "stop" => "end_turn",
                "length" => "max_tokens",
                "tool_calls" => "tool_use",
                other => other,
            };
            events.push((
                "message_delta".to_string(),
                serde_json::json!({
                    "type": "message_delta",
                    "delta": {
                        "stop_reason": stop_reason,
                        "stop_sequence": null
                    }
                }),
            ));
        }
        StreamEvent::Usage(usage) => {
            events.push((
                "message_delta".to_string(),
                serde_json::json!({
                    "type": "message_delta",
                    "usage": {
                        "output_tokens": usage.output_tokens
                    }
                }),
            ));
        }
        StreamEvent::Error(msg) => {
            events.push((
                "error".to_string(),
                serde_json::json!({
                    "type": "error",
                    "error": {
                        "type": "api_error",
                        "message": msg
                    }
                }),
            ));
        }
    }

    events
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schemas::openai::{ChatCompletionRequest, ChatMessage, ChatRole, MessageContent as OpenAIMessageContent};
    use crate::schemas::anthropic::{Message as AntMessage, MessageContent as AntMsgContent, MessageRequest};

    #[test]
    fn test_openai_to_unified_basic() {
        let req = ChatCompletionRequest {
            model: "gpt-4o".to_string(),
            messages: vec![
                ChatMessage {
                    role: ChatRole::System,
                    content: Some(OpenAIMessageContent::Text("You are helpful".to_string())),
                    name: None,
                    tool_calls: None,
                    tool_call_id: None,
                },
                ChatMessage {
                    role: ChatRole::User,
                    content: Some(OpenAIMessageContent::Text("Hello".to_string())),
                    name: None,
                    tool_calls: None,
                    tool_call_id: None,
                },
            ],
            temperature: Some(0.7),
            max_tokens: Some(100),
            max_completion_tokens: None,
            stream: false,
            stream_options: None,
            top_p: None,
            stop: None,
            presence_penalty: None,
            frequency_penalty: None,
            tools: None,
            tool_choice: None,
            response_format: None,
            seed: None,
            user: None,
            n: None,
            logprobs: None,
            top_logprobs: None,
        };

        let unified = openai_request_to_unified(&req);
        assert_eq!(unified.system, Some("You are helpful".to_string()));
        assert_eq!(unified.messages.len(), 1); // system extracted
        assert_eq!(unified.messages[0].role, "user");
        assert!((unified.temperature.unwrap() - 0.7).abs() < 0.001);
    }

    #[test]
    fn test_unified_to_openai_response() {
        let resp = UnifiedChatResponse {
            id: "test-123".to_string(),
            model: "gpt-4o".to_string(),
            content: vec![UnifiedContentBlock::Text {
                text: "Hello!".to_string(),
            }],
            stop_reason: Some("stop".to_string()),
            usage: UnifiedUsage {
                input_tokens: 10,
                output_tokens: 5,
                ..Default::default()
            },
        };

        let openai = unified_response_to_openai(resp, "gpt-4o");
        assert_eq!(openai.choices[0].message.content, Some("Hello!".to_string()));
        assert_eq!(openai.usage.prompt_tokens, 10);
        assert_eq!(openai.usage.completion_tokens, 5);
    }

    #[test]
    fn test_anthropic_to_unified_basic() {
        let req = MessageRequest::new(
            "claude-sonnet-4",
            vec![AntMessage::user("Hello")],
            1024,
        )
        .with_system("Be helpful");

        let unified = anthropic_request_to_unified(&req);
        assert_eq!(unified.system, Some("Be helpful".to_string()));
        assert_eq!(unified.messages.len(), 1);
        assert_eq!(unified.max_tokens, Some(1024));
    }

    #[test]
    fn test_unified_to_anthropic_response() {
        let resp = UnifiedChatResponse {
            id: "msg-123".to_string(),
            model: "gpt-4o".to_string(),
            content: vec![UnifiedContentBlock::Text {
                text: "Hi!".to_string(),
            }],
            stop_reason: Some("stop".to_string()),
            usage: UnifiedUsage {
                input_tokens: 10,
                output_tokens: 5,
                ..Default::default()
            },
        };

        let anthropic = unified_response_to_anthropic(resp, "claude-sonnet-4");
        assert_eq!(anthropic.model, "claude-sonnet-4");
        assert_eq!(anthropic.content.len(), 1);
        assert!(matches!(anthropic.stop_reason, Some(StopReason::EndTurn)));
    }
}
