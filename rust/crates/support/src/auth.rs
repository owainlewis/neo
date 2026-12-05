//! ChatGPT/Codex subscription credentials: the on-disk store, refresh on
//! expiry, and the OpenAI device-code login. Port of `internal/auth`.

mod openai;
mod source;
mod store;
#[cfg(test)]
mod tests;

pub use openai::{
    account_id_from_token, login_openai, refresh_openai, Endpoints, LoginOptions, OnDeviceCode,
};
pub use source::{RefreshFn, TokenSource, REFRESH_SKEW};
pub use store::Store;

use crate::timestamp::Timestamp;
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// The `auth.json` key under which ChatGPT/Codex subscription credentials are
/// stored.
pub const PROVIDER_OPENAI_CODEX: &str = "openai-codex";

/// The remedy named by every login-required error.
pub const LOGIN_REQUIRED_HINT: &str = "run `neo login`";

/// An auth failure. `Display` is the complete user-facing message.
///
/// [`Error::is_login_required`] is the equivalent of Go's
/// `errors.Is(err, auth.ErrLoginRequired)`: true when only `neo login` can fix
/// the problem (nothing stored, no refresh token, or a refresh the token
/// endpoint rejected), so callers must not retry. Everything else (network
/// failures, 5xx, an unreadable store) may be transient.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct Error {
    message: String,
    login_required: bool,
}

impl Error {
    /// A plain, possibly transient failure.
    pub fn new(message: impl Into<String>) -> Self {
        Error {
            message: message.into(),
            login_required: false,
        }
    }

    /// A failure only `neo login` can fix. `message` is the text before the
    /// hint and must include its own separator, for example `"not logged in: "`.
    pub fn login_required(message_before_hint: impl Into<String>) -> Self {
        Error {
            message: message_before_hint.into() + LOGIN_REQUIRED_HINT,
            login_required: true,
        }
    }

    /// Whether the user must log in again.
    pub fn is_login_required(&self) -> bool {
        self.login_required
    }

    /// The same error with `prefix` in front (Go: `fmt.Errorf("prefix: %w")`).
    pub fn context(self, prefix: &str) -> Self {
        Error {
            message: format!("{prefix}: {}", self.message),
            login_required: self.login_required,
        }
    }
}

/// A stored token set for one provider. JSON field names match Go.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Credentials {
    #[serde(default, deserialize_with = "neo_llm::null_as_default")]
    pub access_token: String,
    #[serde(default, deserialize_with = "neo_llm::null_as_default")]
    pub refresh_token: String,
    #[serde(default)]
    pub expires_at: Timestamp,
    #[serde(default, deserialize_with = "neo_llm::null_as_default")]
    pub account_id: String,
}

impl Credentials {
    /// Whether the access token is past its expiry, treating tokens within
    /// `skew` of expiry (and tokens with no expiry) as already expired.
    pub fn expired(&self, skew: Duration) -> bool {
        if self.expires_at.is_zero() {
            return true;
        }
        Timestamp::now().plus(skew) > self.expires_at
    }
}
