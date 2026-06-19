//! Messages API endpoint
//!
//! This module implements the POST /v1/messages endpoint for the Anthropic Messages API.
//! It handles request conversion, Bedrock/Gemini API calls, and response conversion.
//! Supports both streaming and non-streaming responses using the Converse API or Gemini API.

use aws_sdk_bedrockruntime::types::{
    ContentBlock as SdkContentBlock, ConversationRole, ConverseStreamOutput,
    InferenceConfiguration, Message as SdkMessage, SystemContentBlock, Tool as SdkTool,
    ToolConfiguration, ToolInputSchema as SdkToolInputSchema, ToolResultContentBlock,
    ToolResultStatus, ToolSpecification, ToolUseBlock,
};
use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{
        sse::{Event, Sse},
        IntoResponse, Response,
    },
    Extension, Json,
};
use futures::stream::Stream;
use serde::{Deserialize, Serialize};
use std::convert::Infallible;
use std::time::Instant;
use uuid::Uuid;

use crate::converters::{
    AnthropicToGeminiConverter, ConversionError, GeminiToAnthropicConverter,
};
use crate::schemas::anthropic::{
    ContentBlock, ErrorResponse, Message, MessageContent, MessageRequest, MessageResponse,
    StopReason, SystemContent, SystemMessage, ToolResultValue, Usage,
};
use crate::server::state::AppState;
use crate::services::{BedrockError, ConverseRequest, ProviderError};
use crate::services::unified_conv::{
    anthropic_request_to_unified, unified_response_to_anthropic,
    stream_event_to_anthropic_sse,
};
use crate::utils::{truncate_str, ToolNameMapper};

// ============================================================================
// Backend Selection
// ============================================================================

/// Backend type for API requests
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Backend {
    Bedrock,
    Gemini,
    /// Routed via ProviderRouter (OpenAI, DeepSeek, etc.)
    ProviderRouted,
}

/// Determine which backend to use based on model name and availability
fn select_backend(state: &AppState, model: &str) -> Backend {
    // Check if ProviderRouter has a non-Bedrock/Gemini provider for this model
    if let Ok(provider) = state.provider_router.route(model) {
        let name = provider.name();
        if name != "bedrock" && name != "gemini" {
            return Backend::ProviderRouted;
        }
    }

    // Check if model explicitly requests Gemini
    if model.starts_with("gemini-") {
        if state.is_gemini_available() {
            return Backend::Gemini;
        }
        tracing::warn!(
            model = %model,
            "Gemini model requested but Gemini service not available, falling back to Bedrock"
        );
    }

    Backend::Bedrock
}

// ============================================================================
// Error Types
// ============================================================================

/// API error response with HTTP status code
#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    pub error_type: String,
    pub message: String,
}

impl ApiError {
    pub fn bad_request(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            error_type: "invalid_request_error".to_string(),
            message: message.into(),
        }
    }

    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::UNAUTHORIZED,
            error_type: "authentication_error".to_string(),
            message: message.into(),
        }
    }

    pub fn rate_limited(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::TOO_MANY_REQUESTS,
            error_type: "rate_limit_error".to_string(),
            message: message.into(),
        }
    }

    pub fn internal_error(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            error_type: "api_error".to_string(),
            message: message.into(),
        }
    }

    pub fn service_unavailable(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::SERVICE_UNAVAILABLE,
            error_type: "overloaded_error".to_string(),
            message: message.into(),
        }
    }

    pub fn from_bedrock_error(err: &BedrockError) -> Self {
        match err {
            BedrockError::Throttled(msg) => Self::rate_limited(msg),
            BedrockError::ValidationError(msg) => Self::bad_request(msg),
            BedrockError::ModelNotFound(msg) => Self::bad_request(format!("Model not found: {}", msg)),
            BedrockError::AccessDenied(msg) => Self::unauthorized(msg),
            BedrockError::ServiceUnavailable(msg) => Self::service_unavailable(msg),
            BedrockError::InternalError(msg) => Self::internal_error(msg),
            BedrockError::Serialization(msg) => Self::bad_request(format!("Serialization error: {}", msg)),
            BedrockError::Deserialization(msg) => Self::internal_error(format!("Response error: {}", msg)),
            BedrockError::ApiError { message, .. } => Self::internal_error(message),
            BedrockError::Unknown(msg) => Self::internal_error(msg),
        }
    }

    pub fn from_provider_error(err: &ProviderError) -> Self {
        match err {
            ProviderError::Auth(msg) => Self::unauthorized(msg),
            ProviderError::RateLimited(msg) => Self::rate_limited(msg),
            ProviderError::ModelNotFound(msg) => Self::bad_request(format!("Model not found: {}", msg)),
            ProviderError::Timeout => Self::internal_error("Request timed out"),
            ProviderError::NoCredentials => Self::unauthorized("No available credentials"),
            ProviderError::Api { message, .. } => Self::internal_error(message),
            ProviderError::Http(msg) => Self::internal_error(msg),
            ProviderError::Internal(msg) => Self::internal_error(msg),
        }
    }

    pub fn from_conversion_error(err: &ConversionError) -> Self {
        match err {
            ConversionError::InvalidContentBlock(msg) => Self::bad_request(msg),
            ConversionError::InvalidMessage(msg) => Self::bad_request(msg),
            ConversionError::InvalidTool(msg) => Self::bad_request(msg),
            ConversionError::Base64DecodeError(msg) => Self::bad_request(format!("Invalid base64: {}", msg)),
            ConversionError::MissingField(field) => Self::bad_request(format!("Missing required field: {}", field)),
            ConversionError::UnsupportedFeature(msg) => Self::bad_request(format!("Unsupported feature: {}", msg)),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let error_response = ErrorResponse::new(&self.error_type, &self.message);
        (self.status, Json(error_response)).into_response()
    }
}

// ============================================================================
// Streaming Response Type
// ============================================================================

/// Enum to represent either a JSON response or an SSE stream
pub enum MessageApiResponse {
    Json(Json<MessageResponse>),
    Stream(Sse<std::pin::Pin<Box<dyn Stream<Item = Result<Event, Infallible>> + Send>>>),
}

impl IntoResponse for MessageApiResponse {
    fn into_response(self) -> Response {
        match self {
            MessageApiResponse::Json(json) => json.into_response(),
            MessageApiResponse::Stream(sse) => sse.into_response(),
        }
    }
}

// ============================================================================
// Handler Implementation
// ============================================================================

/// POST /v1/messages - Create a message
///
/// This endpoint accepts Anthropic Messages API requests, converts them to Bedrock or Gemini format,
/// calls the appropriate backend API, and returns the response in Anthropic format.
///
/// Supports both streaming and non-streaming responses.
pub async fn create_message(
    State(state): State<AppState>,
    headers: HeaderMap,
    api_key_info: Option<Extension<crate::middleware::auth::ApiKeyInfo>>,
    Json(mut request): Json<MessageRequest>,
) -> Result<MessageApiResponse, ApiError> {
    let start_time = Instant::now();
    let request_id = Uuid::new_v4().to_string();

    // Hoist any `system`-role messages out of `messages` into the top-level
    // `system` field (some clients place system prompts inline; Bedrock Converse
    // only accepts user/assistant roles).
    normalize_system_messages(&mut request);

    // Extract API key info for logging
    let user_id = api_key_info.as_ref().map(|k| k.user_id.as_str()).unwrap_or("unknown");
    let _api_key = api_key_info.as_ref().map(|k| k.api_key.as_str()).unwrap_or("none");
    let tools_used = request.tools.as_ref().map_or(false, |t| !t.is_empty());

    // Inject prompt cache breakpoints if enabled
    if state.settings.features.prompt_caching_enabled {
        crate::services::prompt_cache::inject_cache_breakpoints(&mut request);
    }

    // Determine which backend to use
    let backend = select_backend(&state, &request.model);

    tracing::info!(
        request_id = %request_id,
        model = %request.model,
        backend = ?backend,
        message_count = request.messages.len(),
        max_tokens = request.max_tokens,
        stream = request.stream,
        "Processing messages request"
    );

    // Print prompts if enabled (for debugging)
    if state.settings.print_prompts {
        print_request_prompts(&request_id, &request);
    }

    // Extract beta headers for feature flags
    let _beta_header = headers
        .get("anthropic-beta")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());

    // Route to appropriate backend
    match backend {
        Backend::ProviderRouted => {
            handle_provider_routed_request(&state, &request, &request_id, start_time, user_id, tools_used).await
        }
        Backend::Gemini => {
            handle_gemini_request(&state, &request, &request_id, start_time, user_id, tools_used).await
        }
        Backend::Bedrock => {
            handle_bedrock_request(&state, &request, &request_id, start_time, user_id, tools_used).await
        }
    }
}

