use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::sync::watch;

use crate::{NeoError, Result};

const SECRET_PATTERNS: &[&str] = &[
    "KEY",
    "SECRET",
    "TOKEN",
    "PASSWORD",
    "CREDENTIAL",
    "PRIVATE",
    "AUTH",
];

#[derive(Debug, Clone)]
pub struct BashOptions {
    pub workdir: PathBuf,
    pub session_dir: PathBuf,
    pub neo_bin: String,
    pub default_timeout_s: u64,
    pub max_output_chars: usize,
    pub sandbox: bool,
    pub allow_env: Vec<String>,
    pub pre_bash_hook: Option<String>,
}

#[derive(Debug, Clone)]
pub struct BashOutcome {
    pub text: String,
    pub exit_code: i32,
    pub killed: bool,
    pub duration_s: f64,
    pub output_file: PathBuf,
}

pub fn bash_tool_spec() -> serde_json::Value {
    serde_json::json!({
        "type": "function",
        "name": "bash",
        "description": "Run a bash command (bash -c) in the session working directory. Returns combined stdout+stderr and the exit code; the process group is killed after timeout_s seconds. For long-running background jobs, start detached and log to a file: nohup CMD > LOG 2>&1 &",
        "parameters": {
            "type": "object",
            "properties": {
                "command": { "type": "string" },
                "description": {
                    "type": "string",
                    "description": "Short active-voice summary of what the command does (5-10 words)."
                },
                "timeout_s": {
                    "type": "integer",
                    "description": "Seconds before the command process group is killed (1-86400)."
                }
            },
            "required": ["command", "description"],
            "additionalProperties": false
        }
    })
}

pub fn filtered_env(
    allow_env: &[String],
    session_dir: &Path,
    neo_bin: &str,
) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    for (k, v) in std::env::vars() {
        let upper = k.to_ascii_uppercase();
        let allowed = allow_env.iter().any(|a| a == &k);
        let looks_secret = SECRET_PATTERNS.iter().any(|pat| upper.contains(pat));
        if allowed || !looks_secret {
            env.insert(k, v);
        }
    }
    env.insert("NEO_SESSION".into(), session_dir.display().to_string());
    env.insert("NEO_BIN".into(), neo_bin.to_string());
    env
}

