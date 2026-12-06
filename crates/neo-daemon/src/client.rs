//! Async Unix-socket IPC client and daemon auto-start helper.

use std::path::Path;
use std::process::{Command as StdCommand, Stdio};
use std::time::{Duration, Instant};

use neo_protocol::{ClientCmd, DaemonMsg};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tracing::warn;

use crate::DaemonError;

const DAEMON_START_TIMEOUT: Duration = Duration::from_secs(3);
const DAEMON_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// Read half of a split [`DaemonClient`].
pub struct DaemonReader {
    reader: BufReader<OwnedReadHalf>,
    buf: String,
}

impl DaemonReader {
    /// Receives the next [`DaemonMsg`] from the daemon, or `None` when the connection closes.
    pub async fn recv(&mut self) -> Option<DaemonMsg> {
        loop {
            self.buf.clear();
            match self.reader.read_line(&mut self.buf).await {
                Ok(0) => return None,
                Ok(_) => {
                    let trimmed = self.buf.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    match serde_json::from_str::<DaemonMsg>(trimmed) {
                        Ok(msg) => return Some(msg),
                        Err(err) => {
                            warn!(error = %err, "ignoring malformed DaemonMsg line from daemon");
                        }
                    }
                }
                Err(err) => {
                    warn!(error = %err, "daemon socket read error");
                    return None;
                }
            }
        }
    }
}

/// Write half of a split [`DaemonClient`].
pub struct DaemonWriter {
    writer: OwnedWriteHalf,
}

impl DaemonWriter {
    /// Sends one newline-delimited JSON [`ClientCmd`] to the daemon.
    pub async fn send(&mut self, cmd: &ClientCmd) -> Result<(), DaemonError> {
        let mut line = serde_json::to_string(cmd)?;
        line.push('\n');
        self.writer.write_all(line.as_bytes()).await?;
        self.writer.flush().await?;
        Ok(())
    }
}

/// Bidirectional newline-delimited JSON IPC client connected to `neo daemon`.
pub struct DaemonClient {
    reader: DaemonReader,
    writer: DaemonWriter,
}

impl DaemonClient {
    /// Connects to a running `neo daemon` listening on `socket_path`.
    pub async fn connect(socket_path: &Path) -> Result<Self, DaemonError> {
        let stream = UnixStream::connect(socket_path).await?;
        let (read_half, write_half) = stream.into_split();
        Ok(Self {
            reader: DaemonReader {
                reader: BufReader::new(read_half),
                buf: String::new(),
            },
            writer: DaemonWriter { writer: write_half },
        })
    }

    /// Sends one [`ClientCmd`] to the daemon.
    pub async fn send(&mut self, cmd: &ClientCmd) -> Result<(), DaemonError> {
        self.writer.send(cmd).await
    }

    /// Receives the next [`DaemonMsg`], or `None` if the socket was closed.
    pub async fn recv(&mut self) -> Option<DaemonMsg> {
        self.reader.recv().await
    }

    /// Splits this client into independent reader and writer halves.
    pub fn into_split(self) -> (DaemonReader, DaemonWriter) {
        (self.reader, self.writer)
    }
}

/// Ensures `neo daemon` is listening on `socket_path`.
/// If probing the socket fails, spawns `<neo_binary_path> daemon --socket <socket_path>`
/// detached and waits up to 3 seconds for the socket to accept connections.
pub async fn ensure_daemon_running(
    socket_path: &Path,
    neo_binary_path: &Path,
) -> Result<(), DaemonError> {
    if UnixStream::connect(socket_path).await.is_ok() {
        return Ok(());
    }

    let mut child = StdCommand::new(neo_binary_path)
        .arg("daemon")
        .arg("--socket")
        .arg(socket_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|err| {
            DaemonError::Other(format!(
                "failed to spawn daemon '{}': {err}",
                neo_binary_path.display()
            ))
        })?;

    let deadline = Instant::now() + DAEMON_START_TIMEOUT;
    loop {
        if UnixStream::connect(socket_path).await.is_ok() {
            return Ok(());
        }
        if let Some(status) = child.try_wait()?
            && !status.success()
        {
            return Err(DaemonError::Other(format!(
                "daemon process exited early with status {status}"
            )));
        }
        if Instant::now() >= deadline {
            return Err(DaemonError::DaemonStartTimeout(socket_path.to_path_buf()));
        }
        tokio::time::sleep(DAEMON_POLL_INTERVAL).await;
    }
}