/// Handle request using Bedrock backend
async fn handle_bedrock_request(
    state: &AppState,
    request: &MessageRequest,
    request_id: &str,
    start_time: Instant,
    user_id: &str,
    tools_used: bool,
) -> Result<MessageApiResponse, ApiError> {
    let bedrock_model = state.bedrock.get_bedrock_model_id(&request.model);
    let api_key = "truncated"; // Placeholder - actual key already logged at entry point

    tracing::debug!(
        request_id = %request_id,
        bedrock_model = %bedrock_model,
        "Routing to Bedrock backend"
    );

    // Build Converse request (returns mapper for restoring long tool names)
    let (converse_request, tool_name_mapper) = build_converse_request(state, request)?;

    // Handle streaming vs non-streaming
    if request.stream {
        let sse_stream = create_streaming_response(state, converse_request, request_id, &request.model, &bedrock_model, tool_name_mapper).await?;
        return Ok(MessageApiResponse::Stream(sse_stream));
    }

    // Non-streaming response using Converse API
    let converse_output = state
        .bedrock
        .converse(converse_request)
        .await
        .map_err(|e| {
            tracing::error!(error = %e, "Bedrock Converse API call failed");
            ApiError::from_bedrock_error(&e)
        })?;

    // Convert Converse response to Anthropic format (restore original tool names)
    let response = convert_converse_response(converse_output, &request.model, &tool_name_mapper)?;

    let duration_ms = start_time.elapsed().as_millis();

    // Extract cache token info
    let cache_read_tokens = response.usage.cache_read_input_tokens.unwrap_or(0);
    let cache_write_tokens = response.usage.cache_creation_input_tokens.unwrap_or(0);

    // Record Prometheus metrics
    crate::middleware::metrics::record_cache_metrics(
        &response.model,
        cache_read_tokens as i64,
        cache_write_tokens as i64,
    );
    crate::middleware::metrics::record_token_metrics(
        user_id,
        &response.model,
        response.usage.input_tokens as i64,
        response.usage.output_tokens as i64,
        cache_read_tokens as i64,
        cache_write_tokens as i64,
    );
    if tools_used {
        crate::middleware::metrics::record_tool_usage(&response.model);
    }

    tracing::info!(
        request_id = %request_id,
        user_id = %user_id,
        api_key = %api_key,
        model = %response.model,
        bedrock_model = %bedrock_model,
        input_tokens = response.usage.input_tokens,
        output_tokens = response.usage.output_tokens,
        cache_read_tokens = cache_read_tokens,
        cache_write_tokens = cache_write_tokens,
        tools_used = tools_used,
        stop_reason = ?response.stop_reason,
        duration_ms = duration_ms,
        "Bedrock request completed successfully"
    );

    Ok(MessageApiResponse::Json(Json(response)))
}

/// Handle request using Gemini backend
async fn handle_gemini_request(
    state: &AppState,
    request: &MessageRequest,
    request_id: &str,
    start_time: Instant,
    user_id: &str,
    tools_used: bool,
) -> Result<MessageApiResponse, ApiError> {
    let gemini_service = state.gemini_service.as_ref().ok_or_else(|| {
        ApiError::internal_error("Gemini service not available")
    })?;
    let api_key = "truncated"; // Placeholder - actual key already logged at entry point

    // Convert Anthropic request to Gemini format
    let converter = AnthropicToGeminiConverter::new();
    let (gemini_model, gemini_request) = converter
        .convert_request(request)
        .map_err(|e| ApiError::bad_request(format!("Request conversion error: {}", e)))?;

    tracing::debug!(
        request_id = %request_id,
        gemini_model = %gemini_model,
        "Routing to Gemini backend"
    );

    // Handle streaming vs non-streaming
    if request.stream {
        let sse_stream = create_gemini_streaming_response(
            gemini_service.clone(),
            &gemini_model,
            gemini_request,
            request_id,
            &request.model,
        ).await?;
        return Ok(MessageApiResponse::Stream(sse_stream));
    }

    // Non-streaming response
    let gemini_response = gemini_service
        .generate_content(&gemini_model, &gemini_request)
        .await
        .map_err(|e| {
            tracing::error!(error = %e, "Gemini API call failed");
            ApiError::internal_error(format!("Gemini API error: {}", e))
        })?;

    // Convert Gemini response to Anthropic format
    let response_converter = GeminiToAnthropicConverter::new();
    let response = response_converter
        .convert_response(&gemini_response, &request.model)
        .map_err(|e| ApiError::internal_error(format!("Response conversion error: {}", e)))?;

    let duration_ms = start_time.elapsed().as_millis();

    // Extract cache token info
    let cache_read_tokens = response.usage.cache_read_input_tokens.unwrap_or(0);
    let cache_write_tokens = response.usage.cache_creation_input_tokens.unwrap_or(0);

    // Record Prometheus metrics
    crate::middleware::metrics::record_cache_metrics(
        &response.model,
        cache_read_tokens as i64,
        cache_write_tokens as i64,
    );
    crate::middleware::metrics::record_token_metrics(
        user_id,
        &response.model,
        response.usage.input_tokens as i64,
        response.usage.output_tokens as i64,
        cache_read_tokens as i64,
        cache_write_tokens as i64,
    );
    if tools_used {
        crate::middleware::metrics::record_tool_usage(&response.model);
    }

    tracing::info!(
        request_id = %request_id,
        user_id = %user_id,
        api_key = %api_key,
        model = %response.model,
        gemini_model = %gemini_model,
        input_tokens = response.usage.input_tokens,
        output_tokens = response.usage.output_tokens,
        cache_read_tokens = cache_read_tokens,
        cache_write_tokens = cache_write_tokens,
        tools_used = tools_used,
        stop_reason = ?response.stop_reason,
        duration_ms = duration_ms,
        "Gemini request completed successfully"
    );

    Ok(MessageApiResponse::Json(Json(response)))
}

// ============================================================================
// Request Building
// ============================================================================

