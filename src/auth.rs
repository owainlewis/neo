use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, watch};
use uuid::Uuid;

use crate::{NeoError, Result};

pub const AGENT_NAME: &str = "Neo";
pub const DYNAMIC_CLIENT_ID: &str = "dynamic_agent_client";
pub const OPENAI_API_BASE: &str = "https://api.openai.com/v1";
pub const PLAN_SCOPE: &str = "chatgpt.tokens.use.direct";
pub const SCOPE: &str =
    "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
pub const CALLBACK_PATH: &str = "/auth/callback";
pub const DEFAULT_PORT: u16 = 1455;
pub const USAGE_URL: &str = "https://chatgpt.com/settings/usage";
const REFRESH_MARGIN_S: f64 = 300.0;

const TERMINAL_REFRESH_ERRORS: &[&str] = &[
    "invalid_grant",
    "invalid_refresh_token",
    "token_expired",
    "refresh_token_expired",
    "refresh_token_invalidated",
    "refresh_token_reused",
];

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AuthFile {
    pub active: Option<String>,
    #[serde(default)]
    pub accounts: BTreeMap<String, ChatGptAccount>,
    #[serde(default)]
    pub api_keys: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ChatGptAccount {
    pub subject: String,
    pub email: Option<String>,
    pub issuer: Option<String>,
    pub client_id: String,
    pub ext_agent_host_id: String,
    pub access_token: Option<String>,
    pub refresh_token: Option<String>,
    pub id_token: Option<String>,
    pub expires_at: Option<f64>,
    #[serde(default)]
    pub scopes: Vec<String>,
    #[serde(default)]
    pub plan_usage: bool,
}

#[derive(Debug, Clone)]
pub struct AuthStore {
    root: PathBuf,
    refresh_mutex: Arc<Mutex<()>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CredentialKind {
    ChatGpt,
    ApiKey,
    None,
}

impl CredentialKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::ChatGpt => "chatgpt",
            Self::ApiKey => "api_key",
            Self::None => "none",
        }
    }
}

pub fn neo_home() -> PathBuf {
    if let Ok(path) = std::env::var("NEO_HOME")
        && !path.trim().is_empty()
    {
        return PathBuf::from(path);
    }
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home).join(".neo");
    }
    PathBuf::from(".neo")
}

pub fn auth_base() -> String {
    std::env::var("NEO_AUTH_BASE")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "https://auth.openai.com".to_string())
        .trim_end_matches('/')
        .to_string()
}

pub fn now_unix() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn error_code(body: &str) -> Option<String> {
    let val: serde_json::Value = serde_json::from_str(body).ok()?;
    let obj = val.as_object()?;
    if let Some(err) = obj.get("error") {
        if let Some(s) = err.as_str() {
            return Some(s.to_string());
        }
        if let Some(eo) = err.as_object() {
            if let Some(c) = eo.get("code").and_then(|v| v.as_str()) {
                return Some(c.to_string());
            }
            if let Some(t) = eo.get("type").and_then(|v| v.as_str()) {
                return Some(t.to_string());
            }
        }
    }
    obj.get("code")
        .and_then(|v| v.as_str())
        .map(ToString::to_string)
}

fn random_b64url(len: usize) -> Result<String> {
    let mut bytes = vec![0u8; len];
    getrandom::fill(&mut bytes)
        .map_err(|e| NeoError::Message(format!("random generation failed: {e}")))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

fn write_private(root: &Path, path: &Path, text: &str) -> Result<()> {
    fs::create_dir_all(root)?;
    let _ = fs::set_permissions(root, fs::Permissions::from_mode(0o700));
    let tmp = crate::session::unique_tmp_path(path);
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    if let Err(err) = f.write_all(text.as_bytes()).and_then(|()| f.sync_all()) {
        let _ = fs::remove_file(&tmp);
        return Err(err.into());
    }
    drop(f);
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(err.into());
    }
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    Ok(())
}

