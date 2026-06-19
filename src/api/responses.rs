//! OpenAI Responses API endpoint (`POST /v1/responses`).
//!
//! The Responses API is OpenAI's newer surface (`client.responses.create(...)`).
//! Amazon Bedrock's OpenAI-compatible endpoint serves GPT models only through
//! this API, so this handler accepts Responses requests, translates them into
//! the internal Chat Completions representation, drives the existing Bedrock
//! Converse / ProviderRouter pipeline, and shapes the result back into a
//! Responses object.
//!
//! Streaming emits the standard Responses SSE event sequence
//! (`response.output_text.delta` → `response.completed`).

use axum::{
    body::{Body, Bytes},
    extract::State,
    http::HeaderMap,
    response::{sse::Event, IntoResponse, Response, Sse},
    Extension, Json,
};
use futures::stream::Stream;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Instant;
use uuid::Uuid;

use crate::api::chat_completions::{
    build_converse_request_from_openai, convert_converse_to_openai, OpenAIApiError,
};
use crate::converters::OpenAIToBedrockConverter;
use crate::schemas::openai::{
    ChatCompletionRequest, ChatMessage, ChatRole, MessageContent,
};
use crate::schemas::openai_responses::{
    generate_message_id, generate_response_id, ResponsesInput, ResponsesItemContent,
    ResponsesOutputContent, ResponsesOutputItem, ResponsesRequest, ResponsesResponse,
    ResponsesUsage,
};
use crate::server::state::AppState;

// ============================================================================
// Response wrapper (JSON or SSE stream)
// ============================================================================

/// Either a JSON Responses object or an SSE stream of Responses events.
///
/// `Json`/`Stream` are produced by the internal Converse translation path;
/// `RawJson`/`RawStream` are produced by the mantle passthrough path, which
/// relays the upstream OpenAI response verbatim.
pub enum ResponsesApiResponse {
    Json(Json<ResponsesResponse>),
    Stream(Sse<std::pin::Pin<Box<dyn Stream<Item = Result<Event, Infallible>> + Send>>>),
    /// Raw upstream JSON (mantle passthrough, non-streaming).
    RawJson(serde_json::Value),
    /// Raw upstream SSE byte stream (mantle passthrough, streaming).
    RawStream(Body),
}

impl IntoResponse for ResponsesApiResponse {
    fn into_response(self) -> Response {
        match self {
            ResponsesApiResponse::Json(json) => json.into_response(),
            ResponsesApiResponse::Stream(sse) => sse.into_response(),
            ResponsesApiResponse::RawJson(value) => Json(value).into_response(),
            ResponsesApiResponse::RawStream(body) => Response::builder()
                .header("content-type", "text/event-stream")
                .header("cache-control", "no-cache")
                .body(body)
                .expect("valid SSE response")
                .into_response(),
        }
    }
}

// ============================================================================
// Handler
// ============================================================================