/// Build a Converse request from Anthropic MessageRequest
///
/// Returns the ConverseRequest and a ToolNameMapper for restoring long tool names in responses.
fn build_converse_request(
    state: &AppState,
    request: &MessageRequest,
) -> Result<(ConverseRequest, ToolNameMapper), ApiError> {
    let model_id = state.bedrock.get_bedrock_model_id(&request.model);

    // Convert messages
    let messages = convert_messages_to_sdk(&request.messages)?;

    // Build inference config
    let mut inference_config = InferenceConfiguration::builder()
        .max_tokens(request.max_tokens);

    if let Some(temp) = request.temperature {
        inference_config = inference_config.temperature(temp);
    }
    if let Some(top_p) = request.top_p {
        inference_config = inference_config.top_p(top_p);
    }
    if let Some(ref stop_seqs) = request.stop_sequences {
        inference_config = inference_config.set_stop_sequences(Some(stop_seqs.clone()));
    }

    let mut converse_req = ConverseRequest::new(model_id)
        .with_messages(messages)
        .with_inference_config(inference_config.build());

    // Convert system prompt (skip when no non-empty blocks remain)
    if let Some(ref system) = request.system {
        let system_blocks = convert_system_to_sdk(system);
        if !system_blocks.is_empty() {
            converse_req = converse_req.with_system(system_blocks);
        }
    }

    // Convert tools with name mapping for long names
    let mut tool_name_mapper = ToolNameMapper::new();
    if let Some(ref tools) = request.tools {
        if !tools.is_empty() {
            let tool_config = convert_tools_to_sdk(tools, &mut tool_name_mapper)?;
            converse_req = converse_req.with_tool_config(tool_config);
        }
    }

    // Handle extended thinking via additional fields
    if let Some(ref thinking) = request.thinking {
        let mut thinking_map = std::collections::HashMap::new();
        thinking_map.insert("type".to_string(), aws_smithy_types::Document::String(thinking.thinking_type.clone()));
        if let Some(budget) = thinking.budget_tokens {
            thinking_map.insert("budget_tokens".to_string(), aws_smithy_types::Document::Number(
                aws_smithy_types::Number::PosInt(budget as u64)
            ));
        }

        let additional = aws_smithy_types::Document::Object(std::collections::HashMap::from([
            ("thinking".to_string(), aws_smithy_types::Document::Object(thinking_map)),
        ]));
        converse_req = converse_req.with_additional_fields(additional);
    }

    Ok((converse_req, tool_name_mapper))
}

/// Normalize a request by hoisting any `system`-role messages out of the
/// `messages` array into the top-level `system` field.
///
/// The Anthropic API requires system prompts in the top-level `system` field,
/// but some clients (e.g. tools bridging from OpenAI-style chat formats) place a
/// `{"role":"system",...}` entry inside `messages`. Bedrock's Converse API only
/// accepts `user`/`assistant` roles, so we lift those entries up front instead of
/// rejecting the request. System messages are prepended (in order) to any existing
/// system content so they keep their leading position in the prompt.
fn normalize_system_messages(request: &mut MessageRequest) {
    if !request.messages.iter().any(|m| m.role == "system") {
        return;
    }

    let mut hoisted: Vec<SystemMessage> = Vec::new();
    let mut kept: Vec<Message> = Vec::with_capacity(request.messages.len());

    for msg in request.messages.drain(..) {
        if msg.role == "system" {
            // Flatten the message content into text system blocks.
            for block in msg.content.into_blocks() {
                if let ContentBlock::Text { text, .. } = block {
                    if !text.trim().is_empty() {
                        hoisted.push(SystemMessage::new(text));
                    }
                }
            }
        } else {
            kept.push(msg);
        }
    }
    request.messages = kept;

    if hoisted.is_empty() {
        return;
    }

    // Merge hoisted system blocks ahead of any existing system content.
    let mut blocks: Vec<SystemMessage> = hoisted;
    match request.system.take() {
        Some(SystemContent::Text(text)) => {
            if !text.trim().is_empty() {
                blocks.push(SystemMessage::new(text));
            }
        }
        Some(SystemContent::Messages(existing)) => blocks.extend(existing),
        None => {}
    }
    request.system = Some(SystemContent::Messages(blocks));
}

/// Convert Anthropic messages to SDK messages
fn convert_messages_to_sdk(messages: &[Message]) -> Result<Vec<SdkMessage>, ApiError> {
    let mut sdk_messages = Vec::new();

    for msg in messages {
        let role = match msg.role.as_str() {
            "user" => ConversationRole::User,
            "assistant" => ConversationRole::Assistant,
            _ => {
                return Err(ApiError::bad_request(format!(
                    "Invalid role: {}",
                    msg.role
                )));
            }
        };

        let content_blocks = convert_content_to_sdk(&msg.content)?;

        // Bedrock Converse rejects messages with no content blocks. A message can
        // become empty after dropping blank text blocks (e.g. an assistant turn
        // that carried only an empty text block); skip it entirely.
        if content_blocks.is_empty() {
            continue;
        }

        let sdk_msg = SdkMessage::builder()
            .role(role)
            .set_content(Some(content_blocks))
            .build()
            .map_err(|e| ApiError::bad_request(format!("Failed to build message: {}", e)))?;

        sdk_messages.push(sdk_msg);
    }

    Ok(sdk_messages)
}

/// Convert Anthropic content to SDK content blocks
fn convert_content_to_sdk(content: &MessageContent) -> Result<Vec<SdkContentBlock>, ApiError> {
    match content {
        MessageContent::Text(text) if text.trim().is_empty() => Ok(Vec::new()),
        MessageContent::Text(text) => Ok(vec![SdkContentBlock::Text(text.clone())]),
        MessageContent::Blocks(blocks) => {
            let mut sdk_blocks = Vec::new();
            for block in blocks {
                if let Some(sdk_block) = convert_content_block_to_sdk(block)? {
                    sdk_blocks.push(sdk_block);
                }
            }
            Ok(sdk_blocks)
        }
    }
}

/// Convert a single content block to SDK format
fn convert_content_block_to_sdk(block: &ContentBlock) -> Result<Option<SdkContentBlock>, ApiError> {
    match block {
        // Bedrock Converse rejects empty/whitespace-only text blocks
        // ("text content blocks must be non-empty"). Skip them — some clients
        // (e.g. Claude Code) emit empty text blocks alongside tool_use content.
        ContentBlock::Text { text, .. } if text.trim().is_empty() => Ok(None),
        ContentBlock::Text { text, .. } => Ok(Some(SdkContentBlock::Text(text.clone()))),

        ContentBlock::Image { source, .. } => {
            use aws_sdk_bedrockruntime::types::{ImageBlock, ImageFormat, ImageSource};
            use base64::{engine::general_purpose::STANDARD as BASE64, Engine};

            let bytes = BASE64
                .decode(&source.data)
                .map_err(|e| ApiError::bad_request(format!("Invalid base64: {}", e)))?;

            let format = match source.media_type.as_str() {
                "image/png" => ImageFormat::Png,
                "image/jpeg" => ImageFormat::Jpeg,
                "image/gif" => ImageFormat::Gif,
                "image/webp" => ImageFormat::Webp,
                _ => ImageFormat::Png,
            };

            let image = ImageBlock::builder()
                .format(format)
                .source(ImageSource::Bytes(aws_sdk_bedrockruntime::primitives::Blob::new(bytes)))
                .build()
                .map_err(|e| ApiError::bad_request(format!("Failed to build image: {}", e)))?;

            Ok(Some(SdkContentBlock::Image(image)))
        }

        ContentBlock::ToolUse { id, name, input, .. } => {
            let tool_use = ToolUseBlock::builder()
                .tool_use_id(id)
                .name(name)
                .input(json_to_document(input))
                .build()
                .map_err(|e| ApiError::bad_request(format!("Failed to build tool use: {}", e)))?;

            Ok(Some(SdkContentBlock::ToolUse(tool_use)))
        }

        ContentBlock::ToolResult {
            tool_use_id,
            content,
            is_error,
            ..
        } => {
            use aws_sdk_bedrockruntime::types::ToolResultBlock;

            let result_content = match content {
                ToolResultValue::Text(text) => vec![ToolResultContentBlock::Text(text.clone())],
                ToolResultValue::Blocks(blocks) => {
                    let mut result_blocks = Vec::new();
                    for b in blocks {
                        if let ContentBlock::Text { text, .. } = b {
                            result_blocks.push(ToolResultContentBlock::Text(text.clone()));
                        }
                    }
                    result_blocks
                }
            };

            let status = if is_error.unwrap_or(false) {
                ToolResultStatus::Error
            } else {
                ToolResultStatus::Success
            };

            let tool_result = ToolResultBlock::builder()
                .tool_use_id(tool_use_id)
                .set_content(Some(result_content))
                .status(status)
                .build()
                .map_err(|e| ApiError::bad_request(format!("Failed to build tool result: {}", e)))?;

            Ok(Some(SdkContentBlock::ToolResult(tool_result)))
        }

        ContentBlock::Document { source, .. } => {
            use aws_sdk_bedrockruntime::types::{DocumentBlock, DocumentFormat, DocumentSource};
            use base64::{engine::general_purpose::STANDARD as BASE64, Engine};

            let bytes = BASE64
                .decode(&source.data)
                .map_err(|e| ApiError::bad_request(format!("Invalid base64: {}", e)))?;

            let format = match source.media_type.as_str() {
                "application/pdf" => DocumentFormat::Pdf,
                "text/plain" => DocumentFormat::Txt,
                "text/html" => DocumentFormat::Html,
                "text/csv" => DocumentFormat::Csv,
                _ => DocumentFormat::Pdf,
            };

            let doc = DocumentBlock::builder()
                .format(format)
                .name("document")
                .source(DocumentSource::Bytes(aws_sdk_bedrockruntime::primitives::Blob::new(bytes)))
                .build()
                .map_err(|e| ApiError::bad_request(format!("Failed to build document: {}", e)))?;

            Ok(Some(SdkContentBlock::Document(doc)))
        }

        // Skip thinking blocks
        ContentBlock::Thinking { .. } | ContentBlock::RedactedThinking { .. } => Ok(None),

        // Skip server tool blocks
        ContentBlock::ServerToolUse { .. } | ContentBlock::ServerToolResult { .. } => Ok(None),
    }
}

