//! Provider construction, subscription login/logout and the rules for which
//! backend a resumed session uses. Port of `cmd/neo/provider.go`.

use std::sync::Arc;
use std::time::Duration;

use neo_base::{BoxFuture, Ctx};
use neo_llm::Provider;
use neo_providers::openai::{CodexClient, Credential, CredentialError, CredentialSource};
use neo_providers::{anthropic, google, openai, openrouter};
use neo_support::auth::{self, LoginOptions, TokenSource};
use neo_support::config::{Config, OPENAI_AUTH_API_KEY, OPENAI_AUTH_SUBSCRIPTION};
use neo_support::gofmt::quote;
use neo_support::session::{Metadata, Session};

use super::io::{Output, Streams};
use crate::tui::ModelChoice;

pub(crate) fn new_provider(cfg: &Config, name: &str) -> Result<Arc<dyn Provider>, String> {
    let provider: Result<Arc<dyn Provider>, neo_llm::Error> = match name {
        "openai" => {
            if cfg.openai_auth == OPENAI_AUTH_SUBSCRIPTION {
                return new_codex_provider();
            }
            openai::Client::from_env().map(|c| Arc::new(c) as Arc<dyn Provider>)
        }
        "openrouter" => openrouter::from_env().map(|c| Arc::new(c) as Arc<dyn Provider>),
        "google" => google::Client::from_env().map(|c| Arc::new(c) as Arc<dyn Provider>),
        "anthropic" | "" => anthropic::Client::from_env().map(|c| Arc::new(c) as Arc<dyn Provider>),
        other => {
            return Err(format!(
                "unknown provider {} (expected \"anthropic\", \"openai\", \"openrouter\", or \"google\")",
                quote(other)
            ))
        }
    };
    provider.map_err(|err| err.to_string())
}

/// Like [`new_provider`], but a subscription login is exercised first so an
/// expired or missing login fails here rather than on the first request.
pub(crate) async fn checked_provider(
    ctx: &Ctx,
    cfg: &Config,
    name: &str,
) -> Result<Arc<dyn Provider>, String> {
    if name == "openai" && cfg.openai_auth == OPENAI_AUTH_SUBSCRIPTION {
        let store = auth::Store::default_store().map_err(|err| err.to_string())?;
        TokenSource::new(store, auth::PROVIDER_OPENAI_CODEX)
            .token(ctx)
            .await
            .map_err(|err| format!("OpenAI subscription credentials: {err}"))?;
    }
    new_provider(cfg, name)
}

/// A resumed session checks its credentials up front; a new one does not.
pub(crate) async fn chat_session_provider(
    ctx: &Ctx,
    cfg: &Config,
    session: Option<&Session>,
    name: &str,
) -> Result<Arc<dyn Provider>, String> {
    match session {
        Some(_) => checked_provider(ctx, cfg, name).await,
        None => new_provider(cfg, name),
    }
}

/// The ChatGPT/Codex subscription client, built from stored device-code
/// credentials.
fn new_codex_provider() -> Result<Arc<dyn Provider>, String> {
    let store = auth::Store::default_store().map_err(|err| err.to_string())?;
    if store
        .get(auth::PROVIDER_OPENAI_CODEX)
        .map_err(|err| err.to_string())?
        .is_none()
    {
        return Err("not logged in to an OpenAI subscription: run `neo login`".to_string());
    }
    let source = TokenSource::new(store, auth::PROVIDER_OPENAI_CODEX);
    let client = CodexClient::new(Arc::new(CodexCredentials(source))).map_err(|e| e.to_string())?;
    Ok(Arc::new(client))
}

/// Adapts the token source to what the Codex client asks for.
struct CodexCredentials(TokenSource);

impl CredentialSource for CodexCredentials {
    fn token<'a>(&'a self, ctx: &'a Ctx) -> BoxFuture<'a, Result<Credential, CredentialError>> {
        Box::pin(async move {
            match self.0.token(ctx).await {
                Ok(credentials) => Ok(Credential {
                    access_token: credentials.access_token,
                    account_id: credentials.account_id,
                }),
                // Only `neo login` fixes a missing or rejected login, so the
                // provider must not spend its retry budget on it. A transient
                // refresh failure (network, token endpoint 5xx) stays
                // retryable.
                Err(err) => Err(CredentialError {
                    permanent: err.is_login_required(),
                    message: err.to_string(),
                }),
            }
        })
    }
}

