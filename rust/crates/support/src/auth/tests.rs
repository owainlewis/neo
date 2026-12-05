//! Ports of `internal/auth/auth_test.go`, run against a local 127.0.0.1
//! server in place of Go's `httptest`.

use super::openai::{exchange_code, form_encode, poll_device_code, DeviceCode, OPENAI_CLIENT_ID};
use super::*;
use neo_base::Ctx;
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

struct Request {
    path: String,
    content_type: String,
    body: String,
}

impl Request {
    fn json(&self) -> serde_json::Value {
        serde_json::from_str(&self.body).unwrap()
    }

    /// The decoded form fields of an urlencoded body.
    fn form(&self) -> BTreeMap<String, String> {
        fn decode(text: &str) -> String {
            let bytes = text.as_bytes();
            let mut out = Vec::new();
            let mut i = 0;
            while i < bytes.len() {
                match bytes[i] {
                    b'+' => out.push(b' '),
                    b'%' => {
                        let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap();
                        out.push(u8::from_str_radix(hex, 16).unwrap());
                        i += 2;
                    }
                    other => out.push(other),
                }
                i += 1;
            }
            String::from_utf8(out).unwrap()
        }
        self.body
            .split('&')
            .filter(|pair| !pair.is_empty())
            .map(|pair| {
                let (key, value) = pair.split_once('=').unwrap();
                (decode(key), decode(value))
            })
            .collect()
    }
}

/// A minimal HTTP/1.1 server on 127.0.0.1 answering every request with the
/// handler's `(status, body)`. It serves until the test process exits.
fn serve(handler: impl Fn(&Request) -> (u16, String) + Send + 'static) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
                continue;
            }
            let path = request_line.split(' ').nth(1).unwrap_or("/").to_string();
            let mut content_length = 0;
            let mut content_type = String::new();
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let line = line.trim_end();
                if line.is_empty() {
                    break;
                }
                if let Some((name, value)) = line.split_once(':') {
                    match name.to_ascii_lowercase().as_str() {
                        "content-length" => content_length = value.trim().parse().unwrap(),
                        "content-type" => content_type = value.trim().to_string(),
                        _ => {}
                    }
                }
            }
            let mut body = vec![0; content_length];
            reader.read_exact(&mut body).unwrap();
            let request = Request {
                path,
                content_type,
                body: String::from_utf8(body).unwrap(),
            };
            let (status, body) = handler(&request);
            let _ = write!(
                stream,
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    base
}

/// A client that ignores the sandbox's proxy variables: tests only ever talk
/// to 127.0.0.1.
fn client() -> reqwest::Client {
    reqwest::Client::builder().no_proxy().build().unwrap()
}

fn base64_url(bytes: &[u8]) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n =
            chunk.iter().fold(0u32, |acc, b| (acc << 8) | u32::from(*b)) << (8 * (3 - chunk.len()));
        for i in 0..=chunk.len() {
            out.push(ALPHABET[((n >> (18 - 6 * i)) & 63) as usize] as char);
        }
    }
    out
}

/// A minimal unsigned JWT carrying the account-id claim.
fn craft_jwt(account_id: &str) -> String {
    let payload = serde_json::json!({
        "https://api.openai.com/auth": {"chatgpt_account_id": account_id}
    });
    format!(
        "{}.{}.sig",
        base64_url(br#"{"alg":"none"}"#),
        base64_url(payload.to_string().as_bytes())
    )
}

fn temp_store() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path().join("neo-home").join("auth.json"));
    (dir, store)
}

fn hour() -> Duration {
    Duration::from_secs(3600)
}

// Go: TestAccountIDFromToken
#[test]
fn account_id_from_token_reads_the_claim() {
    assert_eq!(
        account_id_from_token(&craft_jwt("acct_42")).unwrap(),
        "acct_42"
    );
    // Padding on the payload segment is tolerated.
    let padded = craft_jwt("acct_4").replacen(".sig", "==.sig", 1);
    assert_eq!(account_id_from_token(&padded).unwrap(), "acct_4");

    let err = |token: &str| account_id_from_token(token).unwrap_err().to_string();
    assert_eq!(err("not-a-jwt"), "access token is not a JWT");
    assert_eq!(err("a.b.c.d"), "access token is not a JWT");
    assert_eq!(
        err("a.!!.c"),
        "decode token payload: illegal base64 data at input byte 0"
    );
    assert!(err(&format!("a.{}.c", base64_url(b"not json"))).starts_with("parse token claims: "));
    assert_eq!(
        err(&format!("a.{}.c", base64_url(b"{}"))),
        "token missing https://api.openai.com/auth.chatgpt_account_id claim"
    );
    assert!(!account_id_from_token("not-a-jwt")
        .unwrap_err()
        .is_login_required());
}