/// Convert system content to SDK format.
///
/// Bedrock rejects empty system text blocks (`Member must have length greater
/// than or equal to 1`), and newer models (e.g. Claude Opus 4.8) enforce this
/// strictly. Clients like Claude Code routinely send a multi-block system array
/// where one block is empty, so we drop blocks whose text is empty/whitespace.
fn convert_system_to_sdk(system: &SystemContent) -> Vec<SystemContentBlock> {
    match system {
        SystemContent::Text(text) => {
            if text.trim().is_empty() {
                Vec::new()
            } else {
                vec![SystemContentBlock::Text(text.clone())]
            }
        }
        SystemContent::Messages(messages) => messages
            .iter()
            .filter(|m| !m.text.trim().is_empty())
            .map(|m| SystemContentBlock::Text(m.text.clone()))
            .collect(),
    }
}

/// Convert tools to SDK ToolConfiguration
fn convert_tools_to_sdk(
    tools: &[serde_json::Value],
    tool_name_mapper: &mut ToolNameMapper,
) -> Result<ToolConfiguration, ApiError> {
    let mut sdk_tools = Vec::new();

    for tool in tools {
        // Skip code execution tools
        if tool.get("type").and_then(|v| v.as_str()) == Some("code_execution_20250825") {
            continue;
        }

        let original_name = tool
            .get("name")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ApiError::bad_request("Tool missing name"))?;

        // Use the mapper to get a short name if needed (Bedrock has 64 char limit)
        let name = tool_name_mapper.get_or_create_short_name(original_name);

        let description = tool
            .get("description")
            .and_then(|v| v.as_str())
            .unwrap_or("");

        let input_schema = tool
            .get("input_schema")
            .cloned()
            .unwrap_or(serde_json::json!({"type": "object", "properties": {}}));

        let tool_spec = ToolSpecification::builder()
            .name(&name)
            .description(description)
            .input_schema(SdkToolInputSchema::Json(json_to_document(&input_schema)))
            .build()
            .map_err(|e| ApiError::bad_request(format!("Failed to build tool spec: {}", e)))?;

        sdk_tools.push(SdkTool::ToolSpec(tool_spec));
    }

    if tool_name_mapper.has_mappings() {
        tracing::info!(
            mapping_count = tool_name_mapper.mapping_count(),
            "Tool names were shortened due to Bedrock's 64 character limit"
        );
    }

    Ok(ToolConfiguration::builder()
        .set_tools(Some(sdk_tools))
        .build()
        .map_err(|e| ApiError::bad_request(format!("Failed to build tool config: {}", e)))?)
}

/// Convert serde_json::Value to aws_smithy_types::Document
fn json_to_document(value: &serde_json::Value) -> aws_smithy_types::Document {
    match value {
        serde_json::Value::Null => aws_smithy_types::Document::Null,
        serde_json::Value::Bool(b) => aws_smithy_types::Document::Bool(*b),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                if i >= 0 {
                    aws_smithy_types::Document::Number(aws_smithy_types::Number::PosInt(i as u64))
                } else {
                    aws_smithy_types::Document::Number(aws_smithy_types::Number::NegInt(i))
                }
            } else if let Some(f) = n.as_f64() {
                aws_smithy_types::Document::Number(aws_smithy_types::Number::Float(f))
            } else {
                aws_smithy_types::Document::Null
            }
        }
        serde_json::Value::String(s) => aws_smithy_types::Document::String(s.clone()),
        serde_json::Value::Array(arr) => {
            aws_smithy_types::Document::Array(arr.iter().map(json_to_document).collect())
        }
        serde_json::Value::Object(obj) => {
            let map: std::collections::HashMap<String, aws_smithy_types::Document> = obj
                .iter()
                .map(|(k, v)| (k.clone(), json_to_document(v)))
                .collect();
            aws_smithy_types::Document::Object(map)
        }
    }
}

// ============================================================================
// Response Conversion
// ============================================================================

/// Convert Converse response to Anthropic MessageResponse
fn convert_converse_response(
    output: aws_sdk_bedrockruntime::operation::converse::ConverseOutput,
    original_model: &str,
    tool_name_mapper: &ToolNameMapper,
) -> Result<MessageResponse, ApiError> {
    let message_id = format!("msg_{}", Uuid::new_v4().to_string().replace("-", ""));

    // Convert content blocks
    let mut content = Vec::new();
    if let Some(output_content) = output.output() {
        if let aws_sdk_bedrockruntime::types::ConverseOutput::Message(msg) = output_content {
            for block in msg.content() {
                if let Some(converted) = convert_sdk_content_to_anthropic(block, tool_name_mapper) {
                    content.push(converted);
                }
            }
        }
    }

    // Convert stop reason (stop_reason() returns &StopReason directly)
    let stop_reason = Some(match output.stop_reason() {
        aws_sdk_bedrockruntime::types::StopReason::EndTurn => StopReason::EndTurn,
        aws_sdk_bedrockruntime::types::StopReason::MaxTokens => StopReason::MaxTokens,
        aws_sdk_bedrockruntime::types::StopReason::StopSequence => StopReason::StopSequence,
        aws_sdk_bedrockruntime::types::StopReason::ToolUse => StopReason::ToolUse,
        aws_sdk_bedrockruntime::types::StopReason::ContentFiltered => StopReason::EndTurn,
        aws_sdk_bedrockruntime::types::StopReason::GuardrailIntervened => StopReason::EndTurn,
        _ => StopReason::EndTurn,
    });

    // Get usage
    let usage = output.usage().map(|u| Usage {
        input_tokens: u.input_tokens(),
        output_tokens: u.output_tokens(),
        cache_creation_input_tokens: None,
        cache_read_input_tokens: None,
    }).unwrap_or(Usage {
        input_tokens: 0,
        output_tokens: 0,
        cache_creation_input_tokens: None,
        cache_read_input_tokens: None,
    });

    Ok(MessageResponse {
        id: message_id,
        response_type: "message".to_string(),
        role: "assistant".to_string(),
        content,
        model: original_model.to_string(),
        stop_reason,
        stop_sequence: None,
        usage,
    })
}