impl AuthStore {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            refresh_mutex: Arc::new(Mutex::new(())),
        }
    }

    pub fn default_store() -> Self {
        Self::new(neo_home())
    }

    pub fn auth_path(&self) -> PathBuf {
        self.root.join("auth.json")
    }

    pub fn load(&self) -> AuthFile {
        fs::read_to_string(self.auth_path())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn load_strict(&self) -> Result<AuthFile> {
        let path = self.auth_path();
        match fs::read_to_string(&path) {
            Ok(raw) => serde_json::from_str(&raw).map_err(|e| {
                NeoError::Message(format!(
                    "failed to parse {}: {e} (fix or remove the file before modifying credentials)",
                    path.display()
                ))
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(AuthFile::default()),
            Err(e) => Err(NeoError::Io(e)),
        }
    }

    pub fn save(&self, data: &AuthFile) -> Result<()> {
        let json = serde_json::to_string_pretty(data)? + "\n";
        write_private(&self.root, &self.auth_path(), &json)
    }

    fn lock_file(&self) -> Result<File> {
        fs::create_dir_all(&self.root)?;
        let f = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .mode(0o600)
            .open(self.root.join("auth.lock"))?;
        f.lock()?;
        Ok(f)
    }

    async fn lock_file_async(&self) -> Result<File> {
        fs::create_dir_all(&self.root)?;
        let f = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .mode(0o600)
            .open(self.root.join("auth.lock"))?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        loop {
            match f.try_lock() {
                Ok(()) => return Ok(f),
                Err(std::fs::TryLockError::WouldBlock) => {
                    if tokio::time::Instant::now() >= deadline {
                        return Err(NeoError::Message("timed out waiting for auth.lock".into()));
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                Err(std::fs::TryLockError::Error(e)) => return Err(NeoError::Io(e)),
            }
        }
    }

    pub fn host_id(&self) -> Result<String> {
        let p = self.root.join("host_id");
        if let Ok(raw) = fs::read_to_string(&p) {
            let trimmed = raw.trim();
            if trimmed.starts_with("urn:uuid:") {
                return Ok(trimmed.to_string());
            }
        }
        let id = format!("urn:uuid:{}", Uuid::new_v4());
        write_private(&self.root, &p, &(id.clone() + "\n"))?;
        Ok(id)
    }

    pub fn active_account(&self) -> Option<ChatGptAccount> {
        let data = self.load();
        let active = data.active?;
        data.accounts.get(&active).cloned()
    }

    pub fn has_chatgpt_login(&self) -> bool {
        self.active_account()
            .is_some_and(|a| a.refresh_token.is_some() && a.plan_usage)
    }

    pub fn resolve_api_key(&self, env_name: &str) -> Option<String> {
        if let Ok(val) = std::env::var(env_name)
            && !val.trim().is_empty()
        {
            return Some(val);
        }
        self.load()
            .api_keys
            .get(env_name)
            .filter(|v| !v.trim().is_empty())
            .cloned()
    }

    pub fn set_api_key(&self, env_name: &str, value: Option<&str>) -> Result<()> {
        let _lock = self.lock_file()?;
        let mut data = self.load_strict()?;
        match value {
            Some(v) => {
                data.api_keys.insert(env_name.to_string(), v.to_string());
            }
            None => {
                data.api_keys.remove(env_name);
            }
        }
        self.save(&data)
    }

    pub fn plan_signs(
        &self,
        provider: &str,
        auth_mode: &str,
        api_base: &str,
        api_key_env: &str,
    ) -> bool {
        if provider != "openai-responses" || api_base.trim_end_matches('/') != OPENAI_API_BASE {
            return false;
        }
        if auth_mode != "auto" {
            return auth_mode == "chatgpt";
        }
        if !api_key_env.is_empty()
            && api_key_env != "OPENAI_API_KEY"
            && self.resolve_api_key(api_key_env).is_some()
        {
            return false;
        }
        self.has_chatgpt_login()
    }

    pub async fn credentials(
        &self,
        client: &reqwest::Client,
        provider: &str,
        auth_mode: &str,
        api_base: &str,
        api_key_env: &str,
        stale_token: Option<&str>,
    ) -> Result<(Option<String>, CredentialKind)> {
        if auth_mode == "chatgpt"
            && (provider != "openai-responses" || api_base.trim_end_matches('/') != OPENAI_API_BASE)
        {
            return Err(NeoError::Message(format!(
                "ChatGPT subscription auth is only allowed for openai-responses at {OPENAI_API_BASE} (got {provider} at {api_base})"
            )));
        }
        if self.plan_signs(provider, auth_mode, api_base, api_key_env) {
            let tok = self.access_token(client, stale_token).await?;
            return Ok((Some(tok), CredentialKind::ChatGpt));
        }
        if auth_mode == "auto" || auth_mode == "api_key" {
            if let Some(key) = self.resolve_api_key(api_key_env) {
                return Ok((Some(key), CredentialKind::ApiKey));
            }
            if auth_mode == "api_key" {
                return Err(NeoError::NeedLogin(format!(
                    "missing API key in ${api_key_env}; export it or run `neo login <provider>`"
                )));
            }
        }
        if auth_mode == "none" {
            return Ok((None, CredentialKind::None));
        }
        Err(NeoError::NeedLogin(format!(
            "no credentials found for {provider}; run `neo login` for ChatGPT or set ${api_key_env}"
        )))
    }

    pub async fn access_token(
        &self,
        client: &reqwest::Client,
        stale_token: Option<&str>,
    ) -> Result<String> {
        self.access_token_at(client, stale_token, &auth_base())
            .await
    }

    pub async fn access_token_at(
        &self,
        client: &reqwest::Client,
        stale_token: Option<&str>,
        base: &str,
    ) -> Result<String> {
        let acct = self
            .active_account()
            .filter(|a| a.refresh_token.is_some())
            .ok_or_else(|| {
                NeoError::NeedLogin("not signed in with ChatGPT; run `neo login`".into())
            })?;
        if stale_token.is_none()
            && acct
                .expires_at
                .is_some_and(|exp| exp - REFRESH_MARGIN_S > now_unix())
            && let Some(tok) = acct.access_token
        {
            return Ok(tok);
        }
        let _inproc = self.refresh_mutex.lock().await;
        let _lock = self.lock_file_async().await?;
        let mut data = self.load_strict()?;
        let active_key = data
            .active
            .clone()
            .ok_or_else(|| NeoError::NeedLogin("not signed in with ChatGPT".into()))?;
        let acct = data
            .accounts
            .get_mut(&active_key)
            .ok_or_else(|| NeoError::NeedLogin("not signed in with ChatGPT".into()))?;
        let refresh = acct
            .refresh_token
            .clone()
            .ok_or_else(|| NeoError::NeedLogin("not signed in with ChatGPT".into()))?;
        let fresh = acct
            .expires_at
            .is_some_and(|exp| exp - REFRESH_MARGIN_S > now_unix());
        if fresh
            && (stale_token.is_none() || acct.access_token.as_deref() != stale_token)
            && let Some(tok) = acct.access_token.clone()
        {
            return Ok(tok);
        }

        let url = format!("{}/api/accounts/oauth/token", base.trim_end_matches('/'));
        let resp = client
            .post(&url)
            .form(&[
                ("grant_type", "refresh_token"),
                ("client_id", acct.client_id.as_str()),
                ("refresh_token", refresh.as_str()),
                ("resource", OPENAI_API_BASE),
            ])
            .timeout(Duration::from_secs(60))
            .send()
            .await?;
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            let code = error_code(&body);
            if code
                .as_deref()
                .is_some_and(|c| TERMINAL_REFRESH_ERRORS.contains(&c))
            {
                clear_tokens(acct);
                self.save(&data)?;
                return Err(NeoError::NeedLogin(format!(
                    "ChatGPT sign-in expired ({}); run `neo login`",
                    code.unwrap_or_default()
                )));
            }
            return Err(NeoError::Message(format!(
                "token refresh failed (HTTP {}): {}",
                status.as_u16(),
                code.unwrap_or(body)
            )));
        }
        let token: TokenResponse = serde_json::from_str(&body)?;
        apply_token_response(acct, &token)?;
        let out = acct.access_token.clone().ok_or_else(|| {
            NeoError::Message("token refresh did not return an access_token".into())
        })?;
        self.save(&data)?;
        Ok(out)
    }

    pub async fn login_chatgpt(
        &self,
        client: &reqwest::Client,
        new_account: bool,
        no_browser: bool,
    ) -> Result<ChatGptAccount> {
        let (_tx, mut rx) = watch::channel(false);
        self.login_chatgpt_cancellable(client, new_account, no_browser, &mut rx)
            .await
    }

    pub async fn login_chatgpt_cancellable(
        &self,
        client: &reqwest::Client,
        new_account: bool,
        no_browser: bool,
        cancel: &mut watch::Receiver<bool>,
    ) -> Result<ChatGptAccount> {
        let host_id = self.host_id()?;
        let existing = if new_account {
            None
        } else {
            self.active_account()
        };
        let reauth = existing.as_ref().is_some_and(|a| !a.client_id.is_empty());
        let client_id = existing
            .as_ref()
            .filter(|_| reauth)
            .map(|a| a.client_id.clone())
            .unwrap_or_else(|| DYNAMIC_CLIENT_ID.to_string());

        let verifier = random_b64url(32)?;
        let state = random_b64url(32)?;
        let nonce = random_b64url(32)?;
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));

        let listener = match TcpListener::bind(("127.0.0.1", DEFAULT_PORT)).await {
            Ok(l) => l,
            Err(_) => TcpListener::bind(("127.0.0.1", 0)).await?,
        };
        let port = listener.local_addr()?.port();
        let redirect_uri = format!("http://127.0.0.1:{port}{CALLBACK_PATH}");

        let mut params = vec![
            ("client_id", client_id.as_str()),
            ("response_type", "code"),
            ("redirect_uri", redirect_uri.as_str()),
            ("scope", SCOPE),
            ("resource", OPENAI_API_BASE),
            ("state", state.as_str()),
            ("nonce", nonce.as_str()),
            ("code_challenge", challenge.as_str()),
            ("code_challenge_method", "S256"),
            ("ext_agent_host_id", host_id.as_str()),
        ];
        let email_hint = existing.as_ref().and_then(|a| a.email.clone());
        if reauth {
            if let Some(ref email) = email_hint {
                params.push(("login_hint", email.as_str()));
            }
        } else {
            params.push(("agent_name_hint", AGENT_NAME));
        }

        let query = encode_query(&params);
        let url = format!("{}/api/accounts/authorize?{query}", auth_base());
        eprintln!("Continue with ChatGPT in your browser:\n{url}");
        if !no_browser {
            open_browser(&url);
        }

        let cb = wait_for_callback(listener, &state, Duration::from_secs(600), cancel).await?;
        if let Some(err) = cb.get("error") {
            return Err(NeoError::Message(format!(
                "ChatGPT sign-in was not completed ({err})"
            )));
        }
        let code = cb
            .get("code")
            .ok_or_else(|| NeoError::Message("callback missing authorization code".into()))?;
        let issued = if reauth {
            if let Some(ret) = cb.get("client_id")
                && ret != &client_id
            {
                return Err(NeoError::Message(
                    "callback returned a different client ID than this registration".into(),
                ));
            }
            client_id.clone()
        } else {
            cb.get("client_id")
                .filter(|c| !c.is_empty() && c.as_str() != DYNAMIC_CLIENT_ID)
                .cloned()
                .ok_or_else(|| {
                    NeoError::Message(
                        "registration incomplete: callback missing issued client_id".into(),
                    )
                })?
        };

        let tok_url = format!("{}/api/accounts/oauth/token", auth_base());
        let resp = client
            .post(&tok_url)
            .form(&[
                ("grant_type", "authorization_code"),
                ("client_id", issued.as_str()),
                ("code", code.as_str()),
                ("code_verifier", verifier.as_str()),
                ("redirect_uri", redirect_uri.as_str()),
                ("resource", OPENAI_API_BASE),
            ])
            .timeout(Duration::from_secs(60))
            .send()
            .await?;
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(NeoError::Message(format!(
                "code exchange failed (HTTP {}): {}",
                status.as_u16(),
                error_code(&body).unwrap_or(body)
            )));
        }
        let token: TokenResponse = serde_json::from_str(&body)?;
        let id_token = token
            .id_token
            .as_deref()
            .ok_or_else(|| NeoError::Message("token response missing id_token".into()))?;
        let claims = verify_id_token_claims(id_token, &issued, &nonce)?;
        if reauth
            && let Some(prev) = existing.as_ref()
            && !prev.subject.is_empty()
            && claims.sub != prev.subject
        {
            return Err(NeoError::Message(
                "signed in as a different account; re-run with `--new-account`".into(),
            ));
        }

        let _inproc = self.refresh_mutex.lock().await;
        let _lock = self.lock_file_async().await?;
        let mut data = self.load_strict()?;
        let acct = data
            .accounts
            .entry(claims.sub.clone())
            .or_insert_with(|| ChatGptAccount {
                subject: claims.sub.clone(),
                client_id: issued.clone(),
                ext_agent_host_id: host_id.clone(),
                ..ChatGptAccount::default()
            });
        acct.email = claims.email;
        acct.issuer = Some(claims.iss);
        acct.client_id = issued;
        acct.ext_agent_host_id = host_id;
        apply_token_response(acct, &token)?;
        let saved = acct.clone();
        data.active = Some(claims.sub);
        self.save(&data)?;
        Ok(saved)
    }

    pub async fn logout_chatgpt(&self, client: &reqwest::Client) -> Result<bool> {
        self.logout_chatgpt_at(client, &auth_base()).await
    }

    pub async fn logout_chatgpt_at(&self, client: &reqwest::Client, base: &str) -> Result<bool> {
        let initial = self.load_strict()?;
        let Some(active) = initial.active.clone() else {
            return Ok(true);
        };
        let Some(acct) = initial.accounts.get(&active) else {
            return Ok(true);
        };
        let Some(refresh) = acct.refresh_token.clone() else {
            return Ok(true);
        };
        let client_id = acct.client_id.clone();

        // Perform OIDC discovery and revocation outside the cross-process file lock,
        // and only send the refresh token to a revocation endpoint on the same origin as base.
        let mut revoked = false;
        let base = base.trim_end_matches('/');
        let oidc_url = format!("{base}/.well-known/openid-configuration");
        if let Ok(resp) = client
            .get(&oidc_url)
            .timeout(Duration::from_secs(15))
            .send()
            .await
            && let Ok(val) = resp.json::<serde_json::Value>().await
            && let Some(ep) = val.get("revocation_endpoint").and_then(|v| v.as_str())
            && same_origin(base, ep)
            && let Ok(r) = client
                .post(ep)
                .form(&[
                    ("token", refresh.as_str()),
                    ("token_type_hint", "refresh_token"),
                    ("client_id", client_id.as_str()),
                ])
                .timeout(Duration::from_secs(15))
                .send()
                .await
            && r.status().is_success()
        {
            revoked = true;
        }

        let _inproc = self.refresh_mutex.lock().await;
        let _lock = self.lock_file_async().await?;
        let mut data = self.load_strict()?;
        if let Some(acct_mut) = data.accounts.get_mut(&active) {
            clear_tokens(acct_mut);
            self.save(&data)?;
        }
        Ok(revoked)
    }
}

