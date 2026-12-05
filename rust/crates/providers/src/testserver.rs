//! A scripted plain-HTTP server on 127.0.0.1 for unit tests: the equivalent of
//! Go's `httptest.Server`, plus the failure modes the conformance fake
//! provider uses (dropped connections, truncated streams, stalls).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

#[derive(Debug, Clone)]
pub struct Request {
    pub method: String,
    pub path: String,
    /// Header names are lower-cased.
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
}

impl Request {
    pub fn header(&self, name: &str) -> &str {
        self.headers.get(name).map(String::as_str).unwrap_or("")
    }

    pub fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.body).expect("request body is JSON")
    }

    pub fn text(&self) -> String {
        String::from_utf8(self.body.clone()).expect("request body is UTF-8")
    }
}

#[derive(Debug, Clone)]
pub enum Reply {
    /// A complete response with a Content-Length.
    Full {
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    },
    /// A chunked response. `terminate: false` drops the connection without
    /// the closing chunk, as a mid-stream disconnect.
    Chunks {
        status: u16,
        chunks: Vec<String>,
        terminate: bool,
    },
    /// A chunked 200 that sends `chunks` with `gap` before each, then either
    /// ends cleanly or holds the connection open in silence.
    Slow {
        chunks: Vec<String>,
        gap: Duration,
        then_hang: bool,
    },
    /// Read the request and never answer.
    Stall,
    /// Close the connection without a response.
    Disconnect,
}

impl Reply {
    pub fn text(status: u16, body: impl Into<String>) -> Reply {
        Reply::Full {
            status,
            headers: Vec::new(),
            body: body.into().into_bytes(),
        }
    }

    pub fn json(status: u16, body: serde_json::Value) -> Reply {
        Reply::text(status, body.to_string()).header("Content-Type", "application/json")
    }

    /// A 200 event stream delivered in one chunk per frame.
    pub fn sse(frames: Vec<String>) -> Reply {
        Reply::Chunks {
            status: 200,
            chunks: frames,
            terminate: true,
        }
    }

    /// 200 headers, then silence with the connection held open.
    pub fn headers_then_hang() -> Reply {
        Reply::Slow {
            chunks: Vec::new(),
            gap: Duration::ZERO,
            then_hang: true,
        }
    }

    pub fn header(mut self, name: &str, value: &str) -> Reply {
        if let Reply::Full { headers, .. } = &mut self {
            headers.push((name.to_string(), value.to_string()));
        }
        self
    }
}

type Handler = dyn Fn(&Request) -> Reply + Send + Sync;

pub struct TestServer {
    port: u16,
    requests: Arc<Mutex<Vec<Request>>>,
    accept: tokio::task::JoinHandle<()>,
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.accept.abort();
    }
}

impl TestServer {
    pub async fn start(handler: impl Fn(&Request) -> Reply + Send + Sync + 'static) -> TestServer {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("local addr").port();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let handler: Arc<Handler> = Arc::new(handler);
        let recorded = requests.clone();
        let accept = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                tokio::spawn(serve(stream, handler.clone(), recorded.clone()));
            }
        });
        TestServer {
            port,
            requests,
            accept,
        }
    }

    /// Replies in order, one per request; requests beyond the script get a 599.
    pub async fn script(replies: Vec<Reply>) -> TestServer {
        let replies = Mutex::new(replies.into_iter());
        TestServer::start(move |_| {
            let next = replies.lock().expect("script lock").next();
            next.unwrap_or_else(|| Reply::text(599, "test server: script exhausted"))
        })
        .await
    }

    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// Requests received so far, in arrival order.
    pub fn requests(&self) -> Vec<Request> {
        self.requests.lock().expect("requests lock").clone()
    }

    pub fn hits(&self) -> usize {
        self.requests.lock().expect("requests lock").len()
    }
}