/// Convert SDK content block to Anthropic ContentBlock
fn convert_sdk_content_to_anthropic(
    block: &SdkContentBlock,
    tool_name_mapper: &ToolNameMapper,
) -> Option<ContentBlock> {
    match block {
        SdkContentBlock::Text(text) => Some(ContentBlock::Text {
            text: text.clone(),
            cache_control: None,
        }),
        SdkContentBlock::ToolUse(tool_use) => {
            // Restore original tool name if it was shortened
            let name = tool_name_mapper.restore_original_name(tool_use.name());
            Some(ContentBlock::ToolUse {
                id: tool_use.tool_use_id().to_string(),
                name,
                input: document_to_json(tool_use.input()),
                caller: None,
            })
        }
        _ => None,
    }
}

/// Convert aws_smithy_types::Document to serde_json::Value
fn document_to_json(doc: &aws_smithy_types::Document) -> serde_json::Value {
    match doc {
        aws_smithy_types::Document::Null => serde_json::Value::Null,
        aws_smithy_types::Document::Bool(b) => serde_json::Value::Bool(*b),
        aws_smithy_types::Document::Number(n) => match n {
            aws_smithy_types::Number::PosInt(i) => serde_json::json!(*i),
            aws_smithy_types::Number::NegInt(i) => serde_json::json!(*i),
            aws_smithy_types::Number::Float(f) => serde_json::json!(*f),
        },
        aws_smithy_types::Document::String(s) => serde_json::Value::String(s.clone()),
        aws_smithy_types::Document::Array(arr) => {
            serde_json::Value::Array(arr.iter().map(document_to_json).collect())
        }
        aws_smithy_types::Document::Object(obj) => {
            let map: serde_json::Map<String, serde_json::Value> = obj
                .iter()
                .map(|(k, v)| (k.clone(), document_to_json(v)))
                .collect();
            serde_json::Value::Object(map)
        }
    }
}

// ============================================================================
// Streaming Response Handler
// ============================================================================

/// Create a streaming response using SSE with ConverseStream API
async fn create_streaming_response(
    state: &AppState,
    request: ConverseRequest,
    request_id: &str,
    original_model: &str,
    bedrock_model: &str,
    tool_name_mapper: ToolNameMapper,
) -> Result<Sse<std::pin::Pin<Box<dyn Stream<Item = Result<Event, Infallible>> + Send>>>, ApiError>
{
    // Get streaming response from Bedrock
    let mut stream_response = state
        .bedrock
        .converse_stream(request)
        .await
        .map_err(|e| {
            tracing::error!(error = %e, "Bedrock ConverseStream API call failed");
            ApiError::from_bedrock_error(&e)
        })?;

    let model_id = original_model.to_string();
    let bedrock_model_id = bedrock_model.to_string();
    let req_id = request_id.to_string();
    // Clone mapper for use in the async stream
    let mapper = tool_name_mapper;

    // Create the SSE stream
    let stream = async_stream::stream! {
        let message_id = format!("msg_{}", Uuid::new_v4().to_string().replace("-", ""));
        let mut total_input_tokens: i32 = 0;
        let mut total_output_tokens: i32 = 0;
        let mut stop_reason = "end_turn".to_string();
        // Track which content block indices have had content_block_start emitted
        let mut started_blocks: std::collections::HashSet<i32> = std::collections::HashSet::new();

        tracing::debug!(request_id = %req_id, "Starting SSE stream");

        // Emit message_start event first
        let message_start_data = serde_json::json!({
            "type": "message_start",
            "message": {
                "id": message_id,
                "type": "message",
                "role": "assistant",
                "content": [],
                "model": model_id,
                "stop_reason": null,
                "stop_sequence": null,
                "usage": {
                    "input_tokens": 0,
                    "output_tokens": 0
                }
            }
        });
        yield Ok(Event::default().event("message_start").data(message_start_data.to_string()));

        // Process Bedrock ConverseStream events
        loop {
            match stream_response.recv().await {
                Ok(Some(event)) => {
                    match event {
                        ConverseStreamOutput::MessageStart(start_event) => {
                            // Capture role info if needed
                            tracing::debug!(request_id = %req_id, role = ?start_event.role(), "Message start");
                        }

                        ConverseStreamOutput::ContentBlockStart(block_start) => {
                            let index = block_start.content_block_index();

                            // Determine content block type
                            let content_block = if let Some(start) = block_start.start() {
                                match start {
                                    aws_sdk_bedrockruntime::types::ContentBlockStart::ToolUse(tool_start) => {
                                        // Restore original tool name if it was shortened
                                        let original_name = mapper.restore_original_name(tool_start.name());
                                        serde_json::json!({
                                            "type": "tool_use",
                                            "id": tool_start.tool_use_id(),
                                            "name": original_name,
                                            "input": {}
                                        })
                                    }
                                    _ => serde_json::json!({"type": "text", "text": ""})
                                }
                            } else {
                                serde_json::json!({"type": "text", "text": ""})
                            };

                            let data = serde_json::json!({
                                "type": "content_block_start",
                                "index": index,
                                "content_block": content_block
                            });
                            started_blocks.insert(index);
                            yield Ok(Event::default().event("content_block_start").data(data.to_string()));
                        }

                        ConverseStreamOutput::ContentBlockDelta(block_delta) => {
                            let index = block_delta.content_block_index();

                            // Ensure content_block_start was emitted for this index
                            // (some Bedrock versions may skip ContentBlockStart for text)
                            if !started_blocks.contains(&index) {
                                started_blocks.insert(index);
                                let start_data = serde_json::json!({
                                    "type": "content_block_start",
                                    "index": index,
                                    "content_block": {"type": "text", "text": ""}
                                });
                                yield Ok(Event::default().event("content_block_start").data(start_data.to_string()));
                            }

                            if let Some(delta) = block_delta.delta() {
                                let delta_json = match delta {
                                    aws_sdk_bedrockruntime::types::ContentBlockDelta::Text(text) => {
                                        serde_json::json!({"type": "text_delta", "text": text})
                                    }
                                    aws_sdk_bedrockruntime::types::ContentBlockDelta::ToolUse(tool_delta) => {
                                        serde_json::json!({
                                            "type": "input_json_delta",
                                            "partial_json": tool_delta.input()
                                        })
                                    }
                                    _ => continue,
                                };

                                let data = serde_json::json!({
                                    "type": "content_block_delta",
                                    "index": index,
                                    "delta": delta_json
                                });
                                yield Ok(Event::default().event("content_block_delta").data(data.to_string()));
                            }
                        }

                        ConverseStreamOutput::ContentBlockStop(block_stop) => {
                            let index = block_stop.content_block_index();
                            let data = serde_json::json!({
                                "type": "content_block_stop",
                                "index": index
                            });
                            yield Ok(Event::default().event("content_block_stop").data(data.to_string()));
                        }

                        ConverseStreamOutput::MessageStop(stop_event) => {
                            // stop_reason() returns &StopReason directly (not an Option)
                            stop_reason = match stop_event.stop_reason() {
                                aws_sdk_bedrockruntime::types::StopReason::EndTurn => "end_turn".to_string(),
                                aws_sdk_bedrockruntime::types::StopReason::MaxTokens => "max_tokens".to_string(),
                                aws_sdk_bedrockruntime::types::StopReason::StopSequence => "stop_sequence".to_string(),
                                aws_sdk_bedrockruntime::types::StopReason::ToolUse => "tool_use".to_string(),
                                _ => "end_turn".to_string(),
                            };
                        }

                        ConverseStreamOutput::Metadata(metadata_event) => {
                            if let Some(usage) = metadata_event.usage() {
                                total_input_tokens = usage.input_tokens();
                                total_output_tokens = usage.output_tokens();
                            }
                        }

                        _ => {
                            tracing::debug!(request_id = %req_id, "Unknown stream event");
                        }
                    }
                }
                Ok(None) => {
                    // Stream ended
                    tracing::debug!(request_id = %req_id, "Stream ended");
                    break;
                }
                Err(e) => {
                    tracing::error!(request_id = %req_id, error = %e, "Stream error");
                    let error_data = serde_json::json!({
                        "type": "error",
                        "error": {
                            "type": "api_error",
                            "message": e.to_string()
                        }
                    });
                    yield Ok(Event::default()
                        .event("error")
                        .data(error_data.to_string()));
                    break;
                }
            }
        }

        // Emit message_delta with final usage
        let message_delta_data = serde_json::json!({
            "type": "message_delta",
            "delta": {
                "stop_reason": stop_reason,
                "stop_sequence": null
            },
            "usage": {
                "output_tokens": total_output_tokens
            }
        });
        yield Ok(Event::default().event("message_delta").data(message_delta_data.to_string()));

        // Emit message_stop event
        let message_stop_data = serde_json::json!({
            "type": "message_stop"
        });
        yield Ok(Event::default().event("message_stop").data(message_stop_data.to_string()));

        tracing::info!(
            request_id = %req_id,
            model = %model_id,
            bedrock_model = %bedrock_model_id,
            input_tokens = total_input_tokens,
            output_tokens = total_output_tokens,
            stop_reason = %stop_reason,
            "Streaming response completed"
        );
    };

    Ok(Sse::new(Box::pin(stream)))
}