/// POST /v1/responses — OpenAI Responses API.
///
/// Routing: model ids that match the Bedrock mantle patterns (e.g. `openai.gpt-5.5`)
/// are forwarded transparently to Bedrock's native OpenAI Responses endpoint,
/// preserving all request/response fields. Everything else goes through the
/// internal Responses→ChatCompletions→Bedrock Converse translation pipeline.
pub async fn create_response(
    State(state): State<AppState>,
    _headers: HeaderMap,
    _api_key_info: Option<Extension<crate::middleware::auth::ApiKeyInfo>>,
    body: Bytes,
) -> Result<ResponsesApiResponse, OpenAIApiError> {
    // Parse just enough of the raw body to make a routing decision. We keep the
    // raw bytes around so the mantle passthrough preserves fields (e.g. `reasoning`,
    // `text.verbosity`) that the strongly-typed `ResponsesRequest` would drop.
    let raw: serde_json::Value = serde_json::from_slice(&body)
        .map_err(|e| OpenAIApiError::bad_request(format!("Invalid JSON body: {e}")))?;
    let model = raw
        .get("model")
        .and_then(|m| m.as_str())
        .unwrap_or_default()
        .to_string();
    let stream = raw.get("stream").and_then(|s| s.as_bool()).unwrap_or(false);

    // Mantle passthrough branch.
    if let Some(mantle) = state.mantle_for(&model) {
        return mantle_passthrough(mantle.clone(), body, stream, &model).await;
    }

    // Legacy typed path: re-deserialize into the strongly-typed request and run
    // the existing Converse translation pipeline.
    let request: ResponsesRequest = serde_json::from_slice(&body)
        .map_err(|e| OpenAIApiError::bad_request(format!("Invalid Responses request: {e}")))?;

    let request_id = Uuid::new_v4().to_string();
    let start_time = Instant::now();

    // Translate the Responses request into the internal Chat Completions shape.
    let chat_request = responses_to_chat_request(&request);

    tracing::info!(
        request_id = %request_id,
        model = %request.model,
        stream = request.stream,
        "Processing Responses API request"
    );

    // Resolve the Bedrock model ID (GPT and Claude model IDs both flow through here).
    let openai_converter = OpenAIToBedrockConverter::new();
    let bedrock_model = openai_converter.convert_model_id(&chat_request.model);
    let bedrock_model = state.bedrock.get_bedrock_model_id(&bedrock_model);

    let converse_request =
        build_converse_request_from_openai(&state, &chat_request, &bedrock_model)?;

    if request.stream {
        let sse = create_responses_stream(&state, converse_request, &request.model).await?;
        return Ok(ResponsesApiResponse::Stream(sse));
    }

    let converse_output = state.bedrock.converse(converse_request).await.map_err(|e| {
        tracing::error!(error = %e, "Bedrock Converse API call failed (responses)");
        OpenAIApiError::from_bedrock_error(&e)
    })?;

    let chat_response = convert_converse_to_openai(converse_output, &request.model)?;
    let response = chat_response_to_responses(chat_response);

    tracing::info!(
        request_id = %request_id,
        model = %response.model,
        input_tokens = response.usage.input_tokens,
        output_tokens = response.usage.output_tokens,
        duration_ms = start_time.elapsed().as_millis(),
        "Responses API request completed"
    );

    Ok(ResponsesApiResponse::Json(Json(response)))
}

// ============================================================================
// Mantle passthrough (native OpenAI Responses API on Bedrock)
// ============================================================================

/// Forward a Responses request transparently to the Bedrock mantle endpoint.
///
/// The request body is sent (almost) verbatim and the upstream response — JSON
/// or `text/event-stream` — is relayed back unchanged.
async fn mantle_passthrough(
    mantle: Arc<crate::services::MantleClient>,
    body: Bytes,
    stream: bool,
    model: &str,
) -> Result<ResponsesApiResponse, OpenAIApiError> {
    let request_id = Uuid::new_v4().to_string();
    let start_time = Instant::now();
    tracing::info!(
        request_id = %request_id,
        model = %model,
        stream = stream,
        "Processing Responses API request via mantle passthrough"
    );

    let bytes = body.to_vec();

    if stream {
        let upstream = mantle
            .responses_stream(bytes)
            .await
            .map_err(mantle_err_to_openai)?;
        // Relay the upstream SSE byte stream through unchanged.
        let byte_stream = upstream.bytes_stream();
        tracing::info!(
            request_id = %request_id,
            duration_ms = start_time.elapsed().as_millis(),
            "Mantle passthrough stream established"
        );
        return Ok(ResponsesApiResponse::RawStream(Body::from_stream(
            byte_stream,
        )));
    }

    let json = mantle
        .responses_json(bytes)
        .await
        .map_err(mantle_err_to_openai)?;
    tracing::info!(
        request_id = %request_id,
        model = %model,
        duration_ms = start_time.elapsed().as_millis(),
        "Mantle passthrough request completed"
    );
    Ok(ResponsesApiResponse::RawJson(json))
}

