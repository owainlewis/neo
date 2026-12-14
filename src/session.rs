use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::auth::{OPENAI_API_BASE, neo_home, now_unix};
use crate::{NeoError, Result};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpServerConfig {
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    pub url: Option<String>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
}

pub const DEFAULT_AGENTS_FILE: &str = "AGENTS.md";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub provider: String,
    pub model: String,
    pub api_base: String,
    pub api_key_env: String,
    pub auth: String,
    pub reasoning_effort: Option<String>,
    pub max_output_tokens: Option<u64>,
    pub workdir: PathBuf,
    pub bash_timeout_s: u64,
    pub tool_output_max_chars: usize,
    pub image_max_bytes: usize,
    pub status_line: bool,
    pub max_turns: usize,
    pub max_cost_usd: Option<f64>,
    pub context_window: Option<u64>,
    pub sandbox: bool,
    pub tools: Vec<String>,
    pub disabled_plugins: Vec<String>,
    pub system_prompt: Option<String>,
    pub system_prompt_file: Option<PathBuf>,
    pub system_prompt_append: Option<String>,
    pub agents_file: String,
    pub max_subagent_depth: u8,
    pub allow_env: Vec<String>,
    pub pre_bash_hook: Option<String>,
    pub mcp_servers: BTreeMap<String, McpServerConfig>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            provider: "openai-responses".to_string(),
            model: "gpt-6-astra".to_string(),
            api_base: OPENAI_API_BASE.to_string(),
            api_key_env: "OPENAI_API_KEY".to_string(),
            auth: "auto".to_string(),
            reasoning_effort: Some("medium".to_string()),
            max_output_tokens: None,
            workdir: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            bash_timeout_s: 120,
            tool_output_max_chars: 40_000,
            image_max_bytes: 4_000_000,
            status_line: true,
            max_turns: 200,
            max_cost_usd: None,
            context_window: None,
            sandbox: false,
            tools: vec!["bash".to_string()],
            disabled_plugins: Vec::new(),
            system_prompt: None,
            system_prompt_file: None,
            system_prompt_append: None,
            agents_file: DEFAULT_AGENTS_FILE.to_string(),
            max_subagent_depth: 2,
            allow_env: Vec::new(),
            pre_bash_hook: None,
            mcp_servers: BTreeMap::new(),
        }
    }
}

impl Config {
    pub fn load_file(path: &Path) -> Result<Self> {
        let raw = match fs::read_to_string(path) {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => {
                return Err(NeoError::Message(format!(
                    "failed to read config at {}: {e}",
                    path.display()
                )));
            }
        };
        let mut cfg: Self = serde_json::from_str(&raw).map_err(|e| {
            NeoError::Message(format!("invalid JSON in config {}: {e}", path.display()))
        })?;
        if cfg.tools.is_empty() {
            cfg.tools.push("bash".to_string());
        }
        Ok(cfg)
    }

    pub fn load_global(home: &Path) -> Result<Self> {
        Self::load_file(&home.join("config.json"))
    }

    pub fn save_global(&self, home: &Path) -> Result<()> {
        let mut bytes = serde_json::to_vec_pretty(self)?;
        bytes.push(b'\n');
        write_atomic(&home.join("config.json"), &bytes)
    }

    pub fn has_tool(&self, name: &str) -> bool {
        self.tools.iter().any(|t| t == name)
    }

    pub fn enable_tool(&mut self, name: &str) {
        if !self.has_tool(name) {
            self.tools.push(name.to_string());
        }
    }

    pub fn disable_tool(&mut self, name: &str) {
        if name != "bash" {
            self.tools.retain(|t| t != name);
        }
    }

    pub fn is_plugin_enabled(&self, name: &str) -> bool {
        !self.disabled_plugins.iter().any(|p| p == name)
    }

    pub fn enable_plugin(&mut self, name: &str) {
        self.disabled_plugins.retain(|p| p != name);
    }

    pub fn disable_plugin(&mut self, name: &str) {
        if !self.disabled_plugins.iter().any(|p| p == name) {
            self.disabled_plugins.push(name.to_string());
        }
    }