/// The OpenAI subscription device-code flow.
pub(crate) async fn run_login(ctx: &Ctx, streams: &Streams) -> i32 {
    let store = match auth::Store::default_store() {
        Ok(store) => store,
        Err(err) => {
            streams.err.line(format!("login: {err}"));
            return 1;
        }
    };
    let out = streams.out.clone();
    let options = LoginOptions {
        on_device_code: Some(Box::new(move |url: &str, code: &str| {
            out.line("Log in to OpenAI with this device code:");
            out.line(format!("\n  {url}"));
            out.line(format!("  Code: {code}\n"));
            out.line("The code expires after 15 minutes. Never share it.");
            out.line("Waiting for authorization to complete...");
        })),
        ..Default::default()
    };
    let credentials = match auth::login_openai(ctx, options).await {
        Ok(credentials) => credentials,
        Err(err) => {
            streams.err.line(format!("login failed: {err}"));
            return 1;
        }
    };
    if let Err(err) = store.set(auth::PROVIDER_OPENAI_CODEX, credentials) {
        streams.err.line(format!("save credentials: {err}"));
        return 1;
    }
    streams.out.line(format!(
        "Login complete. Credentials saved to {}.",
        store.path().display()
    ));
    streams
        .out
        .line("Set `provider: openai` and `openai_auth: subscription` in neo.yaml to use them.");
    0
}

/// Remove stored subscription credentials.
pub(crate) fn run_logout(streams: &Streams) -> i32 {
    let result =
        auth::Store::default_store().and_then(|store| store.delete(auth::PROVIDER_OPENAI_CODEX));
    match result {
        Ok(()) => {
            streams.out.line("Logged out of OpenAI subscription.");
            0
        }
        Err(err) => {
            streams.err.line(format!("logout: {err}"));
            1
        }
    }
}

/// Restore a saved backend when its local credential source is still
/// configured. Otherwise resume is explicit about falling back to the current
/// config rather than applying a model id to the wrong provider. Returns
/// `(provider id, model)`.
pub(crate) fn session_backend(cfg: &Config, meta: &Metadata, err_out: &Output) -> (String, String) {
    let configured = || (cfg.provider.clone(), cfg.model.clone());
    if meta.provider.is_empty() || meta.model.is_empty() {
        return configured();
    }
    let saved_provider = session_provider_id(&meta.provider);
    if saved_provider == "openai" {
        let saved_auth = saved_openai_auth(meta);
        let configured_auth = configured_openai_auth(cfg);
        if saved_auth != configured_auth {
            err_out.line(format!(
                "warning: session OpenAI auth mode {saved_auth} does not match configured {configured_auth}; continuing with {} model {}",
                cfg.provider, cfg.model
            ));
            return configured();
        }
    }
    if saved_provider == cfg.provider || provider_credential_present(cfg, saved_provider) {
        return (saved_provider.to_string(), meta.model.clone());
    }
    err_out.line(format!(
        "warning: session provider {} is not configured; continuing with {} model {}",
        meta.provider, cfg.provider, cfg.model
    ));
    configured()
}

/// Map adapter names to stable configuration provider ids. The Codex
/// subscription adapter calls itself `openai-codex`, but it is configured and
/// resumed through the `openai` provider.
pub(crate) fn session_provider_id(adapter_name: &str) -> &str {
    if adapter_name == "openai-codex" {
        "openai"
    } else {
        adapter_name
    }
}

pub(crate) fn adapter_openai_auth(adapter_name: &str) -> &'static str {
    match adapter_name {
        "openai-codex" => OPENAI_AUTH_SUBSCRIPTION,
        "openai" => OPENAI_AUTH_API_KEY,
        _ => "",
    }
}