/// Create a streaming response using SSE with Gemini API
async fn create_gemini_streaming_response(
    gemini_service: std::sync::Arc<crate::services::GeminiService>,
    gemini_model: &str,
    gemini_request: crate::schemas::gemini::GeminiRequest,
    request_id: &str,
    original_model: &str,
) -> Result<Sse<std::pin::Pin<Box<dyn Stream<Item = Result<Event, Infallible>> + Send>>>, ApiError>
{
    let (mut stream_response, credential_name) = gemini_service
        .generate_content_stream(gemini_model, &gemini_request)
        .await
        .map_err(|e| {
            tracing::error!(error = %e, "Gemini stream API call failed");
            ApiError::internal_error(format!("Gemini API error: {}", e))
        })?;

    let model_id = original_model.to_string();
    let gemini_model_id = gemini_model.to_string();
    let req_id = request_id.to_string();
    let converter = GeminiToAnthropicConverter::new();
    let gemini_service_clone = gemini_service.clone();
    let cred_name = credential_name.clone();

    let stream = async_stream::stream! {
        let message_id = format!("msg_{}", Uuid::new_v4().to_string().replace("-", ""));
        let mut total_input_tokens: i32 = 0;
        let mut total_output_tokens: i32 = 0;
        let mut stop_reason = "end_turn".to_string();
        let mut content_block_started = false;
        let mut stream_error = false;

        tracing::debug!(request_id = %req_id, "Starting Gemini SSE stream");

        // Emit message_start event
        let message_start_data = serde_json::json!({
            "type": "message_start",
            "message": {
                "id": message_id,
                "type": "message",
                "role": "assistant",
                "content": [],
                "model": model_id,
                "stop_reason": null,
                "stop_sequence": null,
                "usage": {
                    "input_tokens": 0,
                    "output_tokens": 0
                }
            }
        });
        yield Ok(Event::default().event("message_start").data(message_start_data.to_string()));

        // Process Gemini stream events
        loop {
            match stream_response.recv().await {
                Ok(Some(chunk)) => {
                    // Convert chunk using the converter
                    match converter.convert_stream_chunk(&chunk) {
                        Ok((text_delta, finish_reason_opt)) => {
                            // Emit content block start if this is the first text
                            if text_delta.is_some() && !content_block_started {
                                content_block_started = true;
                                let start_data = serde_json::json!({
                                    "type": "content_block_start",
                                    "index": 0,
                                    "content_block": {"type": "text", "text": ""}
                                });
                                yield Ok(Event::default().event("content_block_start").data(start_data.to_string()));
                            }

                            // Emit text delta
                            if let Some(text) = text_delta {
                                let delta_data = serde_json::json!({
                                    "type": "content_block_delta",
                                    "index": 0,
                                    "delta": {"type": "text_delta", "text": text}
                                });
                                yield Ok(Event::default().event("content_block_delta").data(delta_data.to_string()));
                            }

                            // Check for finish reason
                            if let Some(reason) = finish_reason_opt {
                                stop_reason = match reason {
                                    StopReason::EndTurn => "end_turn".to_string(),
                                    StopReason::MaxTokens => "max_tokens".to_string(),
                                    StopReason::StopSequence => "stop_sequence".to_string(),
                                    StopReason::ToolUse => "tool_use".to_string(),
                                };
                            }

                            // Update usage if available
                            if let Some(usage) = chunk.usage_metadata {
                                total_input_tokens = usage.prompt_token_count;
                                total_output_tokens = usage.candidates_token_count;
                            }
                        }
                        Err(e) => {
                            tracing::warn!(request_id = %req_id, error = %e, "Failed to convert stream chunk");
                        }
                    }
                }
                Ok(None) => {
                    // Stream ended
                    tracing::debug!(request_id = %req_id, "Gemini stream ended");
                    break;
                }
                Err(e) => {
                    stream_error = true;
                    tracing::error!(request_id = %req_id, error = %e, "Gemini stream error");
                    let error_data = serde_json::json!({
                        "type": "error",
                        "error": {
                            "type": "api_error",
                            "message": e.to_string()
                        }
                    });
                    yield Ok(Event::default()
                        .event("error")
                        .data(error_data.to_string()));
                    break;
                }
            }
        }

        // Emit content block stop if we started one
        if content_block_started {
            let stop_data = serde_json::json!({
                "type": "content_block_stop",
                "index": 0
            });
            yield Ok(Event::default().event("content_block_stop").data(stop_data.to_string()));
        }

        // Emit message_delta with final usage
        let message_delta_data = serde_json::json!({
            "type": "message_delta",
            "delta": {
                "stop_reason": stop_reason,
                "stop_sequence": null
            },
            "usage": {
                "output_tokens": total_output_tokens
            }
        });
        yield Ok(Event::default().event("message_delta").data(message_delta_data.to_string()));

        // Emit message_stop event
        let message_stop_data = serde_json::json!({
            "type": "message_stop"
        });
        yield Ok(Event::default().event("message_stop").data(message_stop_data.to_string()));

        // Record success or failure for the credential
        if stream_error {
            gemini_service_clone.record_failure(&cred_name);
        } else {
            gemini_service_clone.record_success(&cred_name);
        }

        tracing::info!(
            request_id = %req_id,
            model = %model_id,
            gemini_model = %gemini_model_id,
            credential = %cred_name,
            input_tokens = total_input_tokens,
            output_tokens = total_output_tokens,
            stop_reason = %stop_reason,
            stream_error = stream_error,
            "Gemini streaming response completed"
        );
    };

    Ok(Sse::new(Box::pin(stream)))
}

// ============================================================================
// Count Tokens Endpoint
// ============================================================================

/// Count tokens request
#[derive(Debug, Clone, Deserialize)]
pub struct CountTokensRequest {
    pub model: String,
    pub messages: Vec<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<serde_json::Value>>,
}

/// Count tokens response
#[derive(Debug, Clone, Serialize)]
pub struct CountTokensResponse {
    pub input_tokens: i32,
}