    pub fn apply_provider_defaults(&mut self, provider: &str) {
        self.provider = provider.to_string();
        match provider {
            "anthropic" => {
                self.api_base = "https://api.anthropic.com".to_string();
                self.api_key_env = "ANTHROPIC_API_KEY".to_string();
                self.auth = "api_key".to_string();
            }
            "openai-chat" => {
                self.api_base = OPENAI_API_BASE.to_string();
                self.api_key_env = "OPENAI_API_KEY".to_string();
                self.auth = "api_key".to_string();
            }
            "gemini" => {
                self.provider = "openai-chat".to_string();
                self.api_base =
                    "https://generativelanguage.googleapis.com/v1beta/openai".to_string();
                self.api_key_env = "GEMINI_API_KEY".to_string();
                self.auth = "api_key".to_string();
            }
            "openrouter" => {
                self.provider = "openai-chat".to_string();
                self.api_base = "https://openrouter.ai/api/v1".to_string();
                self.api_key_env = "OPENROUTER_API_KEY".to_string();
                self.auth = "api_key".to_string();
            }
            _ => {
                self.provider = "openai-responses".to_string();
                self.api_base = OPENAI_API_BASE.to_string();
                self.api_key_env = "OPENAI_API_KEY".to_string();
                self.auth = "auto".to_string();
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionMeta {
    pub session_id: String,
    pub workdir: PathBuf,
    pub model: String,
    pub provider: String,
    pub status: String,
    pub started_at: f64,
    pub elapsed_s: f64,
    pub turn: u64,
    pub model_calls: u64,
    pub bash_calls: u64,
    pub transcript_edits: u64,
    pub input_tokens: u64,
    pub cached_tokens: u64,
    pub cache_write_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
    pub last_context_tokens: u64,
    pub cost_usd: f64,
    pub cost_known: bool,
    pub transcript_sha: String,
    pub transcript_edit_pending: bool,
    pub version: String,
}

impl SessionMeta {
    pub fn new(cfg: &Config) -> Self {
        Self {
            session_id: Uuid::new_v4().to_string(),
            workdir: cfg.workdir.clone(),
            model: cfg.model.clone(),
            provider: cfg.provider.clone(),
            status: "idle".to_string(),
            started_at: now_unix(),
            elapsed_s: 0.0,
            turn: 0,
            model_calls: 0,
            bash_calls: 0,
            transcript_edits: 0,
            input_tokens: 0,
            cached_tokens: 0,
            cache_write_tokens: 0,
            output_tokens: 0,
            reasoning_tokens: 0,
            last_context_tokens: 0,
            cost_usd: 0.0,
            cost_known: true,
            transcript_sha: String::new(),
            transcript_edit_pending: false,
            version: crate::VERSION.to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingImage {
    pub path: String,
    pub mime: String,
    pub data_b64: String,
}

pub fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = unique_tmp_path(path);
    let mut f = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
    if let Err(err) = f.write_all(bytes) {
        let _ = fs::remove_file(&tmp);
        return Err(err.into());
    }
    drop(f);
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(err.into());
    }
    Ok(())
}

pub(crate) fn unique_tmp_path(path: &Path) -> PathBuf {
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let base = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string());
    let tmp_name = format!(".{base}.{}.{seq}.tmp", std::process::id());
    match path.parent() {
        Some(parent) => parent.join(tmp_name),
        None => PathBuf::from(tmp_name),
    }
}

pub fn format_utc_stamp(unix_secs: u64) -> String {
    let days = (unix_secs / 86_400) as i64;
    let rem = unix_secs % 86_400;
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;
    // Howard Hinnant's civil-from-days algorithm (UTC Gregorian calendar).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    if month <= 2 {
        year += 1;
    }
    format!("{year:04}{month:02}{day:02}-{hour:02}{minute:02}{second:02}")
}

pub fn new_session_dir(home: &Path) -> Result<PathBuf> {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let stamp = format_utc_stamp(secs);
    let short = &Uuid::new_v4().simple().to_string()[..8];
    let dir = home.join("sessions").join(format!("{stamp}-{short}"));
    ensure_session_layout(&dir)?;
    Ok(dir)
}

pub fn ensure_session_layout(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir.join("log").join("outputs"))?;
    fs::create_dir_all(dir.join(".state"))?;
    Ok(())
}

pub fn trace_dir(home: &Path, session_dir: &Path) -> PathBuf {
    let name = session_dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("default");
    home.join("traces").join(name)
}

pub fn find_latest_session(home: &Path, workdir: &Path) -> Option<PathBuf> {
    let sessions_root = home.join("sessions");
    let entries = fs::read_dir(sessions_root).ok()?;
    let target = fs::canonicalize(workdir).unwrap_or_else(|_| workdir.to_path_buf());
    let mut matches: Vec<(String, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let p = entry.path();
        if !p.is_dir() {
            continue;
        }
        let meta_path = p.join(".state").join("meta.json");
        if let Ok(raw) = fs::read_to_string(meta_path)
            && let Ok(meta) = serde_json::from_str::<SessionMeta>(&raw)
        {
            let mdir = fs::canonicalize(&meta.workdir).unwrap_or(meta.workdir);
            if mdir == target {
                let name = entry.file_name().to_string_lossy().into_owned();
                matches.push((name, p));
            }
        }
    }
    matches.sort_by(|a, b| a.0.cmp(&b.0));
    matches.pop().map(|(_, p)| p)
}

pub fn append_journal(session_dir: &Path, turn: u64, kind: &str, fields: serde_json::Value) {
    let mut obj = match fields {
        serde_json::Value::Object(m) => m,
        _ => serde_json::Map::new(),
    };
    obj.insert("ts".into(), serde_json::json!(now_unix()));
    obj.insert("turn".into(), serde_json::json!(turn));
    obj.insert("kind".into(), serde_json::json!(kind));
    if let Ok(line) = serde_json::to_string(&serde_json::Value::Object(obj))
        && let Ok(mut f) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(session_dir.join("log").join("journal.jsonl"))
    {
        let _ = writeln!(f, "{line}");
    }
}

pub fn record_trace(trace_root: &Path, seq: u64, suffix: &str, payload: &serde_json::Value) {
    if fs::create_dir_all(trace_root).is_ok()
        && let Ok(raw) = serde_json::to_vec_pretty(payload)
    {
        let _ = fs::write(trace_root.join(format!("{seq:04}-{suffix}.json")), raw);
    }
}

pub fn is_trusted_dir(home: &Path, dir: &Path) -> bool {
    let canon = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let path = home.join("trusted.json");
    fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<BTreeSet<PathBuf>>(&s).ok())
        .is_some_and(|set| set.contains(&canon))
}

pub fn trust_dir(home: &Path, dir: &Path) -> Result<()> {
    let canon = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let path = home.join("trusted.json");
    let mut set: BTreeSet<PathBuf> = fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    set.insert(canon);
    write_atomic(
        &path,
        &(serde_json::to_string_pretty(&set)? + "\n").into_bytes(),
    )
}

pub fn resolve_agents_file(workdir: &Path, configured: &str) -> Option<PathBuf> {
    let trimmed = configured.trim();
    if trimmed.is_empty() {
        return None;
    }
    let rel = Path::new(trimmed);
    if trimmed.starts_with("~/") || rel.is_absolute() {
        let p = expand_tilde_or_relative(rel, workdir);
        return p.is_file().then_some(p);
    }
    for comp in rel.components() {
        if matches!(
            comp,
            std::path::Component::ParentDir
                | std::path::Component::RootDir
                | std::path::Component::Prefix(_)
        ) {
            return None;
        }
    }
    let joined = workdir.join(rel);
    if !joined.is_file() {
        return None;
    }
    let canon_work = fs::canonicalize(workdir).ok()?;
    let canon_file = fs::canonicalize(&joined).ok()?;
    canon_file.starts_with(&canon_work).then_some(joined)
}

/// Instruction files injected into the turn-1 `<context>` block: non-empty user
/// `~/.neo/AGENTS.md`, then the non-empty trusted project `agents_file`.
pub fn active_instruction_files(
    home: &Path,
    workdir: &Path,
    trusted: bool,
    agents_file: &str,
) -> Vec<(PathBuf, String)> {
    let project = trusted
        .then(|| resolve_agents_file(workdir, agents_file))
        .flatten();
    [Some(home.join("AGENTS.md")), project]
        .into_iter()
        .flatten()
        .filter_map(|p| {
            let text = fs::read_to_string(&p).ok()?;
            (!text.trim().is_empty()).then_some((p, text))
        })
        .collect()
}

/// Builds the turn-1 `<context>` block. Skills are explicit-only (`/<skill> [args]`)
/// and are deliberately never injected here.
pub fn build_context_block(
    home: &Path,
    workdir: &Path,
    trusted: bool,
    agents_file: &str,
    mcp_names: &[String],
    neo_bin: &str,
) -> String {
    let mut parts = Vec::new();
    let branch = Command::new("git")
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .current_dir(workdir)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty());