fn saved_openai_auth(meta: &Metadata) -> &str {
    if !meta.openai_auth.is_empty() {
        return &meta.openai_auth;
    }
    // Before the auth mode was persisted, `openai-codex` was written only by
    // the subscription adapter and `openai` only by the API-key adapter.
    adapter_openai_auth(&meta.provider)
}

fn configured_openai_auth(cfg: &Config) -> &'static str {
    if cfg.openai_auth == OPENAI_AUTH_SUBSCRIPTION {
        OPENAI_AUTH_SUBSCRIPTION
    } else {
        OPENAI_AUTH_API_KEY
    }
}

fn env_is_set(name: &str) -> bool {
    !std::env::var(name).unwrap_or_default().trim().is_empty()
}

fn provider_credential_present(cfg: &Config, provider: &str) -> bool {
    match provider {
        "anthropic" => env_is_set("ANTHROPIC_API_KEY"),
        "openai" => {
            if cfg.openai_auth == OPENAI_AUTH_SUBSCRIPTION {
                return auth::Store::default_store()
                    .and_then(|store| store.get(auth::PROVIDER_OPENAI_CODEX))
                    .is_ok_and(|credentials| credentials.is_some());
            }
            env_is_set("OPENAI_API_KEY")
        }
        "openrouter" => env_is_set("OPENROUTER_API_KEY"),
        "google" => env_is_set("GOOGLE_API_KEY"),
        _ => false,
    }
}

/// The models offered by the picker for the active provider only.
pub(crate) async fn model_choices(
    ctx: &Ctx,
    cfg: &Config,
    active_provider: &str,
    err_out: &Output,
) -> Vec<ModelChoice> {
    let provider = [active_provider, cfg.provider.as_str(), "anthropic"]
        .into_iter()
        .find(|name| !name.is_empty())
        .unwrap_or("anthropic");
    match provider {
        "openai" if cfg.openai_auth == OPENAI_AUTH_SUBSCRIPTION => vec![ModelChoice::new(
            openai::DEFAULT_CODEX_MODEL,
            "GPT-6.1 Sol",
            "Supported ChatGPT/Codex subscription model",
        )],
        "openai" => vec![
            ModelChoice::new(
                openai::DEFAULT_MODEL,
                "GPT-6.1 Sol",
                "Recommended flagship model for coding and agentic tasks",
            ),
            ModelChoice::new(
                "gpt-5.6-terra",
                "GPT-5.6 Terra",
                "Balance of intelligence and cost, competitive with GPT-5.5",
            ),
            ModelChoice::new(
                "gpt-5.6-luna",
                "GPT-5.6 Luna",
                "Fastest, most affordable GPT-5.6 model",
            ),
            ModelChoice::new("gpt-5.2", "GPT-5.2", "Previous-generation flagship model"),
            ModelChoice::new(
                "gpt-5.1",
                "GPT-5.1",
                "Coding and agentic model with configurable reasoning",
            ),
            ModelChoice::new("gpt-5", "GPT-5", "Previous GPT-5 reasoning model"),
            ModelChoice::new("gpt-5-mini", "GPT-5 mini", "Faster, lower-cost GPT-5 model"),
            ModelChoice::new("gpt-5-nano", "GPT-5 nano", "Smallest GPT-5 model"),
            ModelChoice::new(
                "gpt-4.1",
                "GPT-4.1",
                "Non-reasoning model for general coding tasks",
            ),
            ModelChoice::new("gpt-4o", "GPT-4o", "Fast multimodal GPT-4o model"),
            ModelChoice::new("gpt-4o-mini", "GPT-4o mini", "Smaller GPT-4o model"),
        ],
        "openrouter" => openrouter_model_choices(ctx, err_out).await,
        "google" => vec![
            ModelChoice::new(
                google::DEFAULT_MODEL,
                "Gemini 3.5 Flash",
                "Stable Google Gemini model for coding and agentic tasks",
            ),
            ModelChoice::new(
                "gemini-3.1-pro-preview",
                "Gemini 3.1 Pro Preview",
                "Higher-capability preview model for complex coding tasks",
            ),
            ModelChoice::new(
                "gemini-3.1-flash-lite",
                "Gemini 3.1 Flash-Lite",
                "Lower-cost stable Gemini model",
            ),
        ],
        _ => vec![
            ModelChoice::new(
                "claude-opus-5",
                "Claude Opus 5",
                "Default Anthropic model, flagship reasoning and coding",
            ),
            ModelChoice::new(
                "claude-sonnet-5",
                "Claude Sonnet 5",
                "Faster, lower-cost frontier Anthropic model",
            ),
            ModelChoice::new(
                "claude-haiku-4-5-20251001",
                "Claude Haiku 4.5",
                "Smallest, fastest Anthropic model",
            ),
            ModelChoice::new(
                "claude-opus-4-8",
                "Claude Opus 4.8",
                "Previous-generation Anthropic model",
            ),
        ],
    }
}