/// POST /v1/messages/count_tokens - Count tokens in a message
///
/// This endpoint estimates the number of tokens that would be used by a request.
/// Note: Bedrock doesn't provide a direct token counting API, so this returns an estimate.
pub async fn count_tokens(
    State(_state): State<AppState>,
    Json(request): Json<CountTokensRequest>,
) -> Result<Json<CountTokensResponse>, ApiError> {
    tracing::debug!(
        model = %request.model,
        message_count = request.messages.len(),
        "Counting tokens"
    );

    // Simple estimation: ~4 characters per token (rough estimate)
    let mut char_count = 0;

    for message in &request.messages {
        if let Some(content) = message.get("content") {
            char_count += content.to_string().len();
        }
    }

    if let Some(ref system) = request.system {
        char_count += system.to_string().len();
    }

    if let Some(ref tools) = request.tools {
        for tool in tools {
            char_count += tool.to_string().len();
        }
    }

    let estimated_tokens = (char_count / 4).max(1) as i32;

    Ok(Json(CountTokensResponse {
        input_tokens: estimated_tokens,
    }))
}

// ============================================================================
// Debug Utilities
// ============================================================================

/// Print request prompts to stdout for debugging
fn print_request_prompts(request_id: &str, request: &MessageRequest) {
    use std::io::Write;

    let mut stdout = std::io::stdout().lock();

    // Header
    writeln!(stdout, "\n{}", "=".repeat(80)).ok();
    writeln!(stdout, "REQUEST [{request_id}]").ok();
    writeln!(stdout, "{}", "=".repeat(80)).ok();
    writeln!(stdout, "Model: {}", request.model).ok();
    writeln!(stdout, "Max tokens: {}", request.max_tokens).ok();
    if let Some(temp) = request.temperature {
        writeln!(stdout, "Temperature: {temp}").ok();
    }
    writeln!(stdout, "Stream: {}", request.stream).ok();
    writeln!(stdout, "{}", "-".repeat(80)).ok();

    // System prompt
    if let Some(ref system) = request.system {
        writeln!(stdout, "SYSTEM:").ok();
        match system {
            SystemContent::Text(text) => {
                writeln!(stdout, "{text}").ok();
            }
            SystemContent::Messages(messages) => {
                for msg in messages {
                    writeln!(stdout, "{}", msg.text).ok();
                }
            }
        }
        writeln!(stdout, "{}", "-".repeat(80)).ok();
    }

    // Messages
    writeln!(stdout, "MESSAGES ({} total):", request.messages.len()).ok();
    for (i, msg) in request.messages.iter().enumerate() {
        let role_icon = match msg.role.as_str() {
            "user" => "U",
            "assistant" => "A",
            _ => "?",
        };
        writeln!(stdout, "\n[{i}] {role_icon} {}", msg.role.to_uppercase()).ok();

        match &msg.content {
            MessageContent::Text(text) => {
                let char_count = text.chars().count();
                let display_text = if char_count > 2000 {
                    format!("{}... [truncated, {} chars total]", truncate_str(text, 2000), char_count)
                } else {
                    text.clone()
                };
                writeln!(stdout, "{display_text}").ok();
            }
            MessageContent::Blocks(blocks) => {
                for content in blocks {
                    match content {
                        ContentBlock::Text { text, .. } => {
                            let display_text = if text.chars().count() > 2000 {
                                format!("{}... [truncated]", truncate_str(text, 2000))
                            } else {
                                text.clone()
                            };
                            writeln!(stdout, "{display_text}").ok();
                        }
                        ContentBlock::Image { source, .. } => {
                            writeln!(stdout, "[Image: {} bytes, type: {}]", source.data.len(), source.media_type).ok();
                        }
                        ContentBlock::ToolUse { id, name, input, .. } => {
                            writeln!(stdout, "[Tool Use: {name} (id: {id})]").ok();
                            if let Ok(json) = serde_json::to_string_pretty(&input) {
                                writeln!(stdout, "  Input: {json}").ok();
                            }
                        }
                        ContentBlock::ToolResult { tool_use_id, content, .. } => {
                            writeln!(stdout, "[Tool Result for: {tool_use_id}]").ok();
                            match content {
                                ToolResultValue::Text(text) => {
                                    let display = if text.chars().count() > 500 {
                                        format!("{}... [truncated]", truncate_str(text, 500))
                                    } else {
                                        text.clone()
                                    };
                                    writeln!(stdout, "  Result: {display}").ok();
                                }
                                ToolResultValue::Blocks(blocks) => {
                                    writeln!(stdout, "  Result: [{} blocks]", blocks.len()).ok();
                                }
                            }
                        }
                        _ => {
                            writeln!(stdout, "[Other content block]").ok();
                        }
                    }
                }
            }
        }
    }

    // Tools
    if let Some(ref tools) = request.tools {
        writeln!(stdout, "\n{}", "-".repeat(80)).ok();
        writeln!(stdout, "TOOLS ({} defined):", tools.len()).ok();
        for tool in tools {
            if let Some(name) = tool.get("name").and_then(|v| v.as_str()) {
                writeln!(stdout, "  - {name}").ok();
            }
        }
    }

    writeln!(stdout, "{}\n", "=".repeat(80)).ok();
    stdout.flush().ok();
}

// ============================================================================
// ProviderRouter-based handling (for OpenAI, DeepSeek, etc.)
// ============================================================================