    let mut env_lines = vec![
        format!("os: {} ({})", std::env::consts::OS, std::env::consts::ARCH),
        format!("cwd: {}", workdir.display()),
    ];
    if let Some(b) = branch {
        env_lines.push(format!("git_branch: {b}"));
    }
    parts.push(format!(
        "<environment>\n{}\n</environment>",
        env_lines.join("\n")
    ));

    let user_agents = home.join("AGENTS.md");
    for (path, text) in active_instruction_files(home, workdir, trusted, agents_file) {
        let tag = if path == user_agents {
            "user_instructions"
        } else {
            "project_instructions"
        };
        parts.push(format!(
            "<{tag} path=\"{}\">\n{}\n</{tag}>",
            path.display(),
            truncate_str(text.trim(), 20_000)
        ));
    }

    if !mcp_names.is_empty() {
        parts.push(format!(
            "<mcp>\nConfigured MCP servers: {}. Discover tools with `{neo_bin} mcp tools <server>` and call with `{neo_bin} mcp call <server> <tool> '<json>'`.\n</mcp>",
            mcp_names.join(", ")
        ));
    }

    format!("<context>\n{}\n</context>\n\n", parts.join("\n"))
}

#[derive(Debug, Clone)]
pub struct SkillEntry {
    pub name: String,
    pub description: String,
    pub path: PathBuf,
    pub scope: &'static str,
}

