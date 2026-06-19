//! Prometheus metrics middleware
//!
//! This module provides Prometheus metrics collection for observability:
//! - HTTP request counters and latency histograms
//! - Cache hits/misses counters
//! - Token usage counters (by user, model, token type)
//! - Tool usage counters
//! - `/metrics` scrape endpoint for Prometheus

use axum::{http::StatusCode, response::IntoResponse};
use prometheus::{
    Encoder, HistogramOpts, HistogramVec, IntCounterVec, Opts, Registry, TextEncoder,
};
use std::sync::LazyLock;

// ============================================================================
// Global Prometheus Registry
// ============================================================================

/// Single global Prometheus registry used by all metrics
pub static REGISTRY: LazyLock<Registry> = LazyLock::new(Registry::new);

// ============================================================================
// Prometheus Metrics
// ============================================================================

/// HTTP requests total (by method, path, status)
pub static HTTP_REQUESTS_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let opts = Opts::new("llm_http_requests_total", "Total HTTP requests");
    let counter = IntCounterVec::new(opts, &["method", "path", "status"]).unwrap();
    REGISTRY.register(Box::new(counter.clone())).unwrap();
    counter
});

/// HTTP request duration in seconds (by method, path)
pub static HTTP_REQUEST_DURATION: LazyLock<HistogramVec> = LazyLock::new(|| {
    let opts = HistogramOpts::new(
        "llm_http_request_duration_seconds",
        "HTTP request duration in seconds",
    )
    .buckets(vec![0.01, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0]);
    let histogram = HistogramVec::new(opts, &["method", "path"]).unwrap();
    REGISTRY.register(Box::new(histogram.clone())).unwrap();
    histogram
});

/// Provider upstream latency in seconds (by provider, model)
pub static PROVIDER_LATENCY: LazyLock<HistogramVec> = LazyLock::new(|| {
    let opts = HistogramOpts::new(
        "llm_provider_latency_seconds",
        "Upstream provider response latency in seconds",
    )
    .buckets(vec![0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0, 120.0]);
    let histogram = HistogramVec::new(opts, &["provider", "model"]).unwrap();
    REGISTRY.register(Box::new(histogram.clone())).unwrap();
    histogram
});

/// Cache hits counter (by model)
pub static CACHE_HITS: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let opts = Opts::new("llm_cache_hits_total", "Total number of cache hits");
    let counter = IntCounterVec::new(opts, &["model"]).unwrap();
    REGISTRY.register(Box::new(counter.clone())).unwrap();
    counter
});

/// Cache misses counter (by model)
pub static CACHE_MISSES: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let opts = Opts::new("llm_cache_misses_total", "Total number of cache misses");
    let counter = IntCounterVec::new(opts, &["model"]).unwrap();
    REGISTRY.register(Box::new(counter.clone())).unwrap();
    counter
});

/// Token usage counter (by user_id, model, token_type)
pub static TOKENS_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let opts = Opts::new("llm_tokens_total", "Total number of tokens processed");
    let counter = IntCounterVec::new(opts, &["user_id", "model", "token_type"]).unwrap();
    REGISTRY.register(Box::new(counter.clone())).unwrap();
    counter
});

/// Tool usage counter (by model)
pub static TOOL_USAGE: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let opts = Opts::new(
        "llm_tool_usage_total",
        "Total number of requests using tools",
    );
    let counter = IntCounterVec::new(opts, &["model"]).unwrap();
    REGISTRY.register(Box::new(counter.clone())).unwrap();
    counter
});

/// Error counter (by provider, error_type)
pub static ERRORS_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let opts = Opts::new("llm_errors_total", "Total errors by provider and type");
    let counter = IntCounterVec::new(opts, &["provider", "error_type"]).unwrap();
    REGISTRY.register(Box::new(counter.clone())).unwrap();
    counter
});

// ============================================================================
// Metrics Recording Functions
// ============================================================================

/// Record HTTP request metrics (call from logging middleware)
pub fn record_http_request(method: &str, path: &str, status: u16, duration_secs: f64) {
    HTTP_REQUESTS_TOTAL
        .with_label_values(&[method, path, &status.to_string()])
        .inc();
    HTTP_REQUEST_DURATION
        .with_label_values(&[method, path])
        .observe(duration_secs);
}

/// Record upstream provider latency
pub fn record_provider_latency(provider: &str, model: &str, duration_secs: f64) {
    PROVIDER_LATENCY
        .with_label_values(&[provider, model])
        .observe(duration_secs);
}

/// Record cache metrics based on token usage
pub fn record_cache_metrics(model: &str, cache_read_tokens: i64, _cache_write_tokens: i64) {
    if cache_read_tokens > 0 {
        CACHE_HITS.with_label_values(&[model]).inc();
    } else {
        CACHE_MISSES.with_label_values(&[model]).inc();
    }
}