pub async fn run_bash(
    opts: &BashOptions,
    command: &str,
    timeout_s: Option<u64>,
    turn: u64,
    call_index: usize,
    cancel: &mut watch::Receiver<bool>,
) -> Result<BashOutcome> {
    let timeout = timeout_s.unwrap_or(opts.default_timeout_s);
    if !(1..=86_400).contains(&timeout) {
        return Ok(BashOutcome {
            text: format!("bash: timeout_s must be between 1 and 86400, got {timeout}"),
            exit_code: -1,
            killed: false,
            duration_s: 0.0,
            output_file: opts.session_dir.join("log").join("outputs"),
        });
    }

    if let Some(hook) = &opts.pre_bash_hook {
        let mut hook_env = filtered_env(&opts.allow_env, &opts.session_dir, &opts.neo_bin);
        hook_env.insert("NEO_BASH_COMMAND".into(), command.to_string());
        let mut hook_cmd = Command::new("sh");
        hook_cmd
            .args(["-c", hook])
            .current_dir(&opts.workdir)
            .env_clear()
            .envs(&hook_env)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);
        let mut hook_child = hook_cmd.spawn()?;
        let hook_pid = hook_child.id();
        let hook_stdout = hook_child.stdout.take();
        let hook_stderr = hook_child.stderr.take();
        let (hook_status, out_buf, err_buf) = tokio::select! {
            res = async {
                let (status, out, err) = tokio::join!(
                    hook_child.wait(),
                    drain_pipe_bounded(hook_stdout, 64 * 1024),
                    drain_pipe_bounded(hook_stderr, 64 * 1024),
                );
                status.map(|s| (s, out, err))
            } => res?,
            _ = tokio::time::sleep(Duration::from_secs(15)) => {
                kill_group(hook_pid);
                let _ = hook_child.wait().await;
                return Ok(BashOutcome {
                    text: "bash: blocked by pre_bash hook (timed out after 15s)".into(),
                    exit_code: 1,
                    killed: true,
                    duration_s: 15.0,
                    output_file: opts.session_dir.join("log").join("outputs"),
                });
            }
            _ = wait_cancelled(cancel) => {
                kill_group(hook_pid);
                let _ = hook_child.wait().await;
                return Err(NeoError::Cancelled);
            }
        };
        if !hook_status.success() {
            let reason = if !err_buf.is_empty() {
                String::from_utf8_lossy(&err_buf).trim().to_string()
            } else {
                String::from_utf8_lossy(&out_buf).trim().to_string()
            };
            return Ok(BashOutcome {
                text: format!("bash: blocked by pre_bash hook: {reason}"),
                exit_code: hook_status.code().unwrap_or(1),
                killed: false,
                duration_s: 0.0,
                output_file: opts.session_dir.join("log").join("outputs"),
            });
        }
    }

    fs::create_dir_all(&opts.workdir)?;
    let out_dir = opts.session_dir.join("log").join("outputs");
    fs::create_dir_all(&out_dir)?;
    let outfile = out_dir.join(format!("t{turn:03}_c{call_index}.txt"));
    let mut file = File::create(&outfile)?;
    writeln!(file, "$ {command}")?;
    file.flush()?;
    let stderr_file = file.try_clone()?;

    let mut env = filtered_env(&opts.allow_env, &opts.session_dir, &opts.neo_bin);
    if opts.sandbox {
        let tmp = opts.session_dir.join("tmp");
        fs::create_dir_all(&tmp)?;
        env.insert("TMPDIR".into(), tmp.display().to_string());
    }
    let mut cmd = build_shell_command(opts, command)?;
    cmd.current_dir(&opts.workdir)
        .env_clear()
        .envs(&env)
        .stdin(Stdio::null())
        .stdout(Stdio::from(file))
        .stderr(Stdio::from(stderr_file))
        .process_group(0);

    let start = Instant::now();
    let mut child = cmd.spawn()?;
    let pid = child.id();

    let mut killed = false;
    let status = tokio::select! {
        res = child.wait() => res?,
        _ = tokio::time::sleep(Duration::from_secs(timeout)) => {
            killed = true;
            kill_group(pid);
            child.wait().await?
        }
        _ = wait_cancelled(cancel) => {
            kill_group(pid);
            let _ = child.wait().await;
            return Err(NeoError::Cancelled);
        }
    };

    let duration_s = start.elapsed().as_secs_f64();
    let prefix = format!("$ {command}\n");
    let shown = if let Some(body_bytes) = detect_binary_output(&outfile, prefix.len() as u64)? {
        format!(
            "[binary output, {body_bytes} bytes; saved to {}]",
            outfile.display()
        )
    } else {
        let raw_text = read_output_bounded(&outfile, 4_000_000)?;
        let body = raw_text.strip_prefix(&prefix).unwrap_or(&raw_text);
        truncate_middle(body, opts.max_output_chars, &outfile)
    };
    let exit_code = status.code().unwrap_or(-1);
    let tail = if killed {
        format!("[killed after {timeout}s timeout]")
    } else {
        format!("[exit {exit_code}, {duration_s:.1}s]")
    };
    let text = if shown.trim().is_empty() {
        tail
    } else {
        format!("{}\n{tail}", shown.trim_end_matches('\n'))
    };

    Ok(BashOutcome {
        text,
        exit_code,
        killed,
        duration_s,
        output_file: outfile,
    })
}