pub fn discover_skills(home: &Path, workdir: &Path, trusted: bool) -> Vec<SkillEntry> {
    let mut by_name: BTreeMap<String, SkillEntry> = BTreeMap::new();
    collect_skills_from_dir(&home.join("skills"), "user", &mut by_name);
    if trusted {
        collect_skills_from_dir(
            &workdir.join(".neo").join("skills"),
            "project",
            &mut by_name,
        );
    }
    by_name.into_values().collect()
}

/// Resolve the base system prompt template (before placeholder substitution and appends)
/// along with a human-readable label of where it came from.
pub fn resolve_base_system_prompt(home: &Path, cfg: &Config) -> Result<(String, String)> {
    if let Some(inline) = cfg.system_prompt.as_deref()
        && !inline.trim().is_empty()
    {
        return Ok((inline.to_string(), "config (inline)".to_string()));
    }
    if let Some(file_path) = cfg.system_prompt_file.as_ref() {
        let resolved = expand_tilde_or_relative(file_path, &cfg.workdir);
        let text = fs::read_to_string(&resolved).map_err(|e| {
            NeoError::Message(format!(
                "failed to read system_prompt_file `{}`: {e}",
                resolved.display()
            ))
        })?;
        return Ok((text, format!("file: {}", resolved.display())));
    }
    let user_prompt = home.join("prompt.md");
    if user_prompt.is_file() {
        let text = fs::read_to_string(&user_prompt)?;
        if !text.trim().is_empty() {
            return Ok((text, format!("file: {}", user_prompt.display())));
        }
    }
    Ok((
        crate::DEFAULT_PROMPT.to_string(),
        "built-in default".to_string(),
    ))
}

/// Render the final system prompt from base template, `system_prompt_append`,
/// enabled plugin prompt snippets, and runtime placeholders.
pub fn render_system_prompt(
    base: &str,
    cfg: &Config,
    plugin_prompts: &[(String, String)],
    tools_line: &str,
    transcript_path: &Path,
    neo_bin: &str,
) -> String {
    let mut full = base.trim_end().to_string();
    if let Some(append) = cfg.system_prompt_append.as_deref() {
        let trimmed = append.trim();
        if !trimmed.is_empty() {
            full.push_str("\n\n");
            full.push_str(trimmed);
        }
    }
    for (plugin_name, snippet) in plugin_prompts {
        let trimmed = snippet.trim();
        if !trimmed.is_empty() {
            full.push_str(&format!(
                "\n\n<plugin name=\"{plugin_name}\">\n{trimmed}\n</plugin>"
            ));
        }
    }
    full.replace("{tools_line}", tools_line)
        .replace("{transcript_path}", &transcript_path.display().to_string())
        .replace("{neo_bin}", neo_bin)
}