pub fn same_origin(base: &str, candidate: &str) -> bool {
    let (Ok(a), Ok(b)) = (reqwest::Url::parse(base), reqwest::Url::parse(candidate)) else {
        return false;
    };
    a.scheme() == b.scheme()
        && a.host_str().is_some()
        && a.host_str() == b.host_str()
        && a.port_or_known_default() == b.port_or_known_default()
}

#[derive(Debug, Deserialize)]
struct TokenResponse {
    access_token: Option<String>,
    refresh_token: Option<String>,
    id_token: Option<String>,
    expires_in: Option<f64>,
    scope: Option<String>,
}

struct IdClaims {
    sub: String,
    iss: String,
    email: Option<String>,
}

fn clear_tokens(acct: &mut ChatGptAccount) {
    acct.access_token = None;
    acct.refresh_token = None;
    acct.id_token = None;
    acct.expires_at = None;
}

fn apply_token_response(acct: &mut ChatGptAccount, tok: &TokenResponse) -> Result<()> {
    let access = tok
        .access_token
        .clone()
        .ok_or_else(|| NeoError::Message("token response missing access_token".into()))?;
    let refresh = tok
        .refresh_token
        .clone()
        .ok_or_else(|| NeoError::Message("token response missing refresh_token".into()))?;
    let expires_in = tok
        .expires_in
        .ok_or_else(|| NeoError::Message("token response missing expires_in".into()))?;
    let scopes: Vec<String> = tok
        .scope
        .as_deref()
        .map(|s| s.split_whitespace().map(ToString::to_string).collect())
        .filter(|v: &Vec<String>| !v.is_empty())
        .unwrap_or_else(|| acct.scopes.clone());
    acct.access_token = Some(access);
    acct.refresh_token = Some(refresh);
    if let Some(id) = &tok.id_token {
        acct.id_token = Some(id.clone());
    }
    acct.expires_at = Some(now_unix() + expires_in);
    acct.plan_usage = scopes.iter().any(|s| s == PLAN_SCOPE);
    acct.scopes = scopes;
    Ok(())
}