/// Map a `MantleError` onto the OpenAI-style API error, preserving upstream status.
fn mantle_err_to_openai(err: crate::services::MantleError) -> OpenAIApiError {
    use crate::services::MantleError;
    match err {
        MantleError::Upstream { status, body } => {
            // Preserve the upstream status code; surface the upstream body as the message.
            OpenAIApiError {
                status: axum::http::StatusCode::from_u16(status)
                    .unwrap_or(axum::http::StatusCode::BAD_GATEWAY),
                error: crate::schemas::openai::OpenAIErrorResponse::server_error(&body),
            }
        }
        MantleError::NoCredentials => OpenAIApiError {
            status: axum::http::StatusCode::SERVICE_UNAVAILABLE,
            error: crate::schemas::openai::OpenAIErrorResponse::server_error(
                "Mantle passthrough has no credentials configured",
            ),
        },
        MantleError::Signing(msg) => OpenAIApiError {
            status: axum::http::StatusCode::BAD_GATEWAY,
            error: crate::schemas::openai::OpenAIErrorResponse::server_error(&format!(
                "Mantle signing error: {msg}"
            )),
        },
        MantleError::Http(msg) => OpenAIApiError {
            status: axum::http::StatusCode::BAD_GATEWAY,
            error: crate::schemas::openai::OpenAIErrorResponse::server_error(&format!(
                "Mantle upstream connection error: {msg}"
            )),
        },
    }
}

// ============================================================================
// Request translation: Responses -> Chat Completions
// ============================================================================

/// Convert a Responses request into the internal Chat Completions request.
fn responses_to_chat_request(request: &ResponsesRequest) -> ChatCompletionRequest {
    let mut messages: Vec<ChatMessage> = Vec::new();

    // `instructions` becomes a leading system message.
    if let Some(instructions) = &request.instructions {
        if !instructions.trim().is_empty() {
            messages.push(text_message(ChatRole::System, instructions.clone()));
        }
    }

    match &request.input {
        ResponsesInput::Text(text) => {
            messages.push(text_message(ChatRole::User, text.clone()));
        }
        ResponsesInput::Items(items) => {
            for item in items {
                let role = parse_role(&item.role);
                let text = match &item.content {
                    ResponsesItemContent::Text(s) => s.clone(),
                    ResponsesItemContent::Parts(_) => item.content.to_text(),
                };
                messages.push(text_message(role, text));
            }
        }
    }

    ChatCompletionRequest {
        model: request.model.clone(),
        messages,
        temperature: request.temperature,
        max_tokens: request.max_output_tokens,
        max_completion_tokens: None,
        stream: request.stream,
        stream_options: None,
        top_p: request.top_p,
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
    }
}

/// Map a Responses role string to a Chat role. "developer" maps to system.
fn parse_role(role: &str) -> ChatRole {
    match role {
        "assistant" => ChatRole::Assistant,
        "system" | "developer" => ChatRole::System,
        "tool" => ChatRole::Tool,
        _ => ChatRole::User,
    }
}

/// Build a simple text chat message.
fn text_message(role: ChatRole, text: String) -> ChatMessage {
    ChatMessage {
        role,
        content: Some(MessageContent::Text(text)),
        name: None,
        tool_calls: None,
        tool_call_id: None,
    }
}

// ============================================================================
// Response translation: Chat Completions -> Responses
// ============================================================================

/// Convert an internal Chat Completions response into a Responses object.
fn chat_response_to_responses(
    chat: crate::schemas::openai::ChatCompletionResponse,
) -> ResponsesResponse {
    let text = chat
        .choices
        .first()
        .and_then(|c| c.message.content.clone())
        .unwrap_or_default();

    let status = chat
        .choices
        .first()
        .and_then(|c| c.finish_reason.as_deref())
        .map(|r| if r == "length" { "incomplete" } else { "completed" })
        .unwrap_or("completed")
        .to_string();

    let output = vec![ResponsesOutputItem {
        item_type: "message".to_string(),
        id: generate_message_id(),
        status: "completed".to_string(),
        role: "assistant".to_string(),
        content: vec![ResponsesOutputContent {
            content_type: "output_text".to_string(),
            text: text.clone(),
            annotations: Vec::new(),
        }],
    }];

    ResponsesResponse {
        id: generate_response_id(),
        object: "response".to_string(),
        created_at: chat.created,
        model: chat.model,
        status,
        output,
        output_text: Some(text),
        usage: ResponsesUsage {
            input_tokens: chat.usage.prompt_tokens,
            output_tokens: chat.usage.completion_tokens,
            total_tokens: chat.usage.total_tokens,
        },
    }
}