fn expand_tilde_or_relative(path: &Path, workdir: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    if let Some(rest) = s.strip_prefix("~/")
        && let Ok(home) = std::env::var("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    if path.is_relative() {
        workdir.join(path)
    } else {
        path.to_path_buf()
    }
}

pub fn load_skill_prompt(skill: &SkillEntry, args: &str) -> Result<String> {
    let raw = fs::read_to_string(&skill.path)?;
    let body = strip_frontmatter(&raw).trim();
    if args.trim().is_empty() {
        Ok(format!(
            "<skill name=\"{}\">\n{}\n</skill>\n\nFollow the skill instructions above.",
            skill.name, body
        ))
    } else {
        Ok(format!(
            "<skill name=\"{}\">\n{}\n</skill>\n\n{}",
            skill.name,
            body,
            args.trim()
        ))
    }
}

pub fn collect_skills_from_dir(
    dir: &Path,
    scope: &'static str,
    out: &mut BTreeMap<String, SkillEntry>,
) {
    let Ok(canon_root) = fs::canonicalize(dir) else {
        return;
    };
    let Ok(entries) = fs::read_dir(&canon_root) else {
        return;
    };
    for entry in entries.flatten() {
        let skill_md = entry.path().join("SKILL.md");
        if skill_md.is_file() {
            let Ok(canon_skill) = fs::canonicalize(&skill_md) else {
                continue;
            };
            if !canon_skill.starts_with(&canon_root) {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let description = fs::read_to_string(&canon_skill)
                .ok()
                .map(|raw| extract_skill_description(&raw))
                .unwrap_or_default();
            out.insert(
                name.clone(),
                SkillEntry {
                    name,
                    description,
                    path: canon_skill,
                    scope,
                },
            );
        }
    }
}

fn strip_frontmatter(raw: &str) -> &str {
    let Some(rest) = raw
        .strip_prefix("---\n")
        .or_else(|| raw.strip_prefix("---\r\n"))
    else {
        return raw;
    };
    if let Some(pos) = rest.find("\n---") {
        let after = &rest[pos + 4..];
        return after.trim_start_matches(['\r', '\n']);
    }
    raw
}

fn extract_skill_description(raw: &str) -> String {
    if let Some(rest) = raw
        .strip_prefix("---\n")
        .or_else(|| raw.strip_prefix("---\r\n"))
        && let Some(end) = rest.find("\n---")
    {
        for line in rest[..end].lines() {
            if let Some(val) = line.trim().strip_prefix("description:") {
                let clean = val.trim().trim_matches(['"', '\'']).trim();
                if !clean.is_empty() {
                    return clean.to_string();
                }
            }
        }
    }
    strip_frontmatter(raw)
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with('#'))
        .map(|l| l.chars().take(100).collect())
        .unwrap_or_default()
}

fn truncate_str(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let cut: String = s.chars().take(max_chars).collect();
    format!("{cut}\n...[truncated]")
}

