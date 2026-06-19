//! Usage statistics API endpoints
//!
//! This module provides endpoints for retrieving API usage statistics
//! for authenticated users.

use axum::{
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    Extension, Json,
};
use serde::Serialize;

use crate::middleware::auth::ApiKeyInfo;
use crate::server::state::AppState;

// ============================================================================
// Response Types
// ============================================================================

/// Response for GET /v1/usage/stats
#[derive(Debug, Clone, Serialize)]
pub struct UsageStatsResponse {
    /// Total number of requests made
    pub total_requests: u64,

    /// Number of successful requests
    pub successful_requests: u64,

    /// Total input tokens used
    pub total_input_tokens: i64,

    /// Total output tokens generated
    pub total_output_tokens: i64,

    /// Total tokens read from cache
    pub total_cached_tokens: i64,

    /// Total tokens written to cache
    pub total_cache_write_tokens: i64,
}

// ============================================================================
// Error Types
// ============================================================================

/// Usage API error
#[derive(Debug)]
pub enum UsageApiError {
    Unauthorized(String),
    InternalError(String),
}

impl IntoResponse for UsageApiError {
    fn into_response(self) -> Response {
        match self {
            UsageApiError::Unauthorized(msg) => {
                let error = serde_json::json!({
                    "error": {
                        "type": "authentication_error",
                        "message": msg
                    }
                });
                (StatusCode::UNAUTHORIZED, Json(error)).into_response()
            }
            UsageApiError::InternalError(msg) => {
                tracing::error!(error = %msg, "Usage stats internal error");
                let error = serde_json::json!({
                    "error": {
                        "type": "api_error",
                        "message": "An internal error occurred while retrieving usage statistics."
                    }
                });
                (StatusCode::INTERNAL_SERVER_ERROR, Json(error)).into_response()
            }
        }
    }
}

// ============================================================================
// Handler Implementation
// ============================================================================

/// GET /v1/usage/stats - Get usage statistics for authenticated user
///
/// Returns aggregated usage statistics for the authenticated API key:
/// - Total requests (successful and failed)
/// - Token usage (input, output, cached)
/// - Cache write tokens
///
/// Requires authentication via API key.
pub async fn get_usage_stats(
    State(state): State<AppState>,
    api_key_info: Option<Extension<ApiKeyInfo>>,
) -> Result<Json<UsageStatsResponse>, UsageApiError> {
    // Extract API key from extensions (set by auth middleware)
    let key_info = api_key_info
        .as_ref()
        .ok_or_else(|| UsageApiError::Unauthorized(
            "Missing API key. Include 'x-api-key' or 'Authorization: Bearer <key>' header.".to_string()
        ))?;

    tracing::debug!(
        user_id = %key_info.user_id,
        api_key = %key_info.api_key,
        "Retrieving usage statistics"
    );

    // Get usage stats from tracker
    // Note: We're getting all-time stats by passing None for since_timestamp
    let stats = state
        .usage_tracker
        .get_usage_stats(&key_info.api_key, None)
        .await
        .map_err(|e| UsageApiError::InternalError(e.to_string()))?;

    tracing::info!(
        user_id = %key_info.user_id,
        api_key = %key_info.api_key,
        total_requests = stats.total_requests,
        total_input_tokens = stats.total_input_tokens,
        total_output_tokens = stats.total_output_tokens,
        "Usage statistics retrieved"
    );

    Ok(Json(UsageStatsResponse {
        total_requests: stats.total_requests,
        successful_requests: stats.successful_requests,
        total_input_tokens: stats.total_input_tokens,
        total_output_tokens: stats.total_output_tokens,
        total_cached_tokens: stats.total_cached_tokens,
        total_cache_write_tokens: stats.total_cache_write_tokens,
    }))
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_usage_stats_response_serialization() {
        let response = UsageStatsResponse {
            total_requests: 100,
            successful_requests: 95,
            total_input_tokens: 50000,
            total_output_tokens: 25000,
            total_cached_tokens: 10000,
            total_cache_write_tokens: 5000,
        };

        let json = serde_json::to_string(&response).unwrap();
        assert!(json.contains("\"total_requests\":100"));
        assert!(json.contains("\"total_cached_tokens\":10000"));
    }
}