async fn wait_cancelled(cancel: &mut watch::Receiver<bool>) {
    if *cancel.borrow() {
        return;
    }
    while cancel.changed().await.is_ok() {
        if *cancel.borrow() {
            return;
        }
    }
    std::future::pending::<()>().await;
}

fn kill_group(pid: Option<u32>) {
    if let Some(raw) = pid
        && let Ok(pgid) = i32::try_from(raw)
    {
        let _ = killpg(Pid::from_raw(pgid), Signal::SIGKILL);
    }
}

pub fn linked_git_write_dirs(workdir: &Path) -> Vec<PathBuf> {
    let start = fs::canonicalize(workdir).unwrap_or_else(|_| workdir.to_path_buf());
    for ancestor in start.ancestors() {
        let dot_git = ancestor.join(".git");
        if dot_git.is_dir() {
            return Vec::new();
        }
        if !dot_git.is_file() {
            continue;
        }
        let Ok(raw) = fs::read_to_string(&dot_git) else {
            return Vec::new();
        };
        let Some(rel) = raw.trim().strip_prefix("gitdir:").map(str::trim) else {
            return Vec::new();
        };
        let gitdir = if Path::new(rel).is_absolute() {
            PathBuf::from(rel)
        } else {
            ancestor.join(rel)
        };
        let mut dirs = Vec::new();
        if let Ok(canon) = fs::canonicalize(&gitdir) {
            if let Ok(common_raw) = fs::read_to_string(canon.join("commondir")) {
                let common_rel = common_raw.trim();
                let common = if Path::new(common_rel).is_absolute() {
                    PathBuf::from(common_rel)
                } else {
                    canon.join(common_rel)
                };
                if let Ok(common_canon) = fs::canonicalize(common) {
                    dirs.push(common_canon);
                }
            }
            dirs.push(canon);
        }
        return dirs;
    }
    Vec::new()
}

fn build_shell_command(opts: &BashOptions, command: &str) -> Result<Command> {
    if !opts.sandbox {
        let mut cmd = Command::new("bash");
        cmd.args(["-c", command]);
        return Ok(cmd);
    }

    let extra_git_dirs = linked_git_write_dirs(&opts.workdir);

    #[cfg(target_os = "macos")]
    {
        let wd = escape_sbpl(
            &fs::canonicalize(&opts.workdir)
                .unwrap_or_else(|_| opts.workdir.clone())
                .display()
                .to_string(),
        );
        let sd = escape_sbpl(
            &fs::canonicalize(&opts.session_dir)
                .unwrap_or_else(|_| opts.session_dir.clone())
                .display()
                .to_string(),
        );
        let mut extra = String::new();
        for dir in extra_git_dirs {
            let escaped = escape_sbpl(&dir.display().to_string());
            extra.push_str(&format!(" (subpath \"{escaped}\")"));
        }
        let profile = format!(
            "(version 1)\n(allow default)\n(deny file-write*)\n(allow file-write* (subpath \"{wd}\") (subpath \"{sd}\"){extra} (literal \"/dev/null\") (literal \"/dev/tty\"))"
        );
        let mut cmd = Command::new("sandbox-exec");
        cmd.args(["-p", &profile, "bash", "-c", command]);
        Ok(cmd)
    }

    #[cfg(not(target_os = "macos"))]
    {
        let wd = fs::canonicalize(&opts.workdir)
            .unwrap_or_else(|_| opts.workdir.clone())
            .display()
            .to_string();
        let sd = fs::canonicalize(&opts.session_dir)
            .unwrap_or_else(|_| opts.session_dir.clone())
            .display()
            .to_string();
        let mut cmd = Command::new("bwrap");
        cmd.args([
            "--ro-bind",
            "/",
            "/",
            "--dev",
            "/dev",
            "--proc",
            "/proc",
            "--tmpfs",
            "/tmp",
            "--bind",
            &wd,
            &wd,
            "--bind",
            &sd,
            &sd,
        ]);
        for dir in extra_git_dirs {
            let s = dir.display().to_string();
            cmd.args(["--bind", &s, &s]);
        }
        cmd.args(["bash", "-c", command]);
        Ok(cmd)
    }
}

