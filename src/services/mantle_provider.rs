//! Amazon Bedrock "mantle" OpenAI-compatible Responses API passthrough client.
//!
//! GPT-5.5 / GPT-5.4 / Codex models are served by Bedrock ONLY through the native
//! OpenAI Responses API at `https://bedrock-mantle.<region>.api.aws/openai/v1/responses`
//! (they are NOT available via bedrock-runtime Converse/InvokeModel). This client
//! forwards a raw request body to that endpoint transparently — preserving fields
//! like `reasoning` and `text.verbosity` that the strongly-typed internal schema
//! would otherwise drop — and returns the upstream JSON or SSE stream unchanged.
//!
//! Authentication: prefers a bearer token (`AWS_BEARER_TOKEN_BEDROCK`) if configured,
//! otherwise signs the request with SigV4 using the standard AWS credential chain
//! (service name `bedrock`), which needs no extra secret.

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use aws_config::{BehaviorVersion, Region};
use aws_credential_types::provider::{ProvideCredentials, SharedCredentialsProvider};
use aws_sigv4::http_request::{sign, SignableBody, SignableRequest, SigningSettings};
use aws_sigv4::sign::v4;
use reqwest::Client;

use crate::config::settings::BedrockMantleConfig;

/// Errors raised while talking to the mantle endpoint.
#[derive(Debug, thiserror::Error)]
pub enum MantleError {
    #[error("mantle upstream error {status}: {body}")]
    Upstream { status: u16, body: String },
    #[error("http error: {0}")]
    Http(String),
    #[error("signing error: {0}")]
    Signing(String),
    #[error("no credentials available for SigV4 and no bearer token configured")]
    NoCredentials,
}

/// Client for the Bedrock mantle OpenAI-compatible Responses endpoint.
pub struct MantleClient {
    config: BedrockMantleConfig,
    client: Arc<Client>,
    /// `None` when using bearer-token auth (no SigV4 needed) or when an AWS
    /// credential provider could not be resolved at startup.
    creds_provider: Option<SharedCredentialsProvider>,
}

impl MantleClient {
    /// Build the client at startup. Resolves an AWS credentials provider in the
    /// mantle region unless a bearer token is configured.
    pub async fn new(config: BedrockMantleConfig) -> Result<Self, MantleError> {
        let client = Client::builder()
            .timeout(Duration::from_secs(config.timeout_seconds))
            .build()
            .map_err(|e| MantleError::Http(e.to_string()))?;

        let creds_provider = if config.bearer_token.is_some() {
            // Bearer-token path — no SigV4, so no credential provider needed.
            None
        } else {
            let sdk = aws_config::defaults(BehaviorVersion::latest())
                .region(Region::new(config.region.clone()))
                .load()
                .await;
            sdk.credentials_provider()
        };

        Ok(Self {
            config,
            client: Arc::new(client),
            creds_provider,
        })
    }

    /// Does this model id route to mantle?
    pub fn matches_model(&self, model: &str) -> bool {
        self.config.matches_model(model)
    }

    /// Build a signed/authed reqwest request for the given JSON body bytes.
    async fn build_request(&self, body: Vec<u8>) -> Result<reqwest::RequestBuilder, MantleError> {
        let url = self.config.responses_url();

        // Bearer-token path: simplest, no SigV4.
        if let Some(token) = &self.config.bearer_token {
            return Ok(self
                .client
                .post(&url)
                .header("content-type", "application/json")
                .bearer_auth(token)
                .body(body));
        }

        // SigV4 path.
        let provider = self
            .creds_provider
            .as_ref()
            .ok_or(MantleError::NoCredentials)?;
        let creds = provider
            .provide_credentials()
            .await
            .map_err(|e| MantleError::Signing(e.to_string()))?;
        let identity = creds.into();

        let signing_settings = SigningSettings::default();
        let host = self.config.host();
        let signing_params = v4::SigningParams::builder()
            .identity(&identity)
            .region(&self.config.region)
            .name("bedrock")
            .time(SystemTime::now())
            .settings(signing_settings)
            .build()
            .map_err(|e| MantleError::Signing(e.to_string()))?
            .into();

        // Sign with a signed payload (the body is buffered, so we can hash it).
        // `host` and `content-type` are included so the signature covers exactly
        // the headers reqwest will send.
        let headers_for_signing = [
            ("host", host.as_str()),
            ("content-type", "application/json"),
        ];
        let signable = SignableRequest::new(
            "POST",
            &url,
            headers_for_signing.iter().copied(),
            SignableBody::Bytes(&body),
        )
        .map_err(|e| MantleError::Signing(e.to_string()))?;

        let (instructions, _signature) = sign(signable, &signing_params)
            .map_err(|e| MantleError::Signing(e.to_string()))?
            .into_parts();

        let mut req = self
            .client
            .post(&url)
            .header("content-type", "application/json");
        // Apply the SigV4-signed headers (Authorization, x-amz-date,
        // x-amz-security-token, x-amz-content-sha256, ...).
        for (name, value) in instructions.headers() {
            req = req.header(name, value);
        }
        Ok(req.body(body))
    }

