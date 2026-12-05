//! OpenRouter: the Chat Completions adapter pointed at openrouter.ai, plus the
//! public model catalogue. Port of `internal/llm/openrouter`.

use std::time::Duration;

use neo_base::Ctx;
use neo_llm::{api_key_from_env, null_as_default, Error};
use serde::Deserialize;

use crate::chatcompletions;
use crate::retry;

pub const DEFAULT_ENDPOINT: &str = "https://openrouter.ai/api/v1/chat/completions";
pub const DEFAULT_MODEL: &str = "anthropic/claude-sonnet-5";
/// OpenRouter's live model catalogue. It is public (no API key required), so
/// a model picker can populate even before a key is set.
pub const MODELS_ENDPOINT: &str = "https://openrouter.ai/api/v1/models";
const API_KEY_URL: &str = "https://openrouter.ai/keys";

/// How long the catalogue fetch may take in total.
const MODELS_TIMEOUT: Duration = Duration::from_secs(10);

/// An OpenRouter provider with the given key.
pub fn new(api_key: impl Into<String>) -> Result<chatcompletions::Client, Error> {
    Ok(chatcompletions::Client {
        provider_name: "openrouter".to_string(),
        api_key: api_key.into(),
        endpoint: DEFAULT_ENDPOINT.to_string(),
        default_model: DEFAULT_MODEL.to_string(),
        http: retry::new_http_client()?,
        max_retries: 4,
        base_delay: Duration::from_millis(500),
    })
}

/// An OpenRouter provider keyed from `OPENROUTER_API_KEY`, or the error that
/// explains how to set one.
pub fn from_env() -> Result<chatcompletions::Client, Error> {
    new(api_key_from_env("OPENROUTER_API_KEY", API_KEY_URL)?)
}

/// One entry from OpenRouter's live model catalogue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Model {
    pub id: String,
    pub name: String,
    pub description: String,
}

/// Fetch the live model catalogue from OpenRouter's public endpoint. It is
/// the source of truth for available model ids (names move fast, so prefer
/// this over any hardcoded list). Results are sorted by id for a stable order.
///
/// `http` may be `None`, in which case the shared client is used. Either way
/// the fetch is given ten seconds in total.
pub async fn models(ctx: &Ctx, http: Option<&reqwest::Client>) -> Result<Vec<Model>, Error> {
    models_from(ctx, http, MODELS_ENDPOINT).await
}