// Go: TestExchangeAndRefresh
#[tokio::test]
async fn exchange_and_refresh() {
    let last = Arc::new(Mutex::new((String::new(), BTreeMap::new())));
    let base = serve({
        let last = last.clone();
        move |request| {
            *last.lock().unwrap() = (request.content_type.clone(), request.form());
            let body = serde_json::json!({
                "access_token": craft_jwt("acct_99"),
                "refresh_token": "refresh_2",
                "expires_in": 3600,
            });
            (200, body.to_string())
        }
    });
    let mut endpoints = Endpoints::with_base(&base);
    endpoints.token_url = base.clone();
    let ctx = Ctx::background();

    let before = Timestamp::now();
    let credentials = exchange_code(
        &ctx,
        &client(),
        &endpoints,
        "the-code",
        "the-verifier",
        "https://auth.openai.test/deviceauth/callback",
    )
    .await
    .unwrap();
    assert_eq!(credentials.account_id, "acct_99");
    assert_eq!(credentials.refresh_token, "refresh_2");
    assert_eq!(credentials.access_token, craft_jwt("acct_99"));
    assert!(!credentials.expired(Duration::ZERO));
    assert!(credentials.expires_at >= before.plus(hour()));
    assert!(credentials.expires_at <= Timestamp::now().plus(hour()));
    let (content_type, form) = last.lock().unwrap().clone();
    assert_eq!(content_type, "application/x-www-form-urlencoded");
    let want: BTreeMap<String, String> = [
        ("grant_type", "authorization_code"),
        ("client_id", OPENAI_CLIENT_ID),
        ("code", "the-code"),
        ("code_verifier", "the-verifier"),
        (
            "redirect_uri",
            "https://auth.openai.test/deviceauth/callback",
        ),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    assert_eq!(form, want);

    // Refresh without a new refresh_token preserves the old one.
    let last2 = Arc::new(Mutex::new(BTreeMap::new()));
    let base2 = serve({
        let last2 = last2.clone();
        move |request| {
            *last2.lock().unwrap() = request.form();
            let body =
                serde_json::json!({"access_token": craft_jwt("acct_99"), "expires_in": 3600});
            (200, body.to_string())
        }
    });
    let mut endpoints = Endpoints::openai();
    endpoints.token_url = base2;
    let refreshed = refresh_openai(&ctx, Some(&client()), &endpoints, "refresh_old")
        .await
        .unwrap();
    assert_eq!(refreshed.refresh_token, "refresh_old");
    let form = last2.lock().unwrap().clone();
    assert_eq!(form["grant_type"], "refresh_token");
    assert_eq!(form["refresh_token"], "refresh_old");
    assert_eq!(form["client_id"], OPENAI_CLIENT_ID);
}

#[test]
fn form_encoding_matches_go_url_values() {
    assert_eq!(
        form_encode(&[("b", "x y&z=1/~"), ("a", "https://h/p?q"), ("c", "é")]),
        "a=https%3A%2F%2Fh%2Fp%3Fq&b=x+y%26z%3D1%2F~&c=%C3%A9"
    );
}

#[test]
fn endpoints_default_to_auth_openai_com() {
    let endpoints = Endpoints::default();
    assert_eq!(
        endpoints.user_code_url,
        "https://auth.openai.com/api/accounts/deviceauth/usercode"
    );
    assert_eq!(
        endpoints.device_token_url,
        "https://auth.openai.com/api/accounts/deviceauth/token"
    );
    assert_eq!(
        endpoints.device_verify_url,
        "https://auth.openai.com/codex/device"
    );
    assert_eq!(
        endpoints.device_redirect,
        "https://auth.openai.com/deviceauth/callback"
    );
    assert_eq!(endpoints.token_url, "https://auth.openai.com/oauth/token");
    assert_eq!(
        Endpoints::with_base("http://127.0.0.1:9/").token_url,
        "http://127.0.0.1:9/oauth/token"
    );
    assert_eq!(PROVIDER_OPENAI_CODEX, "openai-codex");
}

// Go: TestLoginOpenAI_DeviceCodeFlow
#[tokio::test]
async fn login_device_code_flow() {
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let base = serve({
        let seen = seen.clone();
        move |request| {
            seen.lock().unwrap().push(request.path.clone());
            match request.path.as_str() {
                "/api/accounts/deviceauth/usercode" => {
                    assert_eq!(request.content_type, "application/json");
                    assert_eq!(
                        request.json(),
                        serde_json::json!({"client_id": OPENAI_CLIENT_ID})
                    );
                    let body = serde_json::json!({
                        "device_auth_id": "device_1", "user_code": "ABCD-1234", "interval": "1"});
                    (200, body.to_string())
                }
                "/api/accounts/deviceauth/token" => {
                    assert_eq!(
                        request.json(),
                        serde_json::json!({"device_auth_id": "device_1", "user_code": "ABCD-1234"})
                    );
                    let body = serde_json::json!({
                        "authorization_code": "auth_code", "code_verifier": "verifier_1"});
                    (200, body.to_string())
                }
                "/oauth/token" => {
                    let form = request.form();
                    assert_eq!(form["grant_type"], "authorization_code");
                    assert_eq!(form["code"], "auth_code");
                    assert_eq!(form["code_verifier"], "verifier_1");
                    assert_eq!(
                        form["redirect_uri"],
                        "https://auth.openai.test/deviceauth/callback"
                    );
                    let body = serde_json::json!({
                        "access_token": craft_jwt("acct_device"),
                        "refresh_token": "refresh_device",
                        "expires_in": 3600,
                    });
                    (200, body.to_string())
                }
                _ => (404, "not found".to_string()),
            }
        }
    });
    let mut endpoints = Endpoints::with_base(&base);
    endpoints.device_verify_url = "https://auth.openai.test/codex/device".to_string();
    endpoints.device_redirect = "https://auth.openai.test/deviceauth/callback".to_string();

    let prompt = Arc::new(Mutex::new(None));
    let credentials = login_openai(
        &Ctx::background(),
        LoginOptions {
            http_client: Some(client()),
            timeout: Some(Duration::from_secs(1)),
            on_device_code: Some(Box::new({
                let prompt = prompt.clone();
                move |url, code| *prompt.lock().unwrap() = Some((url.to_string(), code.to_string()))
            })),
            endpoints,
        },
    )
    .await
    .unwrap();
    assert_eq!(credentials.account_id, "acct_device");
    assert_eq!(credentials.refresh_token, "refresh_device");
    assert_eq!(
        prompt.lock().unwrap().clone(),
        Some((
            "https://auth.openai.test/codex/device".to_string(),
            "ABCD-1234".to_string()
        ))
    );
    assert_eq!(
        *seen.lock().unwrap(),
        [
            "/api/accounts/deviceauth/usercode",
            "/api/accounts/deviceauth/token",
            "/oauth/token"
        ]
    );
}

#[tokio::test]
async fn device_code_request_failures() {
    let reply = Arc::new(Mutex::new((500u16, "boom".to_string())));
    let base = serve({
        let reply = reply.clone();
        move |_| reply.lock().unwrap().clone()
    });
    let login = || async {
        login_openai(
            &Ctx::background(),
            LoginOptions {
                http_client: Some(client()),
                endpoints: Endpoints::with_base(&base),
                ..LoginOptions::default()
            },
        )
        .await
        .unwrap_err()
        .to_string()
    };
    assert_eq!(login().await, "device-code endpoint 500: boom");
    *reply.lock().unwrap() = (200, r#"{"usercode":"X"}"#.to_string());
    assert_eq!(
        login().await,
        "device-code response missing device_auth_id or user_code"
    );
    *reply.lock().unwrap() = (200, "<html>".to_string());
    let message = login().await;
    assert!(
        message.starts_with("decode device-code response: "),
        "{message}"
    );
    assert!(message.ends_with(" (body: <html>)"), "{message}");
}

// Go: TestPollDeviceCode_WaitsWhilePending
#[tokio::test]
async fn poll_device_code_waits_while_pending() {
    let polls = Arc::new(AtomicUsize::new(0));
    let base = serve({
        let polls = polls.clone();
        move |_| match polls.fetch_add(1, Ordering::SeqCst) {
            0 => (403, "pending".to_string()),
            1 => (404, "pending".to_string()),
            _ => {
                let body = serde_json::json!({
                    "authorization_code": "auth_code", "code_verifier": "verifier_1"});
                (200, body.to_string())
            }
        }
    });
    let mut endpoints = Endpoints::openai();
    endpoints.device_token_url = base;
    let code = DeviceCode {
        verification_url: String::new(),
        device_auth_id: "device_1".to_string(),
        user_code: "ABCD-1234".to_string(),
        interval: Duration::from_millis(1),
    };
    let got = poll_device_code(
        &Ctx::background(),
        &client(),
        &endpoints,
        &code,
        Duration::from_secs(1),
    )
    .await
    .unwrap();
    assert_eq!(got.authorization_code, "auth_code");
    assert_eq!(got.code_verifier, "verifier_1");
    assert_eq!(polls.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn poll_device_code_times_out_and_reports_endpoint_errors() {
    let status = Arc::new(AtomicUsize::new(403));
    let base = serve({
        let status = status.clone();
        move |_| (status.load(Ordering::SeqCst) as u16, "{}".to_string())
    });
    let mut endpoints = Endpoints::openai();
    endpoints.device_token_url = base;
    let code = DeviceCode {
        verification_url: String::new(),
        device_auth_id: "device_1".to_string(),
        user_code: "ABCD-1234".to_string(),
        // Longer than the timeout: the deadline always lands in the wait
        // between polls, never inside a request.
        interval: Duration::from_secs(60),
    };
    let ctx = Ctx::background();
    let http = client();
    let poll = |timeout| poll_device_code(&ctx, &http, &endpoints, &code, timeout);

    let err = poll(Duration::from_millis(500)).await.unwrap_err();
    assert_eq!(err.to_string(), "device-code login timed out after 500ms");
    assert!(!err.is_login_required());

    status.store(500, Ordering::SeqCst);
    assert_eq!(
        poll(Duration::from_secs(1)).await.unwrap_err().to_string(),
        "device-code token endpoint 500: {}"
    );
    status.store(200, Ordering::SeqCst);
    assert_eq!(
        poll(Duration::from_secs(1)).await.unwrap_err().to_string(),
        "device-code token response missing authorization_code or code_verifier: {}"
    );
}

// Go: TestStoreRoundTrip
#[test]
fn store_round_trip() {
    let (_dir, store) = temp_store();
    assert_eq!(store.get("missing").unwrap(), None);
    assert!(!store.path().exists());
    // Deleting from a missing store creates nothing.
    store.delete(PROVIDER_OPENAI_CODEX).unwrap();
    assert!(!store.path().parent().unwrap().exists());

    let credentials = Credentials {
        access_token: "a".into(),
        refresh_token: "r".into(),
        account_id: "acct".into(),
        expires_at: Timestamp::now().plus(hour()),
    };
    store
        .set(PROVIDER_OPENAI_CODEX, credentials.clone())
        .unwrap();

    let mode =
        |path: &std::path::Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(store.path()), 0o600);
    assert_eq!(mode(store.path().parent().unwrap()), 0o700);

    assert_eq!(store.get(PROVIDER_OPENAI_CODEX).unwrap(), Some(credentials));
    store.delete(PROVIDER_OPENAI_CODEX).unwrap();
    assert_eq!(store.get(PROVIDER_OPENAI_CODEX).unwrap(), None);
    assert_eq!(std::fs::read_to_string(store.path()).unwrap(), "{}");
}

/// The file is Go's `json.MarshalIndent` of a map: sorted keys, two-space
/// indent, no trailing newline, Go's time encoding.
#[test]
fn store_file_format_matches_go() {
    let (_dir, store) = temp_store();
    std::fs::create_dir_all(store.path().parent().unwrap()).unwrap();
    // As written by another tool (conformance/test_doctor.py Logout).
    std::fs::write(
        store.path(),
        r#"{"openai-codex": {"access_token": "a", "refresh_token": "r", "expires_at": "2099-01-01T00:00:00Z", "account_id": "x"},
            "other": {"access_token": "keep", "refresh_token": "", "expires_at": "2099-01-01T00:00:00.5+02:00", "account_id": ""}}"#,
    )
    .unwrap();
    assert_eq!(store.get("openai-codex").unwrap().unwrap().account_id, "x");
    store.delete(PROVIDER_OPENAI_CODEX).unwrap();
    assert_eq!(
        std::fs::read_to_string(store.path()).unwrap(),
        "{\n  \"other\": {\n    \"access_token\": \"keep\",\n    \"refresh_token\": \"\",\n    \"expires_at\": \"2099-01-01T00:00:00.5+02:00\",\n    \"account_id\": \"\"\n  }\n}"
    );
    assert_eq!(
        std::fs::metadata(store.path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    store.set("a-first", Credentials::default()).unwrap();
    let text = std::fs::read_to_string(store.path()).unwrap();
    assert!(text.starts_with("{\n  \"a-first\": {\n    \"access_token\": \"\",\n    \"refresh_token\": \"\",\n    \"expires_at\": \"0001-01-01T00:00:00Z\","), "{text}");
}

#[test]
fn store_read_errors() {
    let (_dir, store) = temp_store();
    std::fs::create_dir_all(store.path().parent().unwrap()).unwrap();

    std::fs::write(store.path(), "{broken").unwrap();
    let prefix = format!("parse {}: ", store.path().display());
    for result in [
        store.get(PROVIDER_OPENAI_CODEX).map(|_| ()),
        store.delete(PROVIDER_OPENAI_CODEX),
        store.set(PROVIDER_OPENAI_CODEX, Credentials::default()),
    ] {
        let err = result.unwrap_err();
        assert!(err.to_string().starts_with(&prefix), "{err}");
        assert!(!err.is_login_required());
    }
    // A failed update leaves the file as it was.
    assert_eq!(std::fs::read_to_string(store.path()).unwrap(), "{broken");

    // An empty file and a JSON null are empty stores.
    for empty in ["", "null"] {
        std::fs::write(store.path(), empty).unwrap();
        assert_eq!(store.get(PROVIDER_OPENAI_CODEX).unwrap(), None);
    }

    std::fs::remove_file(store.path()).unwrap();
    std::fs::create_dir(store.path()).unwrap();
    assert_eq!(
        store.get("x").unwrap_err().to_string(),
        format!("read {0}: read {0}: is a directory", store.path().display())
    );
}

#[test]
fn default_store_follows_home() {
    let _guard = crate::ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let old = std::env::var_os("HOME");
    std::env::set_var("HOME", "/home/someone");
    let store = Store::default_store();
    std::env::remove_var("HOME");
    let missing = Store::default_store();
    match old {
        Some(v) => std::env::set_var("HOME", v),
        None => std::env::remove_var("HOME"),
    }
    assert_eq!(
        store.unwrap().path(),
        std::path::Path::new("/home/someone/.neo/auth.json")
    );
    // Observed from the Go binary: "logout: locate home directory: $HOME is not defined".
    assert_eq!(
        missing.unwrap_err().to_string(),
        "locate home directory: $HOME is not defined"
    );
}

#[test]
fn credentials_expiry() {
    let mut credentials = Credentials::default();
    assert!(
        credentials.expired(Duration::ZERO),
        "no expiry counts as expired"
    );
    credentials.expires_at = Timestamp::now().plus(Duration::from_secs(60));
    assert!(!credentials.expired(Duration::ZERO));
    assert!(
        credentials.expired(REFRESH_SKEW),
        "within the skew counts as expired"
    );
    credentials.expires_at = Timestamp::now().minus(Duration::from_secs(1));
    assert!(credentials.expired(Duration::ZERO));
    assert_eq!(REFRESH_SKEW, Duration::from_secs(300));
}

fn counting_refresher(
    calls: Arc<AtomicUsize>,
    result: impl Fn(&str) -> Result<Credentials, Error> + Send + Sync + 'static,
) -> RefreshFn {
    Arc::new(move |_ctx, refresh_token| {
        calls.fetch_add(1, Ordering::SeqCst);
        let result = result(&refresh_token);
        Box::pin(async move { result })
    })
}

// Go: TestTokenSource_RefreshesExpired
#[tokio::test]
async fn token_source_refreshes_expired() {
    let (_dir, store) = temp_store();
    store
        .set(
            PROVIDER_OPENAI_CODEX,
            Credentials {
                access_token: "old".into(),
                refresh_token: "refresh_1".into(),
                expires_at: Timestamp::now().minus(Duration::from_secs(60)),
                account_id: "acct".into(),
            },
        )
        .unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let source = TokenSource::new(store.clone(), PROVIDER_OPENAI_CODEX).with_refresher(
        counting_refresher(calls.clone(), |refresh_token| {
            assert_eq!(refresh_token, "refresh_1");
            Ok(Credentials {
                access_token: "new".into(),
                refresh_token: "refresh_2".into(),
                expires_at: Timestamp::now().plus(hour()),
                account_id: "acct".into(),
            })
        }),
    );
    let ctx = Ctx::background();
    let got = source.token(&ctx).await.unwrap();
    assert_eq!(got.access_token, "new");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    // Refreshed credentials are persisted, and a second call uses them
    // without refreshing again.
    assert_eq!(store.get(PROVIDER_OPENAI_CODEX).unwrap(), Some(got.clone()));
    assert_eq!(source.token(&ctx).await.unwrap(), got);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn token_source_refreshes_within_the_skew_and_serialises_callers() {
    let (_dir, store) = temp_store();
    store
        .set(
            PROVIDER_OPENAI_CODEX,
            Credentials {
                access_token: "old".into(),
                refresh_token: "refresh_1".into(),
                expires_at: Timestamp::now().plus(Duration::from_secs(120)),
                account_id: "acct".into(),
            },
        )
        .unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let source = Arc::new(
        TokenSource::new(store, PROVIDER_OPENAI_CODEX).with_refresher(counting_refresher(
            calls.clone(),
            |_| {
                Ok(Credentials {
                    access_token: "new".into(),
                    refresh_token: "refresh_2".into(),
                    expires_at: Timestamp::now().plus(hour()),
                    account_id: "acct".into(),
                })
            },
        )),
    );
    let ctx = Ctx::background();
    let (a, b) = tokio::join!(source.token(&ctx), source.token(&ctx));
    assert_eq!(a.unwrap().access_token, "new");
    assert_eq!(b.unwrap().access_token, "new");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "concurrent callers share one refresh"
    );
}

// Go: TestTokenSource_NotLoggedIn
#[tokio::test]
async fn token_source_not_logged_in() {
    let (_dir, store) = temp_store();
    let source = TokenSource::new(store, PROVIDER_OPENAI_CODEX);
    let err = source.token(&Ctx::background()).await.unwrap_err();
    // The CLI prints this after "OpenAI subscription credentials: ".
    assert_eq!(err.to_string(), "not logged in: run `neo login`");
}

// Go: TestTokenSourceMarksLoginRequired
#[tokio::test]
async fn token_source_marks_login_required() {
    let (_dir, store) = temp_store();
    let ctx = Ctx::background();
    let calls = Arc::new(AtomicUsize::new(0));
    let source =
        TokenSource::new(store.clone(), PROVIDER_OPENAI_CODEX)
            .with_refresher(counting_refresher(calls.clone(), |_| {
                Err(Error::new("connection reset"))
            }));

    let err = source.token(&ctx).await.unwrap_err();
    assert!(err.is_login_required());

    let mut expired = Credentials {
        access_token: "old".into(),
        expires_at: Timestamp::now().minus(hour()),
        ..Credentials::default()
    };
    store.set(PROVIDER_OPENAI_CODEX, expired.clone()).unwrap();
    let err = source.token(&ctx).await.unwrap_err();
    assert!(err.is_login_required());
    assert_eq!(
        err.to_string(),
        "session expired and no refresh token; run `neo login`"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    expired.refresh_token = "rt".into();
    store.set(PROVIDER_OPENAI_CODEX, expired.clone()).unwrap();
    let err = source.token(&ctx).await.unwrap_err();
    assert!(
        !err.is_login_required(),
        "a transient refresh failure stays retryable"
    );
    assert_eq!(err.to_string(), "refresh token: connection reset");
    // The stored credentials are untouched by a failed refresh.
    assert_eq!(store.get(PROVIDER_OPENAI_CODEX).unwrap(), Some(expired));

    // A rejected refresh keeps its login-required mark through the wrapping.
    let rejecting =
        TokenSource::new(store.clone(), PROVIDER_OPENAI_CODEX)
            .with_refresher(counting_refresher(calls.clone(), |_| {
                Err(Error::login_required("openai token endpoint 400: nope; "))
            }));
    let err = rejecting.token(&ctx).await.unwrap_err();
    assert!(err.is_login_required());
    assert_eq!(
        err.to_string(),
        "refresh token: openai token endpoint 400: nope; run `neo login`"
    );
}

#[tokio::test]
async fn token_source_reports_store_failures() {
    let (_dir, store) = temp_store();
    let ctx = Ctx::background();
    store
        .set(
            PROVIDER_OPENAI_CODEX,
            Credentials {
                access_token: "old".into(),
                refresh_token: "rt".into(),
                expires_at: Timestamp::now().minus(hour()),
                account_id: "acct".into(),
            },
        )
        .unwrap();
    // The refresh succeeds but the store has become unwritable meanwhile.
    let path = store.path().to_path_buf();
    let source = TokenSource::new(store.clone(), PROVIDER_OPENAI_CODEX).with_refresher(Arc::new(
        move |_ctx, _token| {
            std::fs::write(&path, "{broken").unwrap();
            Box::pin(async {
                Ok(Credentials {
                    access_token: "new".into(),
                    expires_at: Timestamp::now().plus(Duration::from_secs(3600)),
                    ..Credentials::default()
                })
            })
        },
    ));
    let err = source.token(&ctx).await.unwrap_err();
    assert!(!err.is_login_required());
    let prefix = format!(
        "persist refreshed token: parse {}: ",
        store.path().display()
    );
    assert!(err.to_string().starts_with(&prefix), "{err}");

    // An unreadable store is reported as is, not as "not logged in".
    let err = source.token(&ctx).await.unwrap_err();
    assert!(
        err.to_string()
            .starts_with(&format!("parse {}: ", store.path().display())),
        "{err}"
    );
    assert!(!err.is_login_required());
}

// Go: TestPostTokenRejectedGrantRequiresLogin
#[tokio::test]
async fn rejected_grant_requires_login() {
    let status = Arc::new(AtomicUsize::new(400));
    let base = serve({
        let status = status.clone();
        move |_| {
            (
                status.load(Ordering::SeqCst) as u16,
                r#"{"error":"invalid_grant"}"#.to_string(),
            )
        }
    });
    let mut endpoints = Endpoints::openai();
    endpoints.token_url = base.clone();
    let ctx = Ctx::background();
    let http = client();
    let refresh = || refresh_openai(&ctx, Some(&http), &endpoints, "rt");

    for code in [400, 401] {
        status.store(code, Ordering::SeqCst);
        let err = refresh().await.unwrap_err();
        assert!(err.is_login_required());
        assert_eq!(
            err.to_string(),
            format!(
                "openai token endpoint {code}: {{\"error\":\"invalid_grant\"}}; run `neo login`"
            )
        );
    }
    // Anything else may be transient and stays retryable.
    for code in [429, 500] {
        status.store(code, Ordering::SeqCst);
        let err = refresh().await.unwrap_err();
        assert!(!err.is_login_required());
        assert_eq!(
            err.to_string(),
            format!("openai token endpoint {code}: {{\"error\":\"invalid_grant\"}}")
        );
    }
    status.store(200, Ordering::SeqCst);
    assert_eq!(
        refresh().await.unwrap_err().to_string(),
        "token response missing access_token: {\"error\":\"invalid_grant\"}"
    );

    // End to end through the token source with the real refresh function.
    status.store(401, Ordering::SeqCst);
    let (_dir, store) = temp_store();
    store
        .set(
            PROVIDER_OPENAI_CODEX,
            Credentials {
                access_token: "old".into(),
                refresh_token: "rt".into(),
                expires_at: Timestamp::now().minus(hour()),
                account_id: "acct".into(),
            },
        )
        .unwrap();
    let source = TokenSource::new(store, PROVIDER_OPENAI_CODEX)
        .with_http_client(client())
        .with_endpoints(endpoints.clone());
    let err = source.token(&ctx).await.unwrap_err();
    assert!(err.is_login_required());
    assert_eq!(
        err.to_string(),
        "refresh token: openai token endpoint 401: {\"error\":\"invalid_grant\"}; run `neo login`"
    );
}

#[tokio::test]
async fn transport_failures_and_cancellation_are_transient_errors() {
    // A port with nothing listening: bind, read the address, drop.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/oauth/token", listener.local_addr().unwrap());
    drop(listener);
    let mut endpoints = Endpoints::openai();
    endpoints.token_url = url.clone();
    let http = client();

    let err = refresh_openai(&Ctx::background(), Some(&http), &endpoints, "rt")
        .await
        .unwrap_err();
    assert!(!err.is_login_required());
    assert!(
        err.to_string().starts_with(&format!("Post \"{url}\": ")),
        "{err}"
    );

    let cancelled = Ctx::background().with_cancel();
    cancelled.cancel();
    let err = refresh_openai(&cancelled, Some(&http), &endpoints, "rt")
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), format!("Post \"{url}\": context canceled"));
}