async fn serve(mut stream: TcpStream, handler: Arc<Handler>, recorded: Arc<Mutex<Vec<Request>>>) {
    let mut buffered = Vec::new();
    while let Some(request) = read_request(&mut stream, &mut buffered).await {
        recorded
            .lock()
            .expect("requests lock")
            .push(request.clone());
        let keep_alive = match handler(&request) {
            Reply::Full {
                status,
                headers,
                body,
            } => {
                let mut head = format!(
                    "HTTP/1.1 {status} TEST\r\ncontent-length: {}\r\n",
                    body.len()
                );
                for (name, value) in headers {
                    head.push_str(&format!("{name}: {value}\r\n"));
                }
                head.push_str("\r\n");
                let mut bytes = head.into_bytes();
                bytes.extend_from_slice(&body);
                stream.write_all(&bytes).await.is_ok()
            }
            Reply::Chunks {
                status,
                chunks,
                terminate,
            } => {
                let head = format!(
                    "HTTP/1.1 {status} TEST\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n"
                );
                let mut ok = stream.write_all(head.as_bytes()).await.is_ok();
                for chunk in chunks {
                    ok = ok && write_chunk(&mut stream, &chunk).await;
                }
                if terminate {
                    ok && stream.write_all(b"0\r\n\r\n").await.is_ok()
                } else {
                    let _ = stream.flush().await;
                    false
                }
            }
            Reply::Slow {
                chunks,
                gap,
                then_hang,
            } => {
                let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n";
                let mut ok = stream.write_all(head.as_bytes()).await.is_ok();
                for chunk in chunks {
                    tokio::time::sleep(gap).await;
                    ok = ok && write_chunk(&mut stream, &chunk).await;
                }
                if then_hang {
                    wait_for_close(&mut stream).await;
                    false
                } else {
                    ok && stream.write_all(b"0\r\n\r\n").await.is_ok()
                }
            }
            Reply::Stall => {
                wait_for_close(&mut stream).await;
                false
            }
            Reply::Disconnect => false,
        };
        if !keep_alive {
            return;
        }
    }
}

async fn write_chunk(stream: &mut TcpStream, chunk: &str) -> bool {
    let framed = format!("{:x}\r\n{chunk}\r\n", chunk.len());
    stream.write_all(framed.as_bytes()).await.is_ok() && stream.flush().await.is_ok()
}

/// Hold the connection until the client goes away.
async fn wait_for_close(stream: &mut TcpStream) {
    let mut sink = [0u8; 256];
    while matches!(stream.read(&mut sink).await, Ok(n) if n > 0) {}
}

async fn read_request(stream: &mut TcpStream, buffered: &mut Vec<u8>) -> Option<Request> {
    let head_end = loop {
        if let Some(at) = buffered.windows(4).position(|w| w == b"\r\n\r\n") {
            break at;
        }
        let mut chunk = [0u8; 8192];
        match stream.read(&mut chunk).await {
            Ok(n) if n > 0 => buffered.extend_from_slice(&chunk[..n]),
            _ => return None,
        }
    };
    let head = String::from_utf8_lossy(&buffered[..head_end]).into_owned();
    buffered.drain(..head_end + 4);
    let mut lines = head.split("\r\n");
    let mut request_line = lines.next()?.split(' ');
    let (method, path) = (
        request_line.next()?.to_string(),
        request_line.next()?.to_string(),
    );
    let headers: HashMap<String, String> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_lowercase(), value.trim().to_string()))
        .collect();
    let length: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    while buffered.len() < length {
        let mut chunk = [0u8; 8192];
        match stream.read(&mut chunk).await {
            Ok(n) if n > 0 => buffered.extend_from_slice(&chunk[..n]),
            _ => return None,
        }
    }
    let body = buffered.drain(..length).collect();
    Some(Request {
        method,
        path,
        headers,
        body,
    })
}

/// A client that ignores proxy settings, so requests to 127.0.0.1 reach the
/// test server whatever the environment says.
pub fn test_http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("build test HTTP client")
}

/// Serialises tests that change process environment variables.
pub fn env_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// An HTTP-date (RFC 1123) `seconds` from now, as a server would put in a
/// `Retry-After` header.
pub fn http_date_in(seconds: u64) -> String {
    const DAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock after 1970")
        .as_secs()
        + seconds;
    let (days, rem) = (unix / 86_400, unix % 86_400);
    let (year, month, day) = neo_base::logx::civil_from_days(days as i64);
    format!(
        "{}, {:02} {} {} {:02}:{:02}:{:02} GMT",
        DAYS[(days % 7) as usize],
        day,
        MONTHS[month as usize - 1],
        year,
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}