/// [`models`] against another endpoint (tests, compatible gateways).
pub async fn models_from(
    ctx: &Ctx,
    http: Option<&reqwest::Client>,
    endpoint: &str,
) -> Result<Vec<Model>, Error> {
    let shared;
    let http = match http {
        Some(http) => http,
        None => {
            shared = retry::new_http_client()
                .map_err(|e| Error::Message(format!("openrouter models: {e}")))?;
            &shared
        }
    };
    let ctx = ctx.with_timeout(MODELS_TIMEOUT);
    match ctx.run(fetch_models(http, endpoint)).await {
        Ok(result) => result,
        Err(ended) => Err(Error::Message(format!(
            "openrouter models: Get \"{endpoint}\": {ended}"
        ))),
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Catalogue {
    #[serde(deserialize_with = "null_as_default")]
    data: Vec<CatalogueModel>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct CatalogueModel {
    #[serde(deserialize_with = "null_as_default")]
    id: String,
    #[serde(deserialize_with = "null_as_default")]
    name: String,
    #[serde(deserialize_with = "null_as_default")]
    description: String,
}

async fn fetch_models(http: &reqwest::Client, endpoint: &str) -> Result<Vec<Model>, Error> {
    let fail = |detail: String| Error::Message(format!("openrouter models: {detail}"));
    let mut request = http.get(endpoint);
    // The endpoint is public; include the key if present for higher rate limits.
    let key = std::env::var("OPENROUTER_API_KEY").unwrap_or_default();
    if !key.is_empty() {
        request = request.header("Authorization", format!("Bearer {key}"));
    }
    let mut response = retry::send(request)
        .await
        .map_err(|e| fail(e.to_string().replacen("Post ", "Get ", 1)))?;
    let status = response.status();
    if status != reqwest::StatusCode::OK {
        return Err(fail(
            format!(
                "unexpected status {} {}",
                status.as_u16(),
                status.canonical_reason().unwrap_or_default()
            )
            .trim_end()
            .to_string(),
        ));
    }
    let body = retry::read_all_idle(&mut response, retry::IDLE_TIMEOUT)
        .await
        .map_err(|e| fail(format!("decode: {e}")))?;
    let catalogue = serde_json::from_slice::<Option<Catalogue>>(&body)
        .map_err(|e| fail(format!("decode: {e}")))?
        .unwrap_or_default();
    let mut models: Vec<Model> = catalogue
        .data
        .into_iter()
        .filter(|m| !m.id.is_empty())
        .map(|m| Model {
            id: m.id,
            name: m.name,
            description: m.description,
        })
        .collect();
    models.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(models)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testserver::{env_lock, test_http_client, Reply, TestServer};
    use neo_llm::Provider;

    // Go: TestNewRequiresAPIKey
    #[test]
    fn requires_api_key() {
        let _guard = env_lock();
        std::env::set_var("OPENROUTER_API_KEY", "");
        let err = from_env().unwrap_err().to_string();
        std::env::remove_var("OPENROUTER_API_KEY");
        assert_eq!(
            err,
            "OPENROUTER_API_KEY is not set. Create an API key at https://openrouter.ai/keys, then export it with `export OPENROUTER_API_KEY=\"your-api-key\"`. Run `neo doctor` to check your setup"
        );
    }

    // Go: TestNewUsesOpenRouterDefaults
    #[test]
    fn uses_openrouter_defaults() {
        let _guard = env_lock();
        std::env::set_var("OPENROUTER_API_KEY", "secret");
        let client = from_env();
        std::env::remove_var("OPENROUTER_API_KEY");
        let client = client.unwrap();
        assert_eq!(client.name(), "openrouter");
        assert_eq!(client.api_key, "secret");
        assert_eq!(
            client.endpoint,
            "https://openrouter.ai/api/v1/chat/completions"
        );
        assert_eq!(client.default_model, "anthropic/claude-sonnet-5");
        assert_eq!(
            (client.max_retries, client.base_delay),
            (4, Duration::from_millis(500))
        );
    }

    // Go: TestModelsFetchesAndSortsCatalogue
    #[tokio::test]
    async fn models_fetches_and_sorts_catalogue() {
        let server = TestServer::start(|_| {
            Reply::text(
                200,
                r#"{"data":[
                    {"id":"z/model","name":"Z","description":"last"},
                    {"id":"a/model","name":"A","description":"first"},
                    {"id":"","name":"skip me"},
                    {"id":"m/model","name":null}
                ]}"#,
            )
            .header("Content-Type", "application/json")
        })
        .await;
        let endpoint = format!("{}/api/v1/models", server.url());
        let models = models_from(&Ctx::background(), Some(&test_http_client()), &endpoint)
            .await
            .unwrap();
        let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(
            ids,
            ["a/model", "m/model", "z/model"],
            "sorted, blank id dropped"
        );
        assert_eq!(
            models[0],
            Model {
                id: "a/model".into(),
                name: "A".into(),
                description: "first".into()
            }
        );
        let request = &server.requests()[0];
        assert_eq!(
            (request.method.as_str(), request.path.as_str()),
            ("GET", "/api/v1/models")
        );
        assert_eq!(MODELS_ENDPOINT, "https://openrouter.ai/api/v1/models");
    }

    // Go: TestModelsErrorsOnNonOKStatus
    #[tokio::test]
    async fn models_errors_on_non_ok_status() {
        let server = TestServer::start(|_| Reply::text(500, "")).await;
        let err = models_from(&Ctx::background(), Some(&test_http_client()), &server.url())
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "openrouter models: unexpected status 500 Internal Server Error"
        );
    }

    #[tokio::test]
    async fn models_reports_decode_transport_and_cancellation_errors() {
        let http = test_http_client();
        let server = TestServer::start(|_| Reply::text(200, "<html>")).await;
        let err = models_from(&Ctx::background(), Some(&http), &server.url())
            .await
            .unwrap_err()
            .to_string();
        assert!(err.starts_with("openrouter models: decode: "), "{err}");

        let server = TestServer::start(|_| Reply::Disconnect).await;
        let err = models_from(&Ctx::background(), Some(&http), &server.url())
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.starts_with("openrouter models: Get \"http://127.0.0.1:"),
            "{err}"
        );

        let server = TestServer::start(|_| Reply::Stall).await;
        let ctx = Ctx::background().with_timeout(Duration::from_millis(40));
        let err = models_from(&ctx, Some(&http), &server.url())
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            format!(
                "openrouter models: Get \"{}\": context deadline exceeded",
                server.url()
            )
        );
    }
}
