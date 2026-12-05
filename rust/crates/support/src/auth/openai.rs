//! The OpenAI device-code login and token refresh flows.
//!
//! The client id and endpoints match the public Codex CLI flow; the
//! subscription backend only accepts tokens minted this way.

use super::{Credentials, Error};
use crate::gofmt;
use crate::timestamp::Timestamp;
use neo_base::Ctx;
use serde::Deserialize;
use std::time::Duration;

pub(super) const OPENAI_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const OPENAI_AUTH_BASE: &str = "https://auth.openai.com";

/// The namespaced claim in the access token that carries the ChatGPT account
/// id required by the subscription backend.
const JWT_AUTH_CLAIM: &str = "https://api.openai.com/auth";

const DEFAULT_DEVICE_POLL_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const DEFAULT_HTTP_TIMEOUT: Duration = Duration::from_secs(30);

/// The URLs of the login flow. [`Endpoints::openai`] is production;
/// [`Endpoints::with_base`] points every URL at another origin so tests can
/// run against a local server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoints {
    /// POST: request a device code.
    pub user_code_url: String,
    /// POST: poll for the user's approval.
    pub device_token_url: String,
    /// Shown to the user: where to enter the code.
    pub device_verify_url: String,
    /// The redirect URI sent with the code exchange.
    pub device_redirect: String,
    /// POST: exchange a code or refresh token for credentials.
    pub token_url: String,
}

impl Endpoints {
    /// The production endpoints on `https://auth.openai.com`.
    pub fn openai() -> Endpoints {
        Endpoints::with_base(OPENAI_AUTH_BASE)
    }

    /// The same paths on another origin, for example `http://127.0.0.1:4010`.
    pub fn with_base(base: &str) -> Endpoints {
        let base = base.trim_end_matches('/');
        Endpoints {
            user_code_url: format!("{base}/api/accounts/deviceauth/usercode"),
            device_token_url: format!("{base}/api/accounts/deviceauth/token"),
            device_verify_url: format!("{base}/codex/device"),
            device_redirect: format!("{base}/deviceauth/callback"),
            token_url: format!("{base}/oauth/token"),
        }
    }
}

impl Default for Endpoints {
    fn default() -> Self {
        Endpoints::openai()
    }
}

/// Called once with the verification URL and the user code.
pub type OnDeviceCode = Box<dyn FnOnce(&str, &str) + Send>;

/// Configures the interactive OpenAI login flow.
#[derive(Default)]
pub struct LoginOptions {
    /// Invoked once with the URL and code the user must enter in a browser.
    pub on_device_code: Option<OnDeviceCode>,
    /// Overrides the HTTP client (tests). The default has a 30 s timeout and
    /// honours the system proxy settings and trust roots.
    pub http_client: Option<reqwest::Client>,
    /// Bounds the wait for approval. `None` or zero means 15 minutes.
    pub timeout: Option<Duration>,
    /// Where the flow runs. Defaults to auth.openai.com.
    pub endpoints: Endpoints,
}

/// Run the Codex device-code flow and return the resulting credentials.
/// Blocks until the browser approval completes, `ctx` ends or the timeout
/// elapses.
pub async fn login_openai(ctx: &Ctx, options: LoginOptions) -> Result<Credentials, Error> {
    let client = http_client(options.http_client.as_ref())?;
    let endpoints = &options.endpoints;
    let code = request_device_code(ctx, &client, endpoints).await?;
    if let Some(on_device_code) = options.on_device_code {
        on_device_code(&code.verification_url, &code.user_code);
    }
    let approved = poll_device_code(
        ctx,
        &client,
        endpoints,
        &code,
        options.timeout.unwrap_or_default(),
    )
    .await?;
    exchange_code(
        ctx,
        &client,
        endpoints,
        &approved.authorization_code,
        &approved.code_verifier,
        &endpoints.device_redirect,
    )
    .await
}

/// Exchange a refresh token for a fresh credential set. A response without a
/// new refresh token keeps the one passed in.
pub async fn refresh_openai(
    ctx: &Ctx,
    client: Option<&reqwest::Client>,
    endpoints: &Endpoints,
    refresh_token: &str,
) -> Result<Credentials, Error> {
    let client = http_client(client)?;
    let form = [
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_token),
        ("client_id", OPENAI_CLIENT_ID),
    ];
    let mut credentials = post_token(ctx, &client, endpoints, &form).await?;
    if credentials.refresh_token.is_empty() {
        credentials.refresh_token = refresh_token.to_string();
    }
    Ok(credentials)
}