/// Handle a message request via the unified ProviderRouter.
/// Converts Anthropic format → Unified → Provider → Unified → Anthropic format.
async fn handle_provider_routed_request(
    state: &AppState,
    request: &MessageRequest,
    request_id: &str,
    start_time: Instant,
    user_id: &str,
    tools_used: bool,
) -> Result<MessageApiResponse, ApiError> {
    let api_key = "truncated"; // Placeholder - actual key already logged at entry point
    let provider = state
        .provider_router
        .route(&request.model)
        .map_err(|e| ApiError::from_provider_error(&e))?;

    tracing::info!(
        request_id = %request_id,
        model = %request.model,
        provider = provider.name(),
        "Routing via ProviderRouter"
    );

    let unified_request = anthropic_request_to_unified(request);

    if request.stream {
        let stream_result = provider
            .chat_stream(unified_request)
            .await
            .map_err(|e| {
                tracing::error!(error = %e, provider = provider.name(), "Provider stream call failed");
                ApiError::from_provider_error(&e)
            })?;

        let model_id = request.model.clone();
        let msg_id = format!("msg_{}", Uuid::new_v4().to_string().replace("-", ""));
        let req_id = request_id.to_string();

        let sse_stream = async_stream::stream! {
            use futures::StreamExt;

            // Send message_start event
            let start_event = serde_json::json!({
                "type": "message_start",
                "message": {
                    "id": msg_id,
                    "type": "message",
                    "role": "assistant",
                    "content": [],
                    "model": model_id,
                    "stop_reason": null,
                    "stop_sequence": null,
                    "usage": {
                        "input_tokens": 0,
                        "output_tokens": 0
                    }
                }
            });
            let json = serde_json::to_string(&start_event).unwrap_or_default();
            yield Ok(Event::default().event("message_start").data(json));

            // Send content_block_start for first text block
            let block_start = serde_json::json!({
                "type": "content_block_start",
                "index": 0,
                "content_block": {
                    "type": "text",
                    "text": ""
                }
            });
            let json = serde_json::to_string(&block_start).unwrap_or_default();
            yield Ok(Event::default().event("content_block_start").data(json));

            let mut block_index: i32 = 0;

            futures::pin_mut!(stream_result);

            while let Some(event_result) = stream_result.next().await {
                match event_result {
                    Ok(event) => {
                        let sse_events = stream_event_to_anthropic_sse(
                            &event, &msg_id, &model_id, &mut block_index,
                        );
                        for (event_type, data) in sse_events {
                            let json = serde_json::to_string(&data).unwrap_or_default();
                            yield Ok(Event::default().event(event_type).data(json));
                        }
                    }
                    Err(e) => {
                        tracing::error!(request_id = %req_id, error = %e, "Provider stream error");
                        let error_event = serde_json::json!({
                            "type": "error",
                            "error": {
                                "type": "api_error",
                                "message": e.to_string()
                            }
                        });
                        let json = serde_json::to_string(&error_event).unwrap_or_default();
                        yield Ok(Event::default().event("error").data(json));
                        break;
                    }
                }
            }

            // Send content_block_stop
            let block_stop = serde_json::json!({
                "type": "content_block_stop",
                "index": block_index
            });
            let json = serde_json::to_string(&block_stop).unwrap_or_default();
            yield Ok(Event::default().event("content_block_stop").data(json));

            // Send message_stop
            let stop_event = serde_json::json!({"type": "message_stop"});
            let json = serde_json::to_string(&stop_event).unwrap_or_default();
            yield Ok(Event::default().event("message_stop").data(json));
        };

        return Ok(MessageApiResponse::Stream(Sse::new(Box::pin(sse_stream))));
    }

    // Non-streaming
    let unified_response = provider.chat(unified_request).await.map_err(|e| {
        tracing::error!(error = %e, provider = provider.name(), "Provider chat call failed");
        ApiError::from_provider_error(&e)
    })?;

    let response = unified_response_to_anthropic(unified_response, &request.model);

    let duration_ms = start_time.elapsed().as_millis();

    // Extract cache token info
    let cache_read_tokens = response.usage.cache_read_input_tokens.unwrap_or(0);
    let cache_write_tokens = response.usage.cache_creation_input_tokens.unwrap_or(0);

    // Record Prometheus metrics
    crate::middleware::metrics::record_cache_metrics(
        &response.model,
        cache_read_tokens as i64,
        cache_write_tokens as i64,
    );
    crate::middleware::metrics::record_token_metrics(
        user_id,
        &response.model,
        response.usage.input_tokens as i64,
        response.usage.output_tokens as i64,
        cache_read_tokens as i64,
        cache_write_tokens as i64,
    );
    if tools_used {
        crate::middleware::metrics::record_tool_usage(&response.model);
    }

    tracing::info!(
        request_id = %request_id,
        user_id = %user_id,
        api_key = %api_key,
        model = %response.model,
        provider = provider.name(),
        input_tokens = response.usage.input_tokens,
        output_tokens = response.usage.output_tokens,
        cache_read_tokens = cache_read_tokens,
        cache_write_tokens = cache_write_tokens,
        tools_used = tools_used,
        duration_ms = duration_ms,
        "Message via ProviderRouter completed"
    );

    Ok(MessageApiResponse::Json(Json(response)))
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    fn user_msg(text: &str) -> Message {
        Message { role: "user".to_string(), content: MessageContent::Text(text.to_string()) }
    }

    #[test]
    fn test_normalize_hoists_system_role_message() {
        let mut req = MessageRequest::new(
            "m",
            vec![
                Message { role: "system".to_string(), content: MessageContent::Text("You are helpful.".to_string()) },
                user_msg("hi"),
            ],
            64,
        );
        normalize_system_messages(&mut req);
        // The system-role message is removed from `messages`...
        assert_eq!(req.messages.len(), 1);
        assert_eq!(req.messages[0].role, "user");
        // ...and lifted into the top-level `system` field.
        match req.system {
            Some(SystemContent::Messages(blocks)) => {
                assert_eq!(blocks.len(), 1);
                assert_eq!(blocks[0].text, "You are helpful.");
            }
            other => panic!("expected hoisted system messages, got {other:?}"),
        }
    }

    #[test]
    fn test_normalize_prepends_before_existing_system() {
        let mut req = MessageRequest::new(
            "m",
            vec![
                Message { role: "system".to_string(), content: MessageContent::Text("Inline sys.".to_string()) },
                user_msg("hi"),
            ],
            64,
        );
        req.system = Some(SystemContent::Text("Top-level sys.".to_string()));
        normalize_system_messages(&mut req);
        match req.system {
            Some(SystemContent::Messages(blocks)) => {
                assert_eq!(blocks.len(), 2);
                assert_eq!(blocks[0].text, "Inline sys."); // hoisted goes first
                assert_eq!(blocks[1].text, "Top-level sys.");
            }
            other => panic!("expected merged system messages, got {other:?}"),
        }
    }

    #[test]
    fn test_normalize_noop_without_system_role() {
        let mut req = MessageRequest::new("m", vec![user_msg("hi")], 64);
        normalize_system_messages(&mut req);
        assert_eq!(req.messages.len(), 1);
        assert!(req.system.is_none());
    }

    #[test]
    fn test_empty_text_block_is_skipped() {
        // A single empty text block produces no SDK content blocks.
        let content = MessageContent::Blocks(vec![ContentBlock::Text {
            text: "   ".to_string(),
            cache_control: None,
        }]);
        assert!(convert_content_to_sdk(&content).unwrap().is_empty());

        // Top-level empty text also yields nothing.
        assert!(convert_content_to_sdk(&MessageContent::Text("".to_string()))
            .unwrap()
            .is_empty());
    }

    #[test]
    fn test_empty_content_messages_are_dropped() {
        // An assistant turn with only an empty text block is dropped, so Bedrock
        // never sees a content-less message ("text content blocks must be non-empty").
        let msgs = vec![
            Message { role: "user".to_string(), content: MessageContent::Text("hi".to_string()) },
            Message {
                role: "assistant".to_string(),
                content: MessageContent::Blocks(vec![ContentBlock::Text {
                    text: "".to_string(),
                    cache_control: None,
                }]),
            },
            Message { role: "user".to_string(), content: MessageContent::Text("continue".to_string()) },
        ];
        let sdk = convert_messages_to_sdk(&msgs).unwrap();
        assert_eq!(sdk.len(), 2); // the empty assistant message is gone
    }

    #[test]
    fn test_api_error_status_codes() {
        assert_eq!(ApiError::bad_request("test").status, StatusCode::BAD_REQUEST);
        assert_eq!(ApiError::unauthorized("test").status, StatusCode::UNAUTHORIZED);
        assert_eq!(ApiError::rate_limited("test").status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(ApiError::internal_error("test").status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(ApiError::service_unavailable("test").status, StatusCode::SERVICE_UNAVAILABLE);
    }

    #[test]
    fn test_json_to_document() {
        let json = serde_json::json!({"key": "value", "num": 42});
        let doc = json_to_document(&json);

        if let aws_smithy_types::Document::Object(map) = doc {
            assert!(map.contains_key("key"));
            assert!(map.contains_key("num"));
        } else {
            panic!("Expected Document::Object");
        }
    }

    #[test]
    fn test_document_to_json() {
        let doc = aws_smithy_types::Document::Object(std::collections::HashMap::from([
            ("key".to_string(), aws_smithy_types::Document::String("value".to_string())),
        ]));
        let json = document_to_json(&doc);

        assert_eq!(json["key"], "value");
    }

    #[test]
    fn test_count_tokens_estimation() {
        let char_count = 400;
        let estimated_tokens = (char_count / 4).max(1);
        assert_eq!(estimated_tokens, 100);
    }

    #[test]
    fn test_convert_system_to_sdk_drops_empty_blocks() {
        use crate::schemas::anthropic::SystemMessage;

        // Empty plain-text system → no blocks (Bedrock rejects empty text)
        let empty = SystemContent::Text("   ".to_string());
        assert!(convert_system_to_sdk(&empty).is_empty());

        // Claude Code shape: one real block + one empty block → only the real one survives
        let mixed = SystemContent::Messages(vec![
            SystemMessage::new("You are Claude Code."),
            SystemMessage::new(""),
        ]);
        let result = convert_system_to_sdk(&mixed);
        assert_eq!(result.len(), 1);

        // Non-empty text is preserved
        let ok = SystemContent::Text("You are helpful.".to_string());
        assert_eq!(convert_system_to_sdk(&ok).len(), 1);
    }
}