/// The live OpenRouter catalogue. Model ids move fast, so the picker is
/// populated from OpenRouter's `/models` endpoint rather than a hardcoded
/// list. On failure it falls back to the provider default so the picker still
/// works; the fetch is time-boxed so startup never hangs on a slow network.
async fn openrouter_model_choices(ctx: &Ctx, err_out: &Output) -> Vec<ModelChoice> {
    let fetch_ctx = ctx.with_timeout(Duration::from_secs(5));
    let fallback = || {
        vec![ModelChoice::new(
            openrouter::DEFAULT_MODEL,
            openrouter::DEFAULT_MODEL,
            "Default OpenRouter model",
        )]
    };
    match openrouter::models(&fetch_ctx, None).await {
        Err(err) => {
            err_out.line(format!(
                "warning: could not fetch OpenRouter models ({err}); using default"
            ));
            fallback()
        }
        Ok(models) if models.is_empty() => fallback(),
        Ok(models) => models
            .into_iter()
            .map(|model| ModelChoice {
                name: if model.name.is_empty() {
                    model.id.clone()
                } else {
                    model.name
                },
                id: model.id,
                description: model.description,
            })
            .collect(),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::cli::io::testing::Buffer;
    use crate::cli::prompt::tests::config;
    use crate::testutil::ENV_LOCK;
    use neo_support::auth::Credentials;
    use neo_support::Timestamp;

    const KEYS: [&str; 4] = [
        "ANTHROPIC_API_KEY",
        "OPENAI_API_KEY",
        "OPENROUTER_API_KEY",
        "GOOGLE_API_KEY",
    ];

    /// A fresh HOME and no provider keys, restored when dropped.
    pub(crate) struct Env {
        _guard: std::sync::MutexGuard<'static, ()>,
        pub(crate) home: tempfile::TempDir,
    }

    impl Env {
        pub(crate) fn new() -> Self {
            let guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let home = tempfile::tempdir().unwrap();
            std::env::set_var("HOME", home.path());
            for key in KEYS {
                std::env::remove_var(key);
            }
            Env {
                _guard: guard,
                home,
            }
        }

        pub(crate) fn store_login(&self, expires_in_hours: i64) {
            let store = auth::Store::new(self.home.path().join(".neo/auth.json"));
            let now = Timestamp::now();
            let expires_at = if expires_in_hours >= 0 {
                now.plus(Duration::from_secs(3600 * expires_in_hours.unsigned_abs()))
            } else {
                now.minus(Duration::from_secs(3600 * expires_in_hours.unsigned_abs()))
            };
            store
                .set(
                    auth::PROVIDER_OPENAI_CODEX,
                    Credentials {
                        access_token: "subscription-token".into(),
                        refresh_token: String::new(),
                        expires_at,
                        account_id: "account-1".into(),
                    },
                )
                .unwrap();
        }
    }

    fn discard() -> Output {
        Output::new(std::io::sink())
    }

    fn meta(provider: &str, model: &str) -> Metadata {
        Metadata {
            provider: provider.into(),
            model: model.into(),
            ..Default::default()
        }
    }

    // Go: TestModelChoices_OpenAISubscriptionOnlyListsSupportedCodexModel
    #[tokio::test]
    async fn openai_subscription_only_lists_the_codex_model() {
        let cfg = config("provider: openai\nopenai_auth: subscription\n");
        let choices = model_choices(&Ctx::background(), &cfg, "openai", &discard()).await;
        assert_eq!(choices.len(), 1);
        assert_eq!(choices[0].id, "gpt-6.1-sol");
    }

    // Go: TestModelChoices_OpenAIAPIKeyDoesNotListCodexModels
    #[tokio::test]
    async fn openai_api_key_does_not_list_codex_models() {
        let cfg = config("provider: openai\nopenai_auth: api_key\n");
        let choices = model_choices(&Ctx::background(), &cfg, "openai", &discard()).await;
        assert_eq!(choices.len(), 11);
        assert!(choices.iter().all(|c| !c.id.contains("codex")));
    }

    // Go: TestModelChoices_GoogleListsGeminiModels
    #[tokio::test]
    async fn google_lists_gemini_models() {
        let cfg = config("provider: google\n");
        let choices = model_choices(&Ctx::background(), &cfg, "google", &discard()).await;
        assert_eq!(choices[0].id, google::DEFAULT_MODEL);
        assert!(choices
            .iter()
            .any(|c| c.id.starts_with("gemini-") && c.id.contains("flash")));
    }

    // Go: TestModelChoices_OpenRouterFallsBackWhenCatalogueUnavailable
    #[tokio::test]
    async fn openrouter_falls_back_when_catalogue_unavailable() {
        let cfg = config("provider: openrouter\n");
        // An already-cancelled context makes the fetch fail immediately.
        let ctx = Ctx::background().with_cancel();
        ctx.cancel();
        let warnings = Buffer::default();
        let choices = model_choices(&ctx, &cfg, "openrouter", &warnings.output()).await;
        assert_eq!(choices.len(), 1);
        assert_eq!(choices[0].id, openrouter::DEFAULT_MODEL);
        assert!(warnings
            .text()
            .starts_with("warning: could not fetch OpenRouter models ("));
        assert!(warnings.text().ends_with("); using default\n"));
    }

    // Go: TestModelChoices_OnlyListsActiveProvider
    #[tokio::test]
    async fn only_lists_active_provider() {
        let cfg = config("provider: anthropic\nmodel: claude-opus-4-8\n");
        for active in ["anthropic", ""] {
            let choices = model_choices(&Ctx::background(), &cfg, active, &discard()).await;
            assert_eq!(choices.len(), 4);
            assert!(choices.iter().all(|c| c.id.starts_with("claude-")));
        }
    }

    // Go: TestChatSessionProvider_RejectsExpiredSubscriptionCredentialOnResume
    #[tokio::test]
    async fn rejects_expired_subscription_credential_on_resume() {
        let env = Env::new();
        env.store_login(-1);
        let cfg = config("provider: openai\nopenai_auth: subscription\n");
        let session = Session {
            metadata: Metadata::default(),
            messages: Vec::new(),
            usage: Default::default(),
        };
        let err = chat_session_provider(&Ctx::background(), &cfg, Some(&session), "openai")
            .await
            .err()
            .unwrap();
        assert_eq!(
            err,
            "OpenAI subscription credentials: session expired and no refresh token; run `neo login`"
        );
        // A new session does not check the login up front.
        let fresh = chat_session_provider(&Ctx::background(), &cfg, None, "openai").await;
        assert_eq!(fresh.ok().unwrap().name(), "openai-codex");
    }

    #[test]
    fn provider_construction_errors() {
        let _env = Env::new();
        let cfg = config("provider: anthropic\n");
        assert_eq!(
            new_provider(&cfg, "invalid").err().unwrap(),
            "unknown provider \"invalid\" (expected \"anthropic\", \"openai\", \"openrouter\", or \"google\")"
        );
        assert!(new_provider(&cfg, "google")
            .err()
            .unwrap()
            .starts_with("GOOGLE_API_KEY is not set. "));
        assert!(new_provider(&cfg, "")
            .err()
            .unwrap()
            .starts_with("ANTHROPIC_API_KEY is not set. "));
        let subscription = config("provider: openai\nopenai_auth: subscription\n");
        assert_eq!(
            new_provider(&subscription, "openai").err().unwrap(),
            "not logged in to an OpenAI subscription: run `neo login`"
        );
        std::env::set_var("OPENROUTER_API_KEY", "k");
        assert_eq!(
            new_provider(&cfg, "openrouter").ok().unwrap().name(),
            "openrouter"
        );
    }

    // Go: TestSessionBackend_HonorsSavedModelForSameProvider
    #[test]
    fn honors_saved_model_for_same_provider() {
        let _env = Env::new();
        let cfg = config("provider: openai\nmodel: gpt-5.2\n");
        assert_eq!(
            session_backend(&cfg, &meta("openai", "gpt-5-mini"), &discard()),
            ("openai".to_string(), "gpt-5-mini".to_string())
        );
    }

    // Go: TestSessionBackend_InfersLegacyOpenAIAuthMode
    #[test]
    fn infers_legacy_openai_auth_mode() {
        let _env = Env::new();
        for (saved, configured_auth, want_model, want_warning) in [
            ("openai-codex", "subscription", "saved-model", ""),
            (
                "openai-codex",
                "api_key",
                "configured-model",
                "warning: session OpenAI auth mode subscription does not match configured api_key; continuing with openai model configured-model\n",
            ),
            ("openai", "api_key", "saved-model", ""),
            (
                "openai",
                "subscription",
                "configured-model",
                "warning: session OpenAI auth mode api_key does not match configured subscription; continuing with openai model configured-model\n",
            ),
        ] {
            let cfg = config(&format!(
                "provider: openai\nmodel: configured-model\nopenai_auth: {configured_auth}\n"
            ));
            let warnings = Buffer::default();
            let (provider, model) =
                session_backend(&cfg, &meta(saved, "saved-model"), &warnings.output());
            assert_eq!((provider.as_str(), model.as_str()), ("openai", want_model));
            assert_eq!(warnings.text(), want_warning);
        }
    }

    // Go: TestSessionBackend_FallsBackWhenSavedProviderCredentialsAreMissing
    #[test]
    fn falls_back_when_saved_provider_credentials_are_missing() {
        let _env = Env::new();
        let cfg = config("provider: anthropic\nmodel: claude-opus-4-8\n");
        let warnings = Buffer::default();
        assert_eq!(
            session_backend(&cfg, &meta("openai", "gpt-5-codex"), &warnings.output()),
            ("anthropic".to_string(), "claude-opus-4-8".to_string())
        );
        assert_eq!(
            warnings.text(),
            "warning: session provider openai is not configured; continuing with anthropic model claude-opus-4-8\n"
        );
    }

    // Go: TestSessionBackend_RestoresSavedProviderWhenCredentialIsConfigured
    #[test]
    fn restores_saved_provider_when_credential_is_configured() {
        let _env = Env::new();
        std::env::set_var("OPENAI_API_KEY", "sk-test");
        let cfg = config("provider: anthropic\nmodel: claude-opus-4-8\n");
        assert_eq!(
            session_backend(&cfg, &meta("openai", "gpt-5.2"), &discard()),
            ("openai".to_string(), "gpt-5.2".to_string())
        );
    }

    // Go: TestSessionBackend_FallsBackForLegacySessionsWithoutProvider
    #[test]
    fn falls_back_for_legacy_sessions_without_provider() {
        let _env = Env::new();
        let cfg = config("provider: anthropic\nmodel: claude-opus-4-8\n");
        assert_eq!(
            session_backend(&cfg, &meta("", "gpt-4o"), &discard()),
            ("anthropic".to_string(), "claude-opus-4-8".to_string())
        );
    }

    #[test]
    fn adapter_names_map_to_stable_ids() {
        assert_eq!(session_provider_id("openai-codex"), "openai");
        assert_eq!(session_provider_id("google"), "google");
        assert_eq!(adapter_openai_auth("openai-codex"), "subscription");
        assert_eq!(adapter_openai_auth("openai"), "api_key");
        assert_eq!(adapter_openai_auth("anthropic"), "");
    }
}