pub(super) async fn exchange_code(
    ctx: &Ctx,
    client: &reqwest::Client,
    endpoints: &Endpoints,
    code: &str,
    verifier: &str,
    redirect_uri: &str,
) -> Result<Credentials, Error> {
    let form = [
        ("grant_type", "authorization_code"),
        ("client_id", OPENAI_CLIENT_ID),
        ("code", code),
        ("code_verifier", verifier),
        ("redirect_uri", redirect_uri),
    ];
    post_token(ctx, client, endpoints, &form).await
}

#[derive(Debug)]
pub(super) struct DeviceCode {
    pub(super) verification_url: String,
    pub(super) user_code: String,
    pub(super) device_auth_id: String,
    pub(super) interval: Duration,
}

#[derive(Debug)]
pub(super) struct DeviceToken {
    pub(super) authorization_code: String,
    pub(super) code_verifier: String,
}

/// The polling interval in seconds: a JSON integer or a numeric string.
#[derive(Debug, Default)]
struct PollInterval(i64);

impl<'de> Deserialize<'de> for PollInterval {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error as _;
        match serde_json::Value::deserialize(deserializer)? {
            serde_json::Value::Null => Ok(PollInterval(0)),
            serde_json::Value::Number(n) => n
                .as_i64()
                .map(PollInterval)
                .ok_or_else(|| D::Error::custom(format!("invalid poll interval {n}"))),
            serde_json::Value::String(s) if s.trim().is_empty() => Ok(PollInterval(0)),
            serde_json::Value::String(s) => s
                .trim()
                .parse::<i64>()
                .map(PollInterval)
                .map_err(|e| D::Error::custom(format!("invalid poll interval {s:?}: {e}"))),
            other => Err(D::Error::custom(format!("invalid poll interval {other}"))),
        }
    }
}

async fn request_device_code(
    ctx: &Ctx,
    client: &reqwest::Client,
    endpoints: &Endpoints,
) -> Result<DeviceCode, Error> {
    #[derive(Deserialize)]
    struct Out {
        #[serde(default, deserialize_with = "neo_llm::null_as_default")]
        device_auth_id: String,
        #[serde(default, deserialize_with = "neo_llm::null_as_default")]
        user_code: String,
        #[serde(default, deserialize_with = "neo_llm::null_as_default")]
        usercode: String,
        #[serde(default)]
        interval: PollInterval,
    }
    let request = serde_json::json!({ "client_id": OPENAI_CLIENT_ID });
    let (status, body) = post_json_raw(ctx, client, &endpoints.user_code_url, &request).await?;
    if status >= 400 {
        return Err(Error::new(format!(
            "device-code endpoint {status}: {}",
            String::from_utf8_lossy(&body)
        )));
    }
    let out: Out = serde_json::from_slice(&body).map_err(|e| {
        Error::new(format!(
            "decode device-code response: {e} (body: {})",
            String::from_utf8_lossy(&body)
        ))
    })?;
    let user_code = if out.user_code.is_empty() {
        out.usercode
    } else {
        out.user_code
    };
    if out.device_auth_id.is_empty() || user_code.is_empty() {
        return Err(Error::new(
            "device-code response missing device_auth_id or user_code",
        ));
    }
    let interval = match u64::try_from(out.interval.0) {
        Ok(seconds) if seconds > 0 => Duration::from_secs(seconds),
        _ => Duration::from_secs(5),
    };
    Ok(DeviceCode {
        verification_url: endpoints.device_verify_url.clone(),
        user_code,
        device_auth_id: out.device_auth_id,
        interval,
    })
}

pub(super) async fn poll_device_code(
    ctx: &Ctx,
    client: &reqwest::Client,
    endpoints: &Endpoints,
    code: &DeviceCode,
    timeout: Duration,
) -> Result<DeviceToken, Error> {
    let timeout = if timeout.is_zero() {
        DEFAULT_DEVICE_POLL_TIMEOUT
    } else {
        timeout
    };
    let ctx = ctx.with_timeout(timeout);
    loop {
        if let Some(token) = poll_device_token(&ctx, client, endpoints, code).await? {
            return Ok(token);
        }
        if ctx.sleep(code.interval).await.is_err() {
            return Err(Error::new(format!(
                "device-code login timed out after {}",
                gofmt::duration(timeout)
            )));
        }
    }
}

