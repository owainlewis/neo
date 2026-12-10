use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::session::{Config, McpServerConfig, SkillEntry, collect_skills_from_dir, write_atomic};
use crate::{NeoError, Result};

const MAX_PLUGIN_PROMPT_CHARS: usize = 10_000;

/// Built-in opt-in tools that plugins or users may toggle.
/// `bash` is always enabled as the sole default execution tool.
pub const OPTIONAL_TOOLS: &[(&str, &str)] = &[(
    "subagent",
    "Run isolated in-process subagents in parallel for independent subtasks",
)];

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PluginManifest {
    pub name: String,
    pub version: Option<String>,
    pub description: Option<String>,
    /// Relative path inside the plugin directory to a Markdown prompt snippet.
    pub prompt: Option<String>,
    /// Inline prompt text appended when the plugin is enabled.
    pub prompt_append: Option<String>,
    /// Relative directory containing `<skill>/SKILL.md` entries (defaults to `skills`).
    pub skills_dir: Option<String>,
    /// Lazy MCP servers contributed by this plugin (accessible via `neo mcp`).
    pub mcp_servers: BTreeMap<String, McpServerConfig>,
    /// Optional built-in tools requested while this plugin is enabled (e.g. `subagent`).
    pub tools: Vec<String>,
    /// Relative path inside the plugin directory to an executable `pre_bash` hook.
    pub pre_bash_hook: Option<String>,
}

#[derive(Debug, Clone)]
pub struct PluginEntry {
    pub name: String,
    pub dir: PathBuf,
    pub scope: &'static str,
    pub enabled: bool,
    pub manifest: PluginManifest,
    pub load_error: Option<String>,
}

impl PluginEntry {
    pub fn capabilities_summary(&self) -> String {
        let mut caps = Vec::new();
        let skills = self.skills();
        if !skills.is_empty() {
            caps.push(format!("{} skill(s)", skills.len()));
        }
        if !self.manifest.mcp_servers.is_empty() {
            caps.push(format!("{} mcp", self.manifest.mcp_servers.len()));
        }
        if self.prompt_text().is_some() {
            caps.push("prompt".to_string());
        }
        if self.resolved_pre_bash_hook().is_some() {
            caps.push("hook".to_string());
        }
        let tools: Vec<&str> = self
            .manifest
            .tools
            .iter()
            .filter(|t| is_optional_tool(t))
            .map(String::as_str)
            .collect();
        if !tools.is_empty() {
            caps.push(format!("tools:{}", tools.join(",")));
        }
        if caps.is_empty() {
            "empty".to_string()
        } else {
            caps.join(", ")
        }
    }

    pub fn skills(&self) -> Vec<SkillEntry> {
        if self.load_error.is_some() {
            return Vec::new();
        }
        let rel = self.manifest.skills_dir.as_deref().unwrap_or("skills");
        let Some(skills_path) = resolve_inside_dir(&self.dir, rel) else {
            return Vec::new();
        };
        if !skills_path.is_dir() {
            return Vec::new();
        }
        let mut map = BTreeMap::new();
        collect_skills_from_dir(&skills_path, "plugin", &mut map);
        map.into_values().collect()
    }

    pub fn prompt_text(&self) -> Option<String> {
        if self.load_error.is_some() {
            return None;
        }
        let mut parts = Vec::new();
        if let Some(rel) = self.manifest.prompt.as_deref()
            && let Some(path) = resolve_inside_dir(&self.dir, rel)
            && let Ok(text) = fs::read_to_string(&path)
        {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                parts.push(trimmed.to_string());
            }
        }
        if let Some(inline) = self.manifest.prompt_append.as_deref() {
            let trimmed = inline.trim();
            if !trimmed.is_empty() {
                parts.push(trimmed.to_string());
            }
        }
        if parts.is_empty() {
            return None;
        }
        let joined = parts.join("\n\n");
        if joined.chars().count() <= MAX_PLUGIN_PROMPT_CHARS {
            Some(joined)
        } else {
            let cut: String = joined.chars().take(MAX_PLUGIN_PROMPT_CHARS).collect();
            Some(format!("{cut}\n...[truncated]"))
        }
    }

    pub fn resolved_pre_bash_hook(&self) -> Option<String> {
        if self.load_error.is_some() {
            return None;
        }
        let rel = self.manifest.pre_bash_hook.as_deref()?;
        let path = resolve_inside_dir(&self.dir, rel)?;
        if path.is_file() {
            Some(shell_single_quote(&path.to_string_lossy()))
        } else {
            None
        }
    }
}

pub fn is_optional_tool(name: &str) -> bool {
    OPTIONAL_TOOLS.iter().any(|(t, _)| *t == name)
}