fn verify_id_token_claims(id_token: &str, client_id: &str, nonce: &str) -> Result<IdClaims> {
    let payload_b64 = id_token
        .split('.')
        .nth(1)
        .ok_or_else(|| NeoError::Message("malformed ID token".into()))?;
    let raw = URL_SAFE_NO_PAD
        .decode(payload_b64)
        .map_err(|e| NeoError::Message(format!("malformed ID token payload: {e}")))?;
    let claims: serde_json::Value = serde_json::from_slice(&raw)?;
    let iss = claims
        .get("iss")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    if iss != auth_base() {
        return Err(NeoError::Message("ID token issuer mismatch".into()));
    }
    let aud_ok = match claims.get("aud") {
        Some(serde_json::Value::String(s)) => s == client_id,
        Some(serde_json::Value::Array(arr)) => arr.iter().any(|v| v.as_str() == Some(client_id)),
        _ => false,
    };
    if !aud_ok {
        return Err(NeoError::Message("ID token audience mismatch".into()));
    }
    let exp = claims.get("exp").and_then(|v| v.as_f64()).unwrap_or(0.0);
    if exp < now_unix() - 60.0 {
        return Err(NeoError::Message("ID token has expired".into()));
    }
    if claims.get("nonce").and_then(|v| v.as_str()) != Some(nonce) {
        return Err(NeoError::Message("ID token nonce mismatch".into()));
    }
    let sub = claims
        .get("sub")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| NeoError::Message("ID token missing subject".into()))?
        .to_string();
    let email = claims
        .get("email")
        .and_then(|v| v.as_str())
        .map(ToString::to_string);
    Ok(IdClaims {
        sub,
        iss: iss.to_string(),
        email,
    })
}