/// One poll. `None` means the user has not approved yet.
async fn poll_device_token(
    ctx: &Ctx,
    client: &reqwest::Client,
    endpoints: &Endpoints,
    code: &DeviceCode,
) -> Result<Option<DeviceToken>, Error> {
    #[derive(Deserialize)]
    struct Out {
        #[serde(default, deserialize_with = "neo_llm::null_as_default")]
        authorization_code: String,
        #[serde(default, deserialize_with = "neo_llm::null_as_default")]
        code_verifier: String,
    }
    let request = serde_json::json!({
        "device_auth_id": code.device_auth_id,
        "user_code": code.user_code,
    });
    let (status, body) = post_json_raw(ctx, client, &endpoints.device_token_url, &request).await?;
    let text = String::from_utf8_lossy(&body);
    // The endpoint answers 403/404 while the user has not completed the
    // browser approval, so both mean "still pending". A dead device_auth_id
    // therefore also polls until the surrounding timeout; the API gives no
    // way to tell the two apart.
    if status == 403 || status == 404 {
        return Ok(None);
    }
    if status >= 400 {
        return Err(Error::new(format!(
            "device-code token endpoint {status}: {text}"
        )));
    }
    let out: Out = serde_json::from_slice(&body).map_err(|e| {
        Error::new(format!(
            "decode device-code token response: {e} (body: {text})"
        ))
    })?;
    if out.authorization_code.is_empty() || out.code_verifier.is_empty() {
        return Err(Error::new(format!(
            "device-code token response missing authorization_code or code_verifier: {text}"
        )));
    }
    Ok(Some(DeviceToken {
        authorization_code: out.authorization_code,
        code_verifier: out.code_verifier,
    }))
}

async fn post_json_raw(
    ctx: &Ctx,
    client: &reqwest::Client,
    url: &str,
    body: &serde_json::Value,
) -> Result<(u16, Vec<u8>), Error> {
    let request = client
        .post(url)
        .header("Content-Type", "application/json")
        .body(body.to_string());
    send(ctx, url, request).await
}

/// Send a POST and read the whole response, unless `ctx` ends first. Errors
/// read like Go's: `Post "<url>": <cause>`.
async fn send(
    ctx: &Ctx,
    url: &str,
    request: reqwest::RequestBuilder,
) -> Result<(u16, Vec<u8>), Error> {
    let exchange = async {
        let response = request.send().await?;
        let status = response.status().as_u16();
        // Like Go, a body that fails mid-read is used as far as it got.
        let body = response
            .bytes()
            .await
            .map(|b| b.to_vec())
            .unwrap_or_default();
        Ok::<_, reqwest::Error>((status, body))
    };
    match ctx.run(exchange).await {
        Ok(Ok(result)) => Ok(result),
        Ok(Err(err)) => Err(Error::new(format!(
            "Post {}: {}",
            gofmt::quote(url),
            error_chain(&err.without_url())
        ))),
        Err(ended) => Err(Error::new(format!("Post {}: {ended}", gofmt::quote(url)))),
    }
}

fn error_chain(err: &dyn std::error::Error) -> String {
    let mut parts = vec![err.to_string()];
    let mut source = err.source();
    while let Some(cause) = source {
        let text = cause.to_string();
        if parts.last() != Some(&text) {
            parts.push(text);
        }
        source = cause.source();
    }
    parts.join(": ")
}