/// Record token usage metrics
pub fn record_token_metrics(
    user_id: &str,
    model: &str,
    input_tokens: i64,
    output_tokens: i64,
    cache_read_tokens: i64,
    cache_write_tokens: i64,
) {
    if input_tokens > 0 {
        TOKENS_TOTAL
            .with_label_values(&[user_id, model, "input"])
            .inc_by(input_tokens as u64);
    }
    if output_tokens > 0 {
        TOKENS_TOTAL
            .with_label_values(&[user_id, model, "output"])
            .inc_by(output_tokens as u64);
    }
    if cache_read_tokens > 0 {
        TOKENS_TOTAL
            .with_label_values(&[user_id, model, "cache_read"])
            .inc_by(cache_read_tokens as u64);
    }
    if cache_write_tokens > 0 {
        TOKENS_TOTAL
            .with_label_values(&[user_id, model, "cache_write"])
            .inc_by(cache_write_tokens as u64);
    }
}

/// Record tool usage metric
pub fn record_tool_usage(model: &str) {
    TOOL_USAGE.with_label_values(&[model]).inc();
}

/// Record an error by provider and type
pub fn record_error(provider: &str, error_type: &str) {
    ERRORS_TOTAL
        .with_label_values(&[provider, error_type])
        .inc();
}

// ============================================================================
// Metrics Endpoint Handler
// ============================================================================

/// GET /metrics - Prometheus scrape endpoint
///
/// Returns all registered metrics in Prometheus text exposition format.
/// This endpoint does NOT require authentication so Prometheus can scrape it.
pub async fn metrics_handler() -> impl IntoResponse {
    let encoder = TextEncoder::new();
    let metric_families = REGISTRY.gather();
    let mut buffer = Vec::new();
    match encoder.encode(&metric_families, &mut buffer) {
        Ok(()) => (
            StatusCode::OK,
            [("content-type", "text/plain; version=0.0.4; charset=utf-8")],
            buffer,
        )
            .into_response(),
        Err(e) => {
            tracing::error!(error = %e, "Failed to encode metrics");
            (StatusCode::INTERNAL_SERVER_ERROR, "Failed to encode metrics").into_response()
        }
    }
}

// ============================================================================
// Initialization
// ============================================================================

/// Initialize all metrics (force lazy registration on startup)
pub fn init_metrics() {
    let _ = &*HTTP_REQUESTS_TOTAL;
    let _ = &*HTTP_REQUEST_DURATION;
    let _ = &*PROVIDER_LATENCY;
    let _ = &*CACHE_HITS;
    let _ = &*CACHE_MISSES;
    let _ = &*TOKENS_TOTAL;
    let _ = &*TOOL_USAGE;
    let _ = &*ERRORS_TOTAL;

    tracing::info!("Prometheus metrics initialized");
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_record_cache_hit() {
        let model = "test-cache-hit";
        let before = CACHE_HITS.with_label_values(&[model]).get();
        record_cache_metrics(model, 100, 0);
        let after = CACHE_HITS.with_label_values(&[model]).get();
        assert_eq!(after, before + 1);
    }

    #[test]
    fn test_record_cache_miss() {
        let model = "test-cache-miss";
        let before = CACHE_MISSES.with_label_values(&[model]).get();
        record_cache_metrics(model, 0, 0);
        let after = CACHE_MISSES.with_label_values(&[model]).get();
        assert_eq!(after, before + 1);
    }

    #[test]
    fn test_record_token_metrics() {
        let user = "test_user_tok";
        let model = "test-tokens";

        let before_input = TOKENS_TOTAL.with_label_values(&[user, model, "input"]).get();
        let before_output = TOKENS_TOTAL.with_label_values(&[user, model, "output"]).get();

        record_token_metrics(user, model, 100, 50, 0, 0);

        let after_input = TOKENS_TOTAL.with_label_values(&[user, model, "input"]).get();
        let after_output = TOKENS_TOTAL.with_label_values(&[user, model, "output"]).get();

        assert_eq!(after_input, before_input + 100);
        assert_eq!(after_output, before_output + 50);
    }

    #[test]
    fn test_record_tool_usage() {
        let model = "test-tools";
        let before = TOOL_USAGE.with_label_values(&[model]).get();
        record_tool_usage(model);
        let after = TOOL_USAGE.with_label_values(&[model]).get();
        assert_eq!(after, before + 1);
    }

    #[test]
    fn test_record_http_request() {
        let before = HTTP_REQUESTS_TOTAL
            .with_label_values(&["POST", "/v1/chat/completions", "200"])
            .get();
        record_http_request("POST", "/v1/chat/completions", 200, 1.5);
        let after = HTTP_REQUESTS_TOTAL
            .with_label_values(&["POST", "/v1/chat/completions", "200"])
            .get();
        assert_eq!(after, before + 1);
    }

    #[test]
    fn test_record_error() {
        let before = ERRORS_TOTAL
            .with_label_values(&["bedrock", "timeout"])
            .get();
        record_error("bedrock", "timeout");
        let after = ERRORS_TOTAL
            .with_label_values(&["bedrock", "timeout"])
            .get();
        assert_eq!(after, before + 1);
    }
}
