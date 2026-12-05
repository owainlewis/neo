//! OpenAI adapters. Port of `internal/llm/openai`.
//!
//! - [`Client`]: the Responses API with API-key auth against api.openai.com.
//! - [`CodexClient`]: the ChatGPT/Codex subscription backend with OAuth
//!   credentials from a [`CredentialSource`].
//!
//! Both speak the same Responses request and response shape; they differ only
//! in endpoint, auth headers, and (for Codex) streaming transport. Chat
//! Completions is deliberately not used here: Responses is OpenAI's current
//! API.

mod codex;
mod responses;

use std::time::Duration;

use neo_base::{logx, BoxFuture, Ctx};
use neo_llm::{api_key_from_env, Error, HttpError, Provider, Request, Response};
use serde_json::json;

use crate::jsonx::lossy;
use crate::retry::{self, AttemptError, AttemptResult};

pub use codex::{
    CodexClient, Credential, CredentialError, CredentialSource, CODEX_ENDPOINT, DEFAULT_CODEX_MODEL,
};
pub use responses::DEFAULT_MODEL;

use responses::{build_api_request, to_response, ApiResponse};

pub const DEFAULT_ENDPOINT: &str = "https://api.openai.com/v1/responses";
const API_KEY_URL: &str = "https://platform.openai.com/api-keys";
const NAME: &str = "openai";

/// Talks to the OpenAI Responses API using API-key authentication.
#[derive(Debug, Clone)]
pub struct Client {
    pub api_key: String,
    pub endpoint: String,
    pub http: reqwest::Client,
    /// Retries after the first attempt (default 4).
    pub max_retries: u32,
    /// First backoff step (default 500ms).
    pub base_delay: Duration,
}

impl Client {
    /// A client for the public API with the given key.
    pub fn new(api_key: impl Into<String>) -> Result<Self, Error> {
        Ok(Client {
            api_key: api_key.into(),
            endpoint: DEFAULT_ENDPOINT.to_string(),
            http: retry::new_http_client()?,
            max_retries: 4,
            base_delay: Duration::from_millis(500),
        })
    }

    /// A client keyed from `OPENAI_API_KEY`, or the error that explains how to
    /// set one.
    pub fn from_env() -> Result<Self, Error> {
        Client::new(api_key_from_env("OPENAI_API_KEY", API_KEY_URL)?)
    }

    async fn complete_request(&self, ctx: &Ctx, req: Request) -> Result<Response, Error> {
        let model = if req.model.is_empty() {
            DEFAULT_MODEL
        } else {
            req.model.as_str()
        };
        let body = serde_json::to_vec(&build_api_request(&req, model, false, "", false))
            .map_err(|e| Error::Message(e.to_string()))?;
        logx::debug(
            "provider request",
            &[
                ("provider", json!(NAME)),
                ("model", json!(model)),
                ("messages", json!(req.messages.len())),
                ("tools", json!(req.tools.len())),
                ("payload", logx::payload_value(&lossy(&body))),
            ],
        );

        let options = retry::Options::new(NAME, self.max_retries, self.base_delay);
        let result = retry::run(ctx, options, || self.do_request(&body)).await?;
        let (raw, status) = (result.body, result.status);
        if status >= 400 {
            logx::debug(
                "provider client error",
                &[
                    ("provider", json!(NAME)),
                    ("status", json!(status)),
                    ("body", logx::payload_value(&lossy(&raw))),
                ],
            );
            return Err(Error::Http(HttpError::new(NAME, status, &raw)));
        }

        let text = lossy(&raw);
        let out = ApiResponse::decode(&text)
            .map_err(|err| Error::Message(format!("decode: {err} (body: {text})")))?;
        logx::debug(
            "provider response",
            &[
                ("provider", json!(NAME)),
                ("status", json!(status)),
                ("response", logx::payload_value(&text)),
                ("items", json!(out.output.len())),
            ],
        );
        to_response(out)
    }

    /// Issue one POST and return the body, status, and any `Retry-After` hint.
    async fn do_request(&self, body: &[u8]) -> Result<AttemptResult, AttemptError> {
        let authorization = format!("Bearer {}", self.api_key);
        retry::post_buffered(
            &self.http,
            &self.endpoint,
            &[("Authorization", &authorization)],
            body,
            None,
        )
        .await
    }
}

impl Provider for Client {
    fn name(&self) -> String {
        NAME.to_string()
    }

    fn complete<'a>(
        &'a self,
        ctx: &'a Ctx,
        req: Request,
    ) -> BoxFuture<'a, Result<Response, Error>> {
        Box::pin(self.complete_request(ctx, req))
    }
}

#[cfg(test)]
mod tests;