// ============================================================================
// Streaming
// ============================================================================

/// Stream a Responses request via Bedrock ConverseStream, emitting the standard
/// Responses SSE event sequence.
async fn create_responses_stream(
    state: &AppState,
    request: crate::services::ConverseRequest,
    original_model: &str,
) -> Result<
    Sse<std::pin::Pin<Box<dyn Stream<Item = Result<Event, Infallible>> + Send>>>,
    OpenAIApiError,
> {
    use aws_sdk_bedrockruntime::types::ConverseStreamOutput;

    let mut stream_response = state.bedrock.converse_stream(request).await.map_err(|e| {
        tracing::error!(error = %e, "Bedrock ConverseStream API call failed (responses)");
        OpenAIApiError::from_bedrock_error(&e)
    })?;

    let response_id = generate_response_id();
    let message_id = generate_message_id();
    let model_id = original_model.to_string();
    let created = crate::schemas::openai::current_timestamp();

    let stream = async_stream::stream! {
        // response.created
        let created_obj = ResponsesResponse {
            id: response_id.clone(),
            object: "response".to_string(),
            created_at: created,
            model: model_id.clone(),
            status: "in_progress".to_string(),
            output: Vec::new(),
            output_text: None,
            usage: ResponsesUsage { input_tokens: 0, output_tokens: 0, total_tokens: 0 },
        };
        yield sse_event("response.created", &serde_json::json!({ "response": created_obj }));

        let mut accumulated = String::new();
        let mut input_tokens = 0i32;
        let mut output_tokens = 0i32;

        loop {
            match stream_response.recv().await {
                Ok(Some(event)) => match event {
                    ConverseStreamOutput::ContentBlockDelta(block_delta) => {
                        if let Some(delta) = block_delta.delta() {
                            if let aws_sdk_bedrockruntime::types::ContentBlockDelta::Text(text) = delta {
                                accumulated.push_str(text);
                                yield sse_event(
                                    "response.output_text.delta",
                                    &serde_json::json!({
                                        "item_id": message_id,
                                        "output_index": 0,
                                        "content_index": 0,
                                        "delta": text,
                                    }),
                                );
                            }
                        }
                    }
                    ConverseStreamOutput::Metadata(metadata_event) => {
                        if let Some(usage) = metadata_event.usage() {
                            input_tokens = usage.input_tokens();
                            output_tokens = usage.output_tokens();
                        }
                    }
                    _ => {}
                },
                Ok(None) => {
                    // response.completed (carries the final aggregated response)
                    let completed = ResponsesResponse {
                        id: response_id.clone(),
                        object: "response".to_string(),
                        created_at: created,
                        model: model_id.clone(),
                        status: "completed".to_string(),
                        output: vec![ResponsesOutputItem {
                            item_type: "message".to_string(),
                            id: message_id.clone(),
                            status: "completed".to_string(),
                            role: "assistant".to_string(),
                            content: vec![ResponsesOutputContent {
                                content_type: "output_text".to_string(),
                                text: accumulated.clone(),
                                annotations: Vec::new(),
                            }],
                        }],
                        output_text: Some(accumulated.clone()),
                        usage: ResponsesUsage {
                            input_tokens,
                            output_tokens,
                            total_tokens: input_tokens + output_tokens,
                        },
                    };
                    yield sse_event("response.completed", &serde_json::json!({ "response": completed }));
                    yield Ok(Event::default().data("[DONE]"));
                    break;
                }
                Err(e) => {
                    tracing::error!(error = %e, "Responses stream error");
                    yield sse_event("error", &serde_json::json!({ "message": e.to_string() }));
                    break;
                }
            }
        }
    };

    Ok(Sse::new(Box::pin(stream)))
}