pub fn discover_plugins(
    home: &Path,
    workdir: &Path,
    trusted: bool,
    cfg: &Config,
) -> Vec<PluginEntry> {
    let mut by_name: BTreeMap<String, PluginEntry> = BTreeMap::new();
    collect_plugins_from_dir(&home.join("plugins"), "user", cfg, &mut by_name);
    if trusted {
        collect_plugins_from_dir(
            &workdir.join(".neo").join("plugins"),
            "project",
            cfg,
            &mut by_name,
        );
    }
    by_name.into_values().collect()
}

pub fn active_plugins(
    home: &Path,
    workdir: &Path,
    trusted: bool,
    cfg: &Config,
) -> Vec<PluginEntry> {
    discover_plugins(home, workdir, trusted, cfg)
        .into_iter()
        .filter(|p| p.enabled && p.load_error.is_none())
        .collect()
}

pub fn effective_skills(
    home: &Path,
    workdir: &Path,
    trusted: bool,
    cfg: &Config,
) -> Vec<SkillEntry> {
    let mut by_name: BTreeMap<String, SkillEntry> = BTreeMap::new();
    for plugin in active_plugins(home, workdir, trusted, cfg) {
        for skill in plugin.skills() {
            by_name.insert(skill.name.clone(), skill);
        }
    }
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

pub fn effective_mcp_servers(
    home: &Path,
    workdir: &Path,
    trusted: bool,
    cfg: &Config,
) -> BTreeMap<String, McpServerConfig> {
    let mut merged = BTreeMap::new();
    for plugin in active_plugins(home, workdir, trusted, cfg) {
        for (name, spec) in plugin.manifest.mcp_servers {
            merged.insert(name, spec);
        }
    }
    for (name, spec) in &cfg.mcp_servers {
        merged.insert(name.clone(), spec.clone());
    }
    merged
}

pub fn effective_plugin_prompts(plugins: &[PluginEntry]) -> Vec<(String, String)> {
    plugins
        .iter()
        .filter(|p| p.enabled && p.load_error.is_none())
        .filter_map(|p| p.prompt_text().map(|text| (p.name.clone(), text)))
        .collect()
}

pub fn effective_pre_bash_hook(cfg: &Config, plugins: &[PluginEntry]) -> Option<String> {
    if cfg.pre_bash_hook.is_some() {
        return cfg.pre_bash_hook.clone();
    }
    plugins
        .iter()
        .filter(|p| p.enabled && p.load_error.is_none())
        .find_map(PluginEntry::resolved_pre_bash_hook)
}

pub fn effective_tools(cfg: &Config, plugins: &[PluginEntry]) -> Vec<String> {
    let mut tools = Vec::new();
    tools.push("bash".to_string());
    for t in &cfg.tools {
        if t != "bash" && !tools.contains(t) {
            tools.push(t.clone());
        }
    }
    for plugin in plugins {
        if !plugin.enabled || plugin.load_error.is_some() {
            continue;
        }
        for t in &plugin.manifest.tools {
            if is_optional_tool(t) && !tools.contains(t) {
                tools.push(t.clone());
            }
        }
    }
    tools
}

/// Validate a plugin name (alphanumeric, `-`, `_`, no path separators).
pub fn validate_plugin_name(name: &str) -> Result<()> {
    let valid = !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        && !name.starts_with('-');
    if !valid {
        return Err(NeoError::Message(format!(
            "invalid plugin name `{name}` (use letters, digits, `-`, or `_`)"
        )));
    }
    Ok(())
}

/// Scaffold a minimal ready-to-edit plugin under `<home>/plugins/<name>/`.
pub fn scaffold_plugin(home: &Path, name: &str) -> Result<PathBuf> {
    validate_plugin_name(name)?;
    let dir = home.join("plugins").join(name);
    if dir.join("plugin.json").exists() {
        return Err(NeoError::Message(format!(
            "plugin `{name}` already exists at {}",
            dir.display()
        )));
    }
    let manifest = PluginManifest {
        name: name.to_string(),
        version: Some("0.1.0".to_string()),
        description: Some(format!("Custom Neo plugin `{name}`")),
        prompt: Some("prompt.md".to_string()),
        prompt_append: None,
        skills_dir: Some("skills".to_string()),
        mcp_servers: BTreeMap::new(),
        tools: Vec::new(),
        pre_bash_hook: None,
    };
    let mut json_bytes = serde_json::to_vec_pretty(&manifest)?;
    json_bytes.push(b'\n');
    write_atomic(&dir.join("plugin.json"), &json_bytes)?;

    let prompt_md = format!(
        "<!-- Optional system prompt snippet for the `{name}` plugin. Leave empty if unused. -->\n"
    );
    write_atomic(&dir.join("prompt.md"), prompt_md.as_bytes())?;

    let skill_md = format!(
        "---\ndescription: Example skill from the {name} plugin\n---\n\n# {name} example\n\nDescribe what this skill does when invoked with `/{name}-example`.\n"
    );
    write_atomic(
        &dir.join("skills")
            .join(format!("{name}-example"))
            .join("SKILL.md"),
        skill_md.as_bytes(),
    )?;
    Ok(dir)
}

fn collect_plugins_from_dir(
    root: &Path,
    scope: &'static str,
    cfg: &Config,
    out: &mut BTreeMap<String, PluginEntry>,
) {
    let Ok(canon_root) = fs::canonicalize(root) else {
        return;
    };
    let Ok(entries) = fs::read_dir(&canon_root) else {
        return;
    };
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let dir_name = entry.file_name().to_string_lossy().into_owned();
        let Ok(canon_dir) = fs::canonicalize(&dir) else {
            continue;
        };
        if !canon_dir.starts_with(&canon_root) {
            let enabled = cfg.is_plugin_enabled(&dir_name);
            out.insert(
                dir_name.clone(),
                PluginEntry {
                    name: dir_name,
                    dir,
                    scope,
                    enabled,
                    manifest: PluginManifest::default(),
                    load_error: Some("plugin directory escapes plugins root".to_string()),
                },
            );
            continue;
        }
        let manifest_path = canon_dir.join("plugin.json");
        if !manifest_path.is_file() {
            continue;
        }
        let Ok(canon_manifest) = fs::canonicalize(&manifest_path) else {
            continue;
        };
        if !canon_manifest.starts_with(&canon_dir) {
            let enabled = cfg.is_plugin_enabled(&dir_name);
            out.insert(
                dir_name.clone(),
                PluginEntry {
                    name: dir_name,
                    dir: canon_dir,
                    scope,
                    enabled,
                    manifest: PluginManifest::default(),
                    load_error: Some("plugin.json escapes plugin directory".to_string()),
                },
            );
            continue;
        }
        match fs::read_to_string(&canon_manifest) {
            Ok(raw) => match serde_json::from_str::<PluginManifest>(&raw) {
                Ok(mut manifest) => {
                    if manifest.name.trim().is_empty() {
                        manifest.name = dir_name.clone();
                    }
                    if let Err(e) = validate_plugin_name(&manifest.name) {
                        let enabled = cfg.is_plugin_enabled(&dir_name);
                        out.insert(
                            dir_name.clone(),
                            PluginEntry {
                                name: dir_name,
                                dir: canon_dir,
                                scope,
                                enabled,
                                manifest: PluginManifest::default(),
                                load_error: Some(e.to_string()),
                            },
                        );
                        continue;
                    }
                    let name = manifest.name.clone();
                    let enabled = cfg.is_plugin_enabled(&name);
                    out.insert(
                        name.clone(),
                        PluginEntry {
                            name,
                            dir: canon_dir,
                            scope,
                            enabled,
                            manifest,
                            load_error: None,
                        },
                    );
                }
                Err(e) => {
                    let enabled = cfg.is_plugin_enabled(&dir_name);
                    out.insert(
                        dir_name.clone(),
                        PluginEntry {
                            name: dir_name,
                            dir: canon_dir,
                            scope,
                            enabled,
                            manifest: PluginManifest::default(),
                            load_error: Some(format!("invalid plugin.json: {e}")),
                        },
                    );
                }
            },
            Err(e) => {
                let enabled = cfg.is_plugin_enabled(&dir_name);
                out.insert(
                    dir_name.clone(),
                    PluginEntry {
                        name: dir_name,
                        dir: canon_dir,
                        scope,
                        enabled,
                        manifest: PluginManifest::default(),
                        load_error: Some(format!("failed to read plugin.json: {e}")),
                    },
                );
            }
        }
    }
}

fn shell_single_quote(raw: &str) -> String {
    let mut quoted = String::with_capacity(raw.len() + 2);
    quoted.push('\'');
    for ch in raw.chars() {
        if ch == '\'' {
            quoted.push_str("'\\''");
        } else {
            quoted.push(ch);
        }
    }
    quoted.push('\'');
    quoted
}

/// Resolve a relative path strictly inside `base`, rejecting absolute paths, `..`,
/// and symlinks pointing outside `base`.
pub fn resolve_inside_dir(base: &Path, rel: &str) -> Option<PathBuf> {
    let rel_path = Path::new(rel);
    if rel.trim().is_empty() || rel_path.is_absolute() {
        return None;
    }
    for comp in rel_path.components() {
        if matches!(
            comp,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        ) {
            return None;
        }
    }
    let joined = base.join(rel_path);
    let canon_base = fs::canonicalize(base).ok()?;
    let canon_joined = fs::canonicalize(&joined).ok()?;
    if canon_joined.starts_with(&canon_base) {
        Some(canon_joined)
    } else {
        None
    }
}