async fn post_token(
    ctx: &Ctx,
    client: &reqwest::Client,
    endpoints: &Endpoints,
    form: &[(&str, &str)],
) -> Result<Credentials, Error> {
    #[derive(Deserialize)]
    struct TokenResponse {
        #[serde(default, deserialize_with = "neo_llm::null_as_default")]
        access_token: String,
        #[serde(default, deserialize_with = "neo_llm::null_as_default")]
        refresh_token: String,
        #[serde(default, deserialize_with = "neo_llm::null_as_default")]
        expires_in: i64,
    }
    let request = client
        .post(&endpoints.token_url)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(form_encode(form));
    let (status, body) = send(ctx, &endpoints.token_url, request).await?;
    let text = String::from_utf8_lossy(&body);
    if status >= 400 {
        if status == 400 || status == 401 {
            // invalid_grant and friends: the stored token is no good. Anything
            // else (5xx, 429) may be transient and is left retryable.
            return Err(Error::login_required(format!(
                "openai token endpoint {status}: {text}; "
            )));
        }
        return Err(Error::new(format!(
            "openai token endpoint {status}: {text}"
        )));
    }
    let response: TokenResponse = serde_json::from_slice(&body)
        .map_err(|e| Error::new(format!("decode token response: {e} (body: {text})")))?;
    if response.access_token.is_empty() {
        return Err(Error::new(format!(
            "token response missing access_token: {text}"
        )));
    }
    let account_id = account_id_from_token(&response.access_token)?;
    let now = Timestamp::now();
    let expires_at = match u64::try_from(response.expires_in) {
        Ok(seconds) => now.plus(Duration::from_secs(seconds)),
        Err(_) => now.minus(Duration::from_secs(response.expires_in.unsigned_abs())),
    };
    Ok(Credentials {
        access_token: response.access_token,
        refresh_token: response.refresh_token,
        expires_at,
        account_id,
    })
}

/// `url.Values.Encode()`: keys sorted, values query-escaped (space as `+`).
pub(super) fn form_encode(form: &[(&str, &str)]) -> String {
    fn escape(text: &str, out: &mut String) {
        for b in text.bytes() {
            match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                    out.push(b as char);
                }
                b' ' => out.push('+'),
                other => out.push_str(&format!("%{other:02X}")),
            }
        }
    }
    let mut pairs: Vec<&(&str, &str)> = form.iter().collect();
    pairs.sort_by_key(|(key, _)| *key);
    let mut out = String::new();
    for (key, value) in pairs {
        if !out.is_empty() {
            out.push('&');
        }
        escape(key, &mut out);
        out.push('=');
        escape(value, &mut out);
    }
    out
}

/// The `chatgpt_account_id` claim of an access token's JWT payload. The
/// subscription backend requires it as the `chatgpt-account-id` header.
pub fn account_id_from_token(token: &str) -> Result<String, Error> {
    #[derive(Default, Deserialize)]
    struct AuthClaim {
        #[serde(default, deserialize_with = "neo_llm::null_as_default")]
        chatgpt_account_id: String,
    }
    #[derive(Deserialize)]
    struct Claims {
        #[serde(
            rename = "https://api.openai.com/auth",
            default,
            deserialize_with = "neo_llm::null_as_default"
        )]
        auth: AuthClaim,
    }
    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() != 3 {
        return Err(Error::new("access token is not a JWT"));
    }
    let payload = base64_raw_url_decode(parts[1].trim_end_matches('=')).map_err(|at| {
        Error::new(format!(
            "decode token payload: illegal base64 data at input byte {at}"
        ))
    })?;
    let claims: Claims = serde_json::from_slice(&payload)
        .map_err(|e| Error::new(format!("parse token claims: {e}")))?;
    if claims.auth.chatgpt_account_id.is_empty() {
        return Err(Error::new(format!(
            "token missing {JWT_AUTH_CLAIM}.chatgpt_account_id claim"
        )));
    }
    Ok(claims.auth.chatgpt_account_id)
}

/// Unpadded URL-safe base64 (Go: `base64.RawURLEncoding`). The error is the
/// offset of the first byte that cannot be decoded.
fn base64_raw_url_decode(input: &str) -> Result<Vec<u8>, usize> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    let (mut buffer, mut bits) = (0u32, 0u32);
    for (i, b) in bytes.iter().enumerate() {
        let value = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'-' => 62,
            b'_' => 63,
            _ => return Err(i),
        };
        buffer = (buffer << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
            buffer &= (1 << bits) - 1;
        }
    }
    // A single leftover character carries fewer than eight bits: truncated.
    if bytes.len() % 4 == 1 {
        return Err(bytes.len());
    }
    Ok(out)
}

/// The caller's client, or one like Go's `&http.Client{Timeout: 30s}`: system
/// proxy settings (`HTTPS_PROXY`) and native trust roots (`SSL_CERT_FILE`).
fn http_client(client: Option<&reqwest::Client>) -> Result<reqwest::Client, Error> {
    match client {
        Some(client) => Ok(client.clone()),
        None => reqwest::Client::builder()
            .timeout(DEFAULT_HTTP_TIMEOUT)
            .build()
            .map_err(|e| Error::new(format!("create HTTP client: {}", error_chain(&e)))),
    }
}