    /// Non-streaming call: returns the raw upstream JSON unchanged.
    pub async fn responses_json(&self, body: Vec<u8>) -> Result<serde_json::Value, MantleError> {
        let resp = self
            .build_request(body)
            .await?
            .send()
            .await
            .map_err(|e| MantleError::Http(e.to_string()))?;
        let status = resp.status();
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| MantleError::Http(e.to_string()))?;
        if !status.is_success() {
            return Err(MantleError::Upstream {
                status: status.as_u16(),
                body: String::from_utf8_lossy(&bytes).to_string(),
            });
        }
        serde_json::from_slice(&bytes).map_err(|e| MantleError::Http(e.to_string()))
    }

    /// Streaming call: returns the upstream `reqwest::Response` so the caller can
    /// relay `bytes_stream()` (a `text/event-stream`) through unchanged.
    pub async fn responses_stream(&self, body: Vec<u8>) -> Result<reqwest::Response, MantleError> {
        let resp = self
            .build_request(body)
            .await?
            .send()
            .await
            .map_err(|e| MantleError::Http(e.to_string()))?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(MantleError::Upstream {
                status: status.as_u16(),
                body,
            });
        }
        Ok(resp)
    }
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> BedrockMantleConfig {
        BedrockMantleConfig::default()
    }

    #[test]
    fn test_responses_url_default() {
        assert_eq!(
            cfg().responses_url(),
            "https://bedrock-mantle.us-east-2.api.aws/openai/v1/responses"
        );
    }

    #[test]
    fn test_responses_url_override_trailing_slash() {
        let c = BedrockMantleConfig {
            base_url: Some("https://x.example/".to_string()),
            ..cfg()
        };
        assert_eq!(c.responses_url(), "https://x.example/openai/v1/responses");
    }

    #[test]
    fn test_host_default_and_override() {
        assert_eq!(cfg().host(), "bedrock-mantle.us-east-2.api.aws");
        let c = BedrockMantleConfig {
            base_url: Some("https://my-host.example.com/base".to_string()),
            ..cfg()
        };
        assert_eq!(c.host(), "my-host.example.com");
    }

    #[test]
    fn test_matches_model() {
        let c = cfg();
        assert!(c.matches_model("openai.gpt-5.5"));
        assert!(c.matches_model("openai.gpt-5.4"));
        assert!(c.matches_model("openai.gpt-oss-120b")); // openai.gpt-* fallback
        assert!(!c.matches_model("anthropic.claude-sonnet-4"));
        assert!(!c.matches_model("gpt-4o")); // no openai. prefix
    }

    /// Live smoke test — requires resolvable AWS credentials with mantle access.
    /// Run with: `cargo test mantle_live -- --ignored --nocapture`
    #[tokio::test]
    #[ignore]
    async fn test_mantle_live_call() {
        let client = MantleClient::new(cfg()).await.expect("client");
        let body = serde_json::to_vec(&serde_json::json!({
            "model": "openai.gpt-5.5",
            "input": "Reply with exactly: pong",
            "reasoning": {"effort": "low"},
            "text": {"verbosity": "low"}
        }))
        .unwrap();
        let resp = client.responses_json(body).await.expect("response");
        assert_eq!(resp["object"], "response");
        assert!(resp.get("output").is_some());
        assert!(resp.get("usage").is_some());
    }
}