async fn drain_pipe_bounded<R: AsyncRead + Unpin>(pipe: Option<R>, limit: usize) -> Vec<u8> {
    let Some(mut reader) = pipe else {
        return Vec::new();
    };
    let mut kept = Vec::new();
    let mut scratch = [0u8; 8192];
    loop {
        match reader.read(&mut scratch).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if kept.len() < limit {
                    let take = n.min(limit - kept.len());
                    kept.extend_from_slice(&scratch[..take]);
                }
            }
        }
    }
    kept
}

#[cfg(target_os = "macos")]
fn escape_sbpl(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

pub fn sandbox_write_roots(workdir: &Path, session_dir: Option<&Path>) -> Vec<PathBuf> {
    let mut roots = vec![fs::canonicalize(workdir).unwrap_or_else(|_| workdir.to_path_buf())];
    if let Some(sd) = session_dir {
        roots.push(fs::canonicalize(sd).unwrap_or_else(|_| sd.to_path_buf()));
    }
    for dir in linked_git_write_dirs(workdir) {
        if !roots.contains(&dir) {
            roots.push(dir);
        }
    }
    roots
}

fn detect_binary_output(path: &Path, prefix_len: u64) -> Result<Option<u64>> {
    let mut f = File::open(path)?;
    let total_len = f.metadata()?.len();
    let body_len = total_len.saturating_sub(prefix_len);
    if body_len == 0 {
        return Ok(None);
    }
    f.seek(SeekFrom::Start(prefix_len))?;
    let sample_len = (body_len as usize).min(8192);
    let mut sample = vec![0u8; sample_len];
    let n = f.read(&mut sample)?;
    sample.truncate(n);
    if is_binary_bytes(&sample) {
        Ok(Some(body_len))
    } else {
        Ok(None)
    }
}

fn is_binary_bytes(sample: &[u8]) -> bool {
    if sample.is_empty() {
        return false;
    }
    if sample.contains(&0) {
        return true;
    }
    let bad = sample
        .iter()
        .filter(|&&b| b < 0x20 && !matches!(b, b'\t' | b'\n' | b'\r' | 0x1b | 0x08 | 0x0c))
        .count();
    bad * 10 > sample.len() * 3
}

fn read_output_bounded(path: &Path, max_bytes: usize) -> Result<String> {
    let mut f = File::open(path)?;
    let len = f.metadata()?.len() as usize;
    if len <= max_bytes {
        let mut buf = Vec::with_capacity(len);
        f.read_to_end(&mut buf)?;
        return Ok(String::from_utf8_lossy(&buf).into_owned());
    }
    let half = max_bytes / 2;
    let mut head = vec![0u8; half];
    f.read_exact(&mut head)?;
    f.seek(SeekFrom::End(-(half as i64)))?;
    let mut tail = vec![0u8; half];
    f.read_exact(&mut tail)?;
    let omitted = len.saturating_sub(max_bytes);
    Ok(format!(
        "{}\n...[{omitted} bytes omitted; full output: {}]...\n{}",
        String::from_utf8_lossy(&head),
        path.display(),
        String::from_utf8_lossy(&tail)
    ))
}

pub fn truncate_middle(text: &str, limit: usize, full_path: &Path) -> String {
    let count = text.chars().count();
    if limit == 0 || count <= limit {
        return text.to_string();
    }
    let head_len = limit / 2;
    let tail_len = limit - head_len;
    let removed = count - head_len - tail_len;
    let head: String = text.chars().take(head_len).collect();
    let tail: String = text.chars().skip(count - tail_len).collect();
    format!(
        "{head}\n...[{removed} chars truncated; full output: {}]...\n{tail}",
        full_path.display()
    )
}
