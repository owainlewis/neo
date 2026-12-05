//! A source of valid subscription access tokens.

use super::openai::{refresh_openai, Endpoints};
use super::{Credentials, Error, Store};
use neo_base::{BoxFuture, Ctx};
use std::sync::Arc;
use std::time::Duration;

/// How far ahead of expiry a token is refreshed, so requests do not race the
/// expiry boundary.
pub const REFRESH_SKEW: Duration = Duration::from_secs(5 * 60);

/// Exchanges a refresh token for new credentials.
pub type RefreshFn =
    Arc<dyn Fn(Ctx, String) -> BoxFuture<'static, Result<Credentials, Error>> + Send + Sync>;

/// Yields a valid OpenAI subscription access token, refreshing and persisting
/// it through the [`Store`] when it nears expiry. Safe for concurrent use:
/// calls are serialised, so only one refresh runs at a time.
pub struct TokenSource {
    store: Store,
    key: String,
    http_client: Option<reqwest::Client>,
    endpoints: Endpoints,
    refresher: Option<RefreshFn>,
    lock: tokio::sync::Mutex<()>,
}

impl TokenSource {
    /// A token source for the given provider key, refreshing against
    /// auth.openai.com with [`refresh_openai`].
    pub fn new(store: Store, key: impl Into<String>) -> TokenSource {
        TokenSource {
            store,
            key: key.into(),
            http_client: None,
            endpoints: Endpoints::openai(),
            refresher: None,
            lock: tokio::sync::Mutex::new(()),
        }
    }

    /// Use `client` for refresh requests instead of the default (30 s
    /// timeout, system proxy and roots).
    pub fn with_http_client(mut self, client: reqwest::Client) -> Self {
        self.http_client = Some(client);
        self
    }

    /// Refresh against different endpoints (tests).
    pub fn with_endpoints(mut self, endpoints: Endpoints) -> Self {
        self.endpoints = endpoints;
        self
    }

    /// Replace the refresh function entirely (tests).
    pub fn with_refresher(mut self, refresher: RefreshFn) -> Self {
        self.refresher = Some(refresher);
        self
    }

    /// Current, non-expired credentials, refreshing if needed.
    ///
    /// Errors for which [`Error::is_login_required`] is true mean the user
    /// must run `neo login`; other errors may be transient.
    pub async fn token(&self, ctx: &Ctx) -> Result<Credentials, Error> {
        let _guard = self.lock.lock().await;

        let Some(credentials) = self.store.get(&self.key)? else {
            return Err(Error::login_required("not logged in: "));
        };
        if !credentials.expired(REFRESH_SKEW) {
            return Ok(credentials);
        }
        if credentials.refresh_token.is_empty() {
            return Err(Error::login_required(
                "session expired and no refresh token; ",
            ));
        }

        let refreshed = match &self.refresher {
            Some(refresh) => refresh(ctx.clone(), credentials.refresh_token.clone()).await,
            None => {
                refresh_openai(
                    ctx,
                    self.http_client.as_ref(),
                    &self.endpoints,
                    &credentials.refresh_token,
                )
                .await
            }
        }
        .map_err(|e| e.context("refresh token"))?;
        self.store
            .set(&self.key, refreshed.clone())
            .map_err(|e| e.context("persist refreshed token"))?;
        Ok(refreshed)
    }
}