/// Build a named SSE event with a JSON data payload.
fn sse_event(event_type: &str, data: &serde_json::Value) -> Result<Event, Infallible> {
    let json = serde_json::to_string(data).unwrap_or_default();
    Ok(Event::default().event(event_type).data(json))
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_raw_routing_extracts_model_and_preserves_unknown_fields() {
        // A request with GPT-5.5-only fields (`reasoning`, `text.verbosity`) that
        // the typed `ResponsesRequest` does not model. The passthrough path operates
        // on raw JSON, so these must survive round-tripping.
        let body = serde_json::json!({
            "model": "openai.gpt-5.5",
            "input": "hi",
            "stream": true,
            "reasoning": {"effort": "high"},
            "text": {"verbosity": "low"}
        });
        let bytes = serde_json::to_vec(&body).unwrap();
        let raw: serde_json::Value = serde_json::from_slice(&bytes).unwrap();

        let model = raw.get("model").and_then(|m| m.as_str()).unwrap_or_default();
        let stream = raw.get("stream").and_then(|s| s.as_bool()).unwrap_or(false);
        assert_eq!(model, "openai.gpt-5.5");
        assert!(stream);
        // Unknown fields preserved.
        assert_eq!(raw["reasoning"]["effort"], "high");
        assert_eq!(raw["text"]["verbosity"], "low");
    }

    #[test]
    fn test_responses_to_chat_string_input() {
        let req = ResponsesRequest {
            model: "openai.gpt-5.5".to_string(),
            input: ResponsesInput::Text("Hello".to_string()),
            instructions: Some("Be terse.".to_string()),
            max_output_tokens: Some(128),
            temperature: Some(0.5),
            top_p: None,
            stream: false,
        };
        let chat = responses_to_chat_request(&req);
        assert_eq!(chat.messages.len(), 2);
        assert_eq!(chat.messages[0].role, ChatRole::System);
        assert_eq!(chat.messages[1].role, ChatRole::User);
        assert_eq!(chat.max_tokens, Some(128));
        assert_eq!(chat.model, "openai.gpt-5.5");
    }

    #[test]
    fn test_responses_to_chat_items_input() {
        let req = ResponsesRequest {
            model: "m".to_string(),
            input: ResponsesInput::Items(vec![
                crate::schemas::openai_responses::ResponsesInputItem {
                    role: "user".to_string(),
                    content: ResponsesItemContent::Text("hi".to_string()),
                },
                crate::schemas::openai_responses::ResponsesInputItem {
                    role: "assistant".to_string(),
                    content: ResponsesItemContent::Text("hello".to_string()),
                },
            ]),
            instructions: None,
            max_output_tokens: None,
            temperature: None,
            top_p: None,
            stream: false,
        };
        let chat = responses_to_chat_request(&req);
        assert_eq!(chat.messages.len(), 2);
        assert_eq!(chat.messages[0].role, ChatRole::User);
        assert_eq!(chat.messages[1].role, ChatRole::Assistant);
    }

    #[test]
    fn test_chat_response_to_responses() {
        use crate::schemas::openai::{
            AssistantMessage, ChatCompletionResponse, Choice, CompletionUsage,
        };
        let chat = ChatCompletionResponse {
            id: "chatcmpl-x".to_string(),
            object: "chat.completion".to_string(),
            created: 123,
            model: "openai.gpt-5.5".to_string(),
            choices: vec![Choice {
                index: 0,
                message: AssistantMessage {
                    role: ChatRole::Assistant,
                    content: Some("Hi there".to_string()),
                    tool_calls: None,
                },
                finish_reason: Some("stop".to_string()),
                logprobs: None,
            }],
            usage: CompletionUsage {
                prompt_tokens: 5,
                completion_tokens: 2,
                total_tokens: 7,
                completion_tokens_details: None,
                prompt_tokens_details: None,
            },
            system_fingerprint: None,
        };
        let resp = chat_response_to_responses(chat);
        assert_eq!(resp.object, "response");
        assert_eq!(resp.status, "completed");
        assert_eq!(resp.output_text.as_deref(), Some("Hi there"));
        assert_eq!(resp.output[0].content[0].text, "Hi there");
        assert_eq!(resp.usage.input_tokens, 5);
        assert_eq!(resp.usage.total_tokens, 7);
    }

    #[test]
    fn test_parse_role_developer_maps_to_system() {
        assert_eq!(parse_role("developer"), ChatRole::System);
        assert_eq!(parse_role("system"), ChatRole::System);
        assert_eq!(parse_role("assistant"), ChatRole::Assistant);
        assert_eq!(parse_role("anything"), ChatRole::User);
    }
}