pub fn create_worktree(home: &Path, workdir: &Path) -> Result<PathBuf> {
    let top = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(workdir)
        .output()?;
    if !top.status.success() {
        return Err(NeoError::Message(
            "--worktree requires running inside a git repository".into(),
        ));
    }
    let repo_root = PathBuf::from(String::from_utf8_lossy(&top.stdout).trim());
    let short = &Uuid::new_v4().simple().to_string()[..8];
    let branch = format!("neo/{short}");
    let wt_dir = home.join("worktrees").join(short);
    fs::create_dir_all(home.join("worktrees"))?;
    let out = Command::new("git")
        .args(["worktree", "add", "-b", &branch])
        .arg(&wt_dir)
        .arg("HEAD")
        .current_dir(&repo_root)
        .output()?;
    if !out.status.success() {
        return Err(NeoError::Message(format!(
            "git worktree add failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(wt_dir)
}

pub fn detect_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

pub fn queue_image_view(session_dir: &Path, image_path: &Path, max_bytes: usize) -> Result<String> {
    let meta = fs::metadata(image_path)?;
    if !meta.is_file() {
        return Err(NeoError::Message(format!(
            "image path is not a regular file: {}",
            image_path.display()
        )));
    }
    if meta.len() > max_bytes as u64 {
        return Err(NeoError::Message(format!(
            "image exceeds max size ({} > {} bytes)",
            meta.len(),
            max_bytes
        )));
    }
    let mut raw = Vec::with_capacity(meta.len() as usize);
    File::open(image_path)?
        .take(max_bytes as u64 + 1)
        .read_to_end(&mut raw)?;
    if raw.len() > max_bytes {
        return Err(NeoError::Message(format!(
            "image exceeds max size ({} > {} bytes)",
            raw.len(),
            max_bytes
        )));
    }
    let mime = detect_image_mime(&raw).ok_or_else(|| {
        NeoError::Message("unsupported image format (expected PNG/JPEG/GIF/WebP)".into())
    })?;
    let queue_path = session_dir.join("pending_images.json");
    let mut items: Vec<PendingImage> = fs::read_to_string(&queue_path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    items.push(PendingImage {
        path: image_path.display().to_string(),
        mime: mime.to_string(),
        data_b64: STANDARD.encode(&raw),
    });
    write_atomic(&queue_path, &serde_json::to_vec_pretty(&items)?)?;
    Ok(format!(
        "queued {} ({mime}, {} KB) for next turn",
        image_path.display(),
        raw.len().div_ceil(1024)
    ))
}

pub fn take_pending_images(session_dir: &Path) -> Vec<PendingImage> {
    let queue_path = session_dir.join("pending_images.json");
    let items: Vec<PendingImage> = fs::read_to_string(&queue_path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    if !items.is_empty() {
        let _ = fs::remove_file(&queue_path);
    }
    items
}

pub fn collect_session_metas(home: &Path, limit: usize) -> Vec<(String, SessionMeta)> {
    collect_session_metas_for_workdir(home, None, limit)
}

pub fn collect_session_metas_for_workdir(
    home: &Path,
    workdir: Option<&Path>,
    limit: usize,
) -> Vec<(String, SessionMeta)> {
    let Ok(entries) = fs::read_dir(home.join("sessions")) else {
        return Vec::new();
    };
    let target = workdir.map(|w| fs::canonicalize(w).unwrap_or_else(|_| w.to_path_buf()));
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let p = entry.path().join(".state").join("meta.json");
        if let Ok(raw) = fs::read_to_string(p)
            && let Ok(meta) = serde_json::from_str::<SessionMeta>(&raw)
        {
            if let Some(ref want) = target {
                let mdir = fs::canonicalize(&meta.workdir).unwrap_or_else(|_| meta.workdir.clone());
                if &mdir != want {
                    continue;
                }
            }
            out.push((entry.file_name().to_string_lossy().into_owned(), meta));
        }
    }
    out.sort_by(|a, b| b.0.cmp(&a.0));
    out.truncate(limit);
    out
}

pub fn default_neo_bin() -> String {
    std::env::current_exe()
        .ok()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "neo".to_string())
}

pub fn default_home() -> PathBuf {
    neo_home()
}

#[cfg(test)]
mod tests {
    use super::{Config, format_utc_stamp};

    #[test]
    fn default_config_keeps_bash_as_sole_default_tool() {
        assert_eq!(Config::default().tools, vec!["bash".to_string()]);
    }

    #[test]
    fn utc_stamp_formats_epoch_leap_day_and_year_boundaries() {
        assert_eq!(format_utc_stamp(0), "19700101-000000");
        // 2024-02-29 23:59:59 UTC (leap year)
        assert_eq!(format_utc_stamp(1_709_251_199), "20240229-235959");
        // 2024-03-01 00:00:00 UTC
        assert_eq!(format_utc_stamp(1_709_251_200), "20240301-000000");
        // 2025-12-31 23:59:59 UTC
        assert_eq!(format_utc_stamp(1_767_225_599), "20251231-235959");
        // 2026-01-01 00:00:00 UTC
        assert_eq!(format_utc_stamp(1_767_225_600), "20260101-000000");
    }
}
