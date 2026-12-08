#![forbid(unsafe_code)]

pub mod acp;
pub mod agent;
pub mod auth;
pub mod bash;
pub mod mcp;
pub mod plugins;
pub mod providers;
pub mod repl;
pub mod session;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const DEFAULT_PROMPT: &str = include_str!("prompt.md");

#[derive(Debug, thiserror::Error)]
pub enum NeoError {
    #[error("{0}")]
    Message(String),
    #[error("login required: {0}")]
    NeedLogin(String),
    #[error("cancelled")]
    Cancelled,
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("http error: {0}")]
    Http(#[from] reqwest::Error),
}

pub type Result<T> = std::result::Result<T, NeoError>;