async fn wait_for_callback(
    listener: TcpListener,
    expected_state: &str,
    timeout: Duration,
    cancel: &mut watch::Receiver<bool>,
) -> Result<BTreeMap<String, String>> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if *cancel.borrow() {
            return Err(NeoError::Cancelled);
        }
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        if rem.is_zero() {
            return Err(NeoError::Message(
                "timed out waiting for browser sign-in".into(),
            ));
        }
        let (mut stream, _) = tokio::select! {
            res = tokio::time::timeout(rem, listener.accept()) => {
                res.map_err(|_| NeoError::Message("timed out waiting for browser sign-in".into()))??
            }
            changed = cancel.changed() => {
                if changed.is_ok() && *cancel.borrow() {
                    return Err(NeoError::Cancelled);
                }
                continue;
            }
        };
        let read_rem = deadline
            .saturating_duration_since(tokio::time::Instant::now())
            .min(Duration::from_secs(15));
        let mut buf = [0u8; 8192];
        let n = match tokio::time::timeout(read_rem, stream.read(&mut buf)).await {
            Ok(Ok(n)) => n,
            _ => continue,
        };
        let req = String::from_utf8_lossy(&buf[..n]);
        let target = req
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .unwrap_or("/");
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        if path != CALLBACK_PATH {
            write_http(&mut stream, 404, "Not found.").await;
            continue;
        }
        let params = decode_query(query);
        if params.get("state").map(String::as_str) != Some(expected_state) {
            write_http(
                &mut stream,
                400,
                "Sign-in link does not match pending Neo login.",
            )
            .await;
            continue;
        }
        if params.contains_key("error") {
            write_http(
                &mut stream,
                400,
                "ChatGPT was not connected. You can close this tab.",
            )
            .await;
        } else {
            write_http(
                &mut stream,
                200,
                "Signed in to Neo. You can close this tab and return to your terminal.",
            )
            .await;
        }
        return Ok(params);
    }
}

async fn write_http(stream: &mut tokio::net::TcpStream, status: u16, msg: &str) {
    let body = format!(
        "<!doctype html><meta charset=utf-8><title>Neo</title><body style='font-family:system-ui;padding:3em'><p>{msg}</p></body>"
    );
    let reason = if status == 200 { "OK" } else { "Error" };
    let resp = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes()).await;
}

fn open_browser(url: &str) {
    #[cfg(target_os = "macos")]
    let cmd = "open";
    #[cfg(not(target_os = "macos"))]
    let cmd = "xdg-open";
    let _ = std::process::Command::new(cmd)
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

fn encode_query(params: &[(&str, &str)]) -> String {
    params
        .iter()
        .map(|(k, v)| format!("{}={}", pct_encode(k), pct_encode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

fn pct_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn decode_query(q: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for pair in q.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        map.insert(pct_decode(k), pct_decode(v));
    }
    map
}

fn pct_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
        } else if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(val) = u8::from_str_radix(hex, 16)
        {
            out.push(val);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}
