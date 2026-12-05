//! neo's single configuration file: `./neo.yaml`, then `~/.neo/config.yaml`,
//! then the embedded default. The first file found wins; files are never
//! merged. Port of `internal/config`.

use crate::gofmt::quote;
use crate::paths::{self, read_file};
use serde::de::{self, Deserializer, Visitor};
use serde::Deserialize;
use std::fmt;
use std::path::{Path, PathBuf};

const PROJECT_CONFIG_NAME: &str = "neo.yaml";
const USER_CONFIG_DIR: &str = ".neo";
const USER_CONFIG_NAME: &str = "config.yaml";

pub const DEFAULT_PROVIDER: &str = "anthropic";
pub const DEFAULT_MODEL: &str = "claude-opus-5";
pub const DEFAULT_OPENAI_MODEL: &str = "gpt-6.1-sol";
pub const DEFAULT_CODEX_MODEL: &str = "gpt-6.1-sol";
pub const DEFAULT_OPENROUTER_MODEL: &str = "anthropic/claude-sonnet-5";
pub const DEFAULT_GOOGLE_MODEL: &str = "gemini-3.5-flash";

/// `openai_auth` modes.
pub const OPENAI_AUTH_API_KEY: &str = "api_key";
pub const OPENAI_AUTH_SUBSCRIPTION: &str = "subscription";

/// The embedded default configuration, shared with the Go implementation.
pub const EMBEDDED_CONFIG_YAML: &str =
    include_str!("../../../../internal/config/defaults/neo.yaml");

/// A configuration error. `Display` is the complete user-facing message
/// (`<source>: <problem>`), matching the Go implementation.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct Error(String);

/// The parsed configuration, with defaults applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// LLM backend: "anthropic" (default), "openai", "openrouter" or "google".
    /// Any other value is kept as written; the CLI reports it.
    pub provider: String,
    /// How the "openai" provider authenticates: "api_key" or "subscription".
    /// Empty when unset and the provider is not "openai".
    pub openai_auth: String,
    pub model: String,
    /// Optional backend for chat-spawned subagents; both fields are empty
    /// when subagents follow the coordinator.
    pub subagents: Backend,
    pub features: Features,
    pub compaction: Compaction,
    /// Interactive confirmation rules: trimmed, de-duplicated, never empty.
    pub tool_approvals: Vec<String>,
    pub output: Output,
    source: String,
}

/// A provider and model pair.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Backend {
    pub provider: String,
    pub model: String,
}

/// Tri-state feature flags: `None` means "absent from the file".
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Features {
    pub agents_file: Option<bool>,
    pub skills: Option<bool>,
    pub prompt_caching: Option<bool>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Compaction {
    /// Manual override for the model's context window; 0 when unset.
    pub context_window_tokens: i64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Output {
    pub verbose: Option<bool>,
}

impl Config {
    /// Load `./neo.yaml`, else `$HOME/.neo/config.yaml`, else the embedded
    /// default.
    pub fn load() -> Result<Config, Error> {
        Self::load_from(Path::new(""), paths::home_dir().as_deref())
    }

    /// [`Config::load`] with the project directory and home directory given
    /// explicitly. The project file is still reported as `neo.yaml`.
    pub fn load_from(cwd: &Path, home: Option<&Path>) -> Result<Config, Error> {
        for (label, path) in config_paths(cwd, home) {
            let bytes = match read_file(&path) {
                Ok(bytes) => bytes,
                Err(err) if paths::is_not_exist(&err) => continue,
                Err(mut err) => {
                    err.path = PathBuf::from(&label);
                    return Err(Error(format!("read {label}: {err}")));
                }
            };
            let mut cfg = Self::parse(&bytes, &label)?;
            cfg.source = label;
            return Ok(cfg);
        }
        Self::embedded()
    }

    /// The embedded default configuration (source "embedded").
    pub fn embedded() -> Result<Config, Error> {
        let mut cfg = Self::parse(EMBEDDED_CONFIG_YAML.as_bytes(), "embedded:neo.yaml")?;
        cfg.source = "embedded".to_string();
        Ok(cfg)
    }

    /// Parse and validate one configuration document. `source` prefixes every
    /// error message and becomes [`Config::source`].
    pub fn parse(yaml: &[u8], source: &str) -> Result<Config, Error> {
        let fail = |message: String| Error(format!("{source}: {message}"));

        // Removed keys are detected before normal decoding so their migration
        // message wins over any type error inside them.
        let keys = first_document::<serde_yaml_ng::Value>(yaml).map_err(&fail)?;
        match keys {
            None | Some(serde_yaml_ng::Value::Null) => {}
            Some(serde_yaml_ng::Value::Mapping(map)) => {
                if map.contains_key("permissions") {
                    return Err(fail(
                        "permissions has been removed; use tool_approvals for optional interactive confirmations"
                            .to_string(),
                    ));
                }
                if map.contains_key("phases") {
                    return Err(fail(
                        "phases has been removed; put each prompt in .neo/skills/<name>/SKILL.md (a skill named design, plan, build, or review replaces the built-in one)"
                            .to_string(),
                    ));
                }
            }
            Some(other) => {
                return Err(fail(format!(
                    "yaml: cannot unmarshal {} into a configuration mapping",
                    yaml_kind(&other)
                )));
            }
        }

        let raw = first_document::<Option<RawConfig>>(yaml)
            .map_err(&fail)?
            .flatten()
            .unwrap_or_default();

        let mut provider = raw.provider.unwrap_or_default();
        if provider.is_empty() {
            provider = DEFAULT_PROVIDER.to_string();
        }
        let mut openai_auth = raw.openai_auth.unwrap_or_default();
        if provider == "openai" && openai_auth.is_empty() {
            openai_auth = OPENAI_AUTH_API_KEY.to_string();
        }
        if !matches!(
            openai_auth.as_str(),
            "" | OPENAI_AUTH_API_KEY | OPENAI_AUTH_SUBSCRIPTION
        ) {
            return Err(fail(format!(
                "openai_auth must be one of {}, {} (got {})",
                quote(OPENAI_AUTH_API_KEY),
                quote(OPENAI_AUTH_SUBSCRIPTION),
                quote(&openai_auth)
            )));
        }
        let mut model = raw.model.unwrap_or_default();
        if model.is_empty() {
            model = default_model_for(&provider, &openai_auth).to_string();
        }

        let raw_subagents = raw.subagents.unwrap_or_default();
        let mut subagents = Backend {
            provider: raw_subagents.provider.unwrap_or_default(),
            model: raw_subagents.model.unwrap_or_default(),
        };
        if !subagents.provider.is_empty() || !subagents.model.is_empty() {
            if subagents.provider.is_empty() {
                subagents.provider = provider.clone();
            }
            if !known_provider(&subagents.provider) {
                return Err(fail(format!(
                    "subagents.provider must be one of {}, {}, {}, {} (got {})",
                    quote("anthropic"),
                    quote("openai"),
                    quote("openrouter"),
                    quote("google"),
                    quote(&subagents.provider)
                )));
            }
            if subagents.model.is_empty() {
                subagents.model = default_model_for(&subagents.provider, &openai_auth).to_string();
            }
        }

        let mut tool_approvals: Vec<String> = Vec::new();
        // A null entry is dropped by yaml.v3 before validation, so indices
        // count the remaining entries.
        let entries = raw.tool_approvals.unwrap_or_default();
        for (i, entry) in entries.iter().flatten().enumerate() {
            let entry = entry.trim();
            if entry.is_empty() {
                return Err(fail(format!("tool_approvals[{i}] must not be empty")));
            }
            if !tool_approvals.iter().any(|seen| seen == entry) {
                tool_approvals.push(entry.to_string());
            }
        }

        let features = raw.features.unwrap_or_default();
        Ok(Config {
            provider,
            openai_auth,
            model,
            subagents,
            features: Features {
                agents_file: features.agents_file.0,
                skills: features.skills.0,
                prompt_caching: features.prompt_caching.0,
            },
            compaction: Compaction {
                context_window_tokens: raw.compaction.unwrap_or_default().context_window_tokens.0,
            },
            tool_approvals,
            output: Output {
                verbose: raw.output.unwrap_or_default().verbose.0,
            },
            source: source.to_string(),
        })
    }

    /// Where this configuration came from: "embedded", `neo.yaml` for the
    /// project file, or the full path of the home file.
    pub fn source(&self) -> &str {
        &self.source
    }

    /// Whether subagents use a backend independent of the coordinator.
    pub fn subagents_configured(&self) -> bool {
        !self.subagents.provider.is_empty() || !self.subagents.model.is_empty()
    }

    /// Whether the openai provider authenticates with a ChatGPT/Codex
    /// subscription rather than an API key.
    pub fn subscription_auth(&self) -> bool {
        self.provider == "openai" && self.openai_auth == OPENAI_AUTH_SUBSCRIPTION
    }

    /// AGENTS.md loading (default: on).
    pub fn agents_file_enabled(&self) -> bool {
        self.features.agents_file.unwrap_or(true)
    }

    /// Skill discovery and expansion (default: on).
    pub fn skills_enabled(&self) -> bool {
        self.features.skills.unwrap_or(true)
    }

    /// Prompt caching of the static system prompt (default: on).
    pub fn prompt_caching_enabled(&self) -> bool {
        self.features.prompt_caching.unwrap_or(true)
    }

    /// Full tool output rendering (default: off).
    pub fn verbose_enabled(&self) -> bool {
        self.output.verbose.unwrap_or(false)
    }
}

/// The files to try, in order, as `(source label, path to read)`.
fn config_paths(cwd: &Path, home: Option<&Path>) -> Vec<(String, PathBuf)> {
    let mut out = vec![(
        PROJECT_CONFIG_NAME.to_string(),
        cwd.join(PROJECT_CONFIG_NAME),
    )];
    if let Some(home) = home.filter(|h| !h.as_os_str().is_empty()) {
        let path = home.join(USER_CONFIG_DIR).join(USER_CONFIG_NAME);
        out.push((path.to_string_lossy().into_owned(), path));
    }
    out
}

/// Whether `provider` is one of the four built-in backends.
pub fn known_provider(provider: &str) -> bool {
    matches!(provider, "anthropic" | "openai" | "openrouter" | "google")
}

/// The model used when the configuration names none. Unknown providers get
/// the Anthropic default.
pub fn default_model_for(provider: &str, openai_auth: &str) -> &'static str {
    match provider {
        "openai" if openai_auth == OPENAI_AUTH_SUBSCRIPTION => DEFAULT_CODEX_MODEL,
        "openai" => DEFAULT_OPENAI_MODEL,
        "openrouter" => DEFAULT_OPENROUTER_MODEL,
        "google" => DEFAULT_GOOGLE_MODEL,
        _ => DEFAULT_MODEL,
    }
}

/// Decode the first YAML document of `yaml`, like yaml.v3's `Unmarshal`.
/// `None` when the input holds no document at all. Errors carry Go's `yaml: `
/// prefix followed by the YAML library's own message.
pub(crate) fn first_document<T: de::DeserializeOwned>(yaml: &[u8]) -> Result<Option<T>, String> {
    match serde_yaml_ng::Deserializer::from_slice(yaml).next() {
        None => Ok(None),
        Some(document) => T::deserialize(document)
            .map(Some)
            .map_err(|e| format!("yaml: {e}")),
    }
}

fn yaml_kind(value: &serde_yaml_ng::Value) -> &'static str {
    match value {
        serde_yaml_ng::Value::Null => "!!null",
        serde_yaml_ng::Value::Bool(_) => "!!bool",
        serde_yaml_ng::Value::Number(_) => "!!int",
        serde_yaml_ng::Value::String(_) => "!!str",
        serde_yaml_ng::Value::Sequence(_) => "!!seq",
        serde_yaml_ng::Value::Mapping(_) => "!!map",
        serde_yaml_ng::Value::Tagged(_) => "a tagged value",
    }
}

// Wire shapes. Every field is optional and nullable, as in Go where a null
// leaves the zero value. `String` fields take any scalar's text (yaml.v3
// decodes `model: 5` as "5"); unknown keys are ignored.

#[derive(Debug, Default, Deserialize)]
struct RawConfig {
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    openai_auth: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    subagents: Option<RawBackend>,
    #[serde(default)]
    features: Option<RawFeatures>,
    #[serde(default)]
    compaction: Option<RawCompaction>,
    #[serde(default)]
    tool_approvals: Option<Vec<Option<String>>>,
    #[serde(default)]
    output: Option<RawOutput>,
}

#[derive(Debug, Default, Deserialize)]
struct RawBackend {
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    model: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct RawFeatures {
    #[serde(default)]
    agents_file: YamlBool,
    #[serde(default)]
    skills: YamlBool,
    #[serde(default)]
    prompt_caching: YamlBool,
}

#[derive(Debug, Default, Deserialize)]
struct RawCompaction {
    #[serde(default)]
    context_window_tokens: YamlInt,
}

#[derive(Debug, Default, Deserialize)]
struct RawOutput {
    #[serde(default)]
    verbose: YamlBool,
}

/// A `*bool` as yaml.v3 decodes it: YAML 1.2 booleans, plus the YAML 1.1
/// words (`yes`, `on`, `no`, `off`, ...) that yaml.v3 still accepts for a
/// typed bool. Null is "unset".
#[derive(Debug, Default)]
struct YamlBool(Option<bool>);

impl<'de> Deserialize<'de> for YamlBool {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct BoolVisitor;
        impl Visitor<'_> for BoolVisitor {
            type Value = YamlBool;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a boolean")
            }
            fn visit_bool<E: de::Error>(self, v: bool) -> Result<YamlBool, E> {
                Ok(YamlBool(Some(v)))
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<YamlBool, E> {
                match v {
                    "y" | "Y" | "yes" | "Yes" | "YES" | "on" | "On" | "ON" => {
                        Ok(YamlBool(Some(true)))
                    }
                    "n" | "N" | "no" | "No" | "NO" | "off" | "Off" | "OFF" => {
                        Ok(YamlBool(Some(false)))
                    }
                    _ => Err(E::invalid_type(de::Unexpected::Str(v), &self)),
                }
            }
            fn visit_unit<E: de::Error>(self) -> Result<YamlBool, E> {
                Ok(YamlBool(None))
            }
            fn visit_none<E: de::Error>(self) -> Result<YamlBool, E> {
                Ok(YamlBool(None))
            }
        }
        deserializer.deserialize_any(BoolVisitor)
    }
}

/// An `int` as yaml.v3 decodes it: integers, integral floats (`1e6`) and
/// digit groups separated by underscores (`1_000_000`). Null is 0.
#[derive(Debug, Default)]
struct YamlInt(i64);

impl<'de> Deserialize<'de> for YamlInt {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct IntVisitor;
        impl Visitor<'_> for IntVisitor {
            type Value = YamlInt;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an integer")
            }
            fn visit_i64<E: de::Error>(self, v: i64) -> Result<YamlInt, E> {
                Ok(YamlInt(v))
            }
            fn visit_u64<E: de::Error>(self, v: u64) -> Result<YamlInt, E> {
                i64::try_from(v)
                    .map(YamlInt)
                    .map_err(|_| E::invalid_value(de::Unexpected::Unsigned(v), &self))
            }
            fn visit_f64<E: de::Error>(self, v: f64) -> Result<YamlInt, E> {
                if v.fract() == 0.0 && v.abs() < 9.0e18 {
                    Ok(YamlInt(v as i64))
                } else {
                    Err(E::invalid_type(de::Unexpected::Float(v), &self))
                }
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<YamlInt, E> {
                // A plain scalar such as 1_000_000 reaches us as a string; a
                // string without underscores must have been quoted, which
                // yaml.v3 rejects for an int field.
                if v.contains('_') {
                    if let Ok(n) = v.replace('_', "").parse::<i64>() {
                        return Ok(YamlInt(n));
                    }
                }
                Err(E::invalid_type(de::Unexpected::Str(v), &self))
            }
            fn visit_unit<E: de::Error>(self) -> Result<YamlInt, E> {
                Ok(YamlInt(0))
            }
            fn visit_none<E: de::Error>(self) -> Result<YamlInt, E> {
                Ok(YamlInt(0))
            }
        }
        deserializer.deserialize_any(IntVisitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// Load `yaml` as the project file of a fresh directory whose home has no
    /// configuration.
    fn load(yaml: &str) -> Result<Config, Error> {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("neo.yaml"), yaml).unwrap();
        Config::load_from(dir.path(), Some(dir.path()))
    }

    fn ok(yaml: &str) -> Config {
        load(yaml).unwrap_or_else(|e| panic!("load {yaml:?}: {e}"))
    }

    fn err(yaml: &str) -> String {
        load(yaml).unwrap_err().to_string()
    }

    // Go: TestConfigPathsSkipUserConfigWhenHomeIsEmpty
    #[test]
    fn config_paths_skip_user_config_when_home_is_empty() {
        let labels = |home: Option<&Path>| -> Vec<String> {
            config_paths(Path::new(""), home)
                .into_iter()
                .map(|(label, _)| label)
                .collect()
        };
        assert_eq!(labels(None), ["neo.yaml"]);
        assert_eq!(labels(Some(Path::new(""))), ["neo.yaml"]);
        assert_eq!(
            labels(Some(Path::new("/home/u"))),
            ["neo.yaml", "/home/u/.neo/config.yaml"]
        );
        assert_eq!(
            config_paths(Path::new(""), None)[0].1,
            PathBuf::from("neo.yaml")
        );
    }

    // Go: TestLoad_FallsBackToEmbeddedWhenNoLocalConfig
    #[test]
    fn falls_back_to_embedded_when_no_local_config() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = Config::load_from(dir.path(), Some(dir.path())).unwrap();
        assert_eq!(cfg.source(), "embedded");
        assert_eq!(cfg.provider, "anthropic");
        assert_eq!(cfg.model, DEFAULT_MODEL);
        assert_eq!(cfg.openai_auth, "");
        assert_eq!(cfg.compaction.context_window_tokens, 200_000);
        assert_eq!(cfg.features.agents_file, Some(true));
        assert_eq!(cfg.output.verbose, Some(false));
        assert!(cfg.tool_approvals.is_empty());
        assert!(!cfg.subagents_configured());
        assert_eq!(cfg, Config::embedded().unwrap());
        // No home at all behaves the same.
        assert_eq!(
            Config::load_from(dir.path(), None).unwrap().source(),
            "embedded"
        );
    }

    // Go: TestLoad_RejectsRemovedPhasesKey
    #[test]
    fn rejects_removed_phases_key() {
        assert_eq!(
            err("phases:\n  security:\n    prompt: inspect\n"),
            "neo.yaml: phases has been removed; put each prompt in .neo/skills/<name>/SKILL.md (a skill named design, plan, build, or review replaces the built-in one)"
        );
        // Detected before normal decoding, whatever else is wrong.
        assert!(err("model: [a]\nphases: x\n").contains("phases has been removed"));
    }

    // Go: TestPermissions_RejectsRemovedConfigWithMigration
    #[test]
    fn rejects_removed_permissions_key() {
        for yaml in [
            "model: m\npermissions:\n  mode: readonly\n",
            "permissions: {}\n",
        ] {
            assert_eq!(
                err(yaml),
                "neo.yaml: permissions has been removed; use tool_approvals for optional interactive confirmations"
            );
        }
        // permissions is reported in preference to phases.
        assert!(err("phases: {}\npermissions: {}\n").contains("permissions has been removed"));
    }

    // Go: TestLoad_PrefersProjectConfig
    #[test]
    fn prefers_project_config_without_merging() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        fs::create_dir_all(home.join(".neo")).unwrap();
        fs::write(
            home.join(".neo/config.yaml"),
            "provider: openrouter\nmodel: vendor/home-model\n",
        )
        .unwrap();

        let cfg = Config::load_from(dir.path(), Some(&home)).unwrap();
        assert_eq!(
            cfg.source(),
            home.join(".neo/config.yaml").to_string_lossy()
        );
        assert_eq!(
            (cfg.provider.as_str(), cfg.model.as_str()),
            ("openrouter", "vendor/home-model")
        );

        fs::write(dir.path().join("neo.yaml"), "provider: google\n").unwrap();
        let cfg = Config::load_from(dir.path(), Some(&home)).unwrap();
        assert_eq!(cfg.source(), "neo.yaml");
        // The model is not inherited from the home file: first file wins.
        assert_eq!(
            (cfg.provider.as_str(), cfg.model.as_str()),
            ("google", "gemini-3.5-flash")
        );
    }

    #[test]
    fn home_config_errors_name_the_full_path() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        fs::create_dir_all(home.join(".neo")).unwrap();
        fs::write(home.join(".neo/config.yaml"), "permissions: {}\n").unwrap();
        assert_eq!(
            Config::load_from(dir.path(), Some(&home)).unwrap_err().to_string(),
            format!(
                "{}/.neo/config.yaml: permissions has been removed; use tool_approvals for optional interactive confirmations",
                home.display()
            )
        );
    }

    #[test]
    fn unreadable_config_is_an_error_not_a_fallback() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("neo.yaml")).unwrap();
        // Observed from the Go binary.
        assert_eq!(
            Config::load_from(dir.path(), None).unwrap_err().to_string(),
            "read neo.yaml: read neo.yaml: is a directory"
        );
    }

    // Go: TestLoad_RejectsInvalidYAML
    #[test]
    fn rejects_invalid_yaml() {
        for yaml in ["model: [unclosed\n", "provider: [unclosed\n"] {
            let message = err(yaml);
            assert!(message.starts_with("neo.yaml: yaml: "), "{message}");
            assert!(message.len() > "neo.yaml: yaml: ".len(), "{message}");
        }
    }

    #[test]
    fn rejects_wrong_types() {
        for yaml in [
            "model:\n  - a\n  - b\n",
            "features: 5\n",
            "features:\n  skills: \"false\"\n",
            "features:\n  skills: maybe\n",
            "compaction:\n  context_window_tokens: \"5\"\n",
            "compaction:\n  context_window_tokens: 1.5\n",
            "tool_approvals: git\n",
            "subagents: []\n",
            "model: a\nmodel: b\n",
            "just a scalar\n",
            "- a\n- b\n",
        ] {
            let message = err(yaml);
            assert!(
                message.starts_with("neo.yaml: yaml: "),
                "{yaml:?}: {message}"
            );
        }
    }

    #[test]
    fn empty_and_comment_only_files_use_defaults() {
        for yaml in ["", "\n\n", "# nothing here\n", "---\n", "~\n"] {
            let cfg = ok(yaml);
            assert_eq!(cfg.source(), "neo.yaml");
            assert_eq!(
                (cfg.provider.as_str(), cfg.model.as_str()),
                ("anthropic", "claude-opus-5")
            );
            assert!(
                cfg.agents_file_enabled() && cfg.skills_enabled() && cfg.prompt_caching_enabled()
            );
            assert!(!cfg.verbose_enabled());
            assert_eq!(cfg.compaction.context_window_tokens, 0);
        }
    }

    #[test]
    fn unknown_keys_are_ignored() {
        let cfg = ok("provider: anthropic\nfuture_setting: 1\nfeatures:\n  other: true\nnested:\n  a: [1, 2]\n");
        assert_eq!(cfg.provider, "anthropic");
    }

    // Go: TestFeatures_LegacyMemoryKeyIsIgnored
    #[test]
    fn legacy_memory_key_is_ignored() {
        assert_eq!(ok("model: m\nfeatures:\n  memory: true\n").model, "m");
    }

    #[test]
    fn nulls_and_scalars_decode_like_yaml_v3() {
        // Observed from the Go binary: null leaves the default, any scalar is
        // accepted as text for a string field.
        let cfg = ok("model: 5\nprovider: ~\nfeatures:\n  skills: off\n  agents_file: Yes\n  prompt_caching:\ncompaction:\n  context_window_tokens: 1_000\noutput:\n");
        assert_eq!(
            (cfg.provider.as_str(), cfg.model.as_str()),
            ("anthropic", "5")
        );
        assert_eq!(cfg.features.skills, Some(false));
        assert_eq!(cfg.features.agents_file, Some(true));
        assert_eq!(cfg.features.prompt_caching, None);
        assert_eq!(cfg.compaction.context_window_tokens, 1000);
        assert_eq!(cfg.output.verbose, None);

        let cfg = ok("model: null\nfeatures:\ncompaction:\n  context_window_tokens: 1e6\ntool_approvals:\nsubagents:\n");
        assert_eq!(cfg.model, "claude-opus-5");
        assert_eq!(cfg.compaction.context_window_tokens, 1_000_000);
        assert!(cfg.tool_approvals.is_empty() && !cfg.subagents_configured());

        assert_eq!(
            err("model: null\nopenai_auth: 5\n"),
            "neo.yaml: openai_auth must be one of \"api_key\", \"subscription\" (got \"5\")"
        );
        assert_eq!(ok("model: true\n").model, "true");
        assert_eq!(ok("model: \"quoted name\"\n").model, "quoted name");
    }

    #[test]
    fn only_the_first_yaml_document_is_read() {
        assert_eq!(ok("model: a\n---\nmodel: b\n").model, "a");
    }

    // Go: TestLoad_DefaultsProviderToAnthropic
    #[test]
    fn defaults_provider_to_anthropic() {
        let cfg = ok("model: m\n");
        assert_eq!(cfg.provider, "anthropic");
        assert_eq!(cfg.openai_auth, "");
    }

    // Go: TestLoad_OpenAIProviderGetsOpenAIDefaultModel,
    // TestLoad_OpenRouterProviderGetsOpenRouterDefaultModel,
    // TestLoad_GoogleProviderGetsGoogleDefaultModel
    #[test]
    fn provider_default_models() {
        for (provider, model) in [
            ("anthropic", "claude-opus-5"),
            ("openai", "gpt-6.1-sol"),
            ("openrouter", "anthropic/claude-sonnet-5"),
            ("google", "gemini-3.5-flash"),
        ] {
            let cfg = ok(&format!("provider: {provider}\n"));
            assert_eq!(
                (cfg.provider.as_str(), cfg.model.as_str()),
                (provider, model)
            );
        }
    }

    #[test]
    fn unknown_provider_is_not_a_config_error() {
        let cfg = ok("provider: mistral\n");
        assert_eq!(
            (cfg.provider.as_str(), cfg.model.as_str()),
            ("mistral", "claude-opus-5")
        );
        assert!(!known_provider(&cfg.provider));
        let cfg = ok("provider: mistral\nmodel: m\n");
        assert_eq!(
            (cfg.provider.as_str(), cfg.model.as_str()),
            ("mistral", "m")
        );
    }

    // Go: TestLoad_OpenAIDefaultsToAPIKeyAuth
    #[test]
    fn openai_defaults_to_api_key_auth() {
        let cfg = ok("provider: openai\n");
        assert_eq!(cfg.openai_auth, OPENAI_AUTH_API_KEY);
        assert!(!cfg.subscription_auth());
    }

    // Go: TestLoad_OpenAIAcceptsExplicitAPIKeyAuth
    #[test]
    fn openai_accepts_explicit_api_key_auth() {
        let cfg = ok("provider: openai\nopenai_auth: api_key\n");
        assert_eq!(cfg.openai_auth, OPENAI_AUTH_API_KEY);
        assert!(!cfg.subscription_auth());
    }

    // Go: TestLoad_OpenAISubscriptionGetsCodexModel
    #[test]
    fn openai_subscription_gets_codex_model() {
        let cfg = ok("provider: openai\nopenai_auth: subscription\n");
        assert!(cfg.subscription_auth());
        assert_eq!(cfg.model, DEFAULT_CODEX_MODEL);
    }

    // Go: TestLoad_RejectsInvalidOpenAIAuthMode
    #[test]
    fn rejects_invalid_openai_auth_mode() {
        assert_eq!(
            err("provider: openai\nopenai_auth: oauth\n"),
            "neo.yaml: openai_auth must be one of \"api_key\", \"subscription\" (got \"oauth\")"
        );
        assert_eq!(
            err("openai_auth: nope\n"),
            "neo.yaml: openai_auth must be one of \"api_key\", \"subscription\" (got \"nope\")"
        );
    }

    // Go: TestLoad_OpenAIAuthDoesNotChangeAnthropicStartupDefault
    #[test]
    fn openai_auth_does_not_change_anthropic_startup_default() {
        let cfg = ok("provider: anthropic\nopenai_auth: subscription\n");
        assert_eq!(cfg.provider, "anthropic");
        assert_eq!(cfg.openai_auth, OPENAI_AUTH_SUBSCRIPTION);
        assert!(!cfg.subscription_auth());
        assert_eq!(cfg.model, DEFAULT_MODEL);
    }

    // Go: TestLoad_ExplicitModelOverridesProviderDefault
    #[test]
    fn explicit_model_overrides_provider_default() {
        assert_eq!(
            ok("provider: openai\nmodel: gpt-custom\n").model,
            "gpt-custom"
        );
    }

    // Go: TestLoad_SubagentsBackendDefaultsToCoordinator
    #[test]
    fn subagents_backend_defaults_to_coordinator() {
        let cfg = ok("provider: openai\nmodel: gpt-main\nsubagents:\n  model: gpt-worker\n");
        assert!(cfg.subagents_configured());
        assert_eq!(
            cfg.subagents,
            Backend {
                provider: "openai".into(),
                model: "gpt-worker".into()
            }
        );
    }

    // Go: TestLoad_SubagentsProviderGetsProviderDefaultModel
    #[test]
    fn subagents_provider_gets_provider_default_model() {
        let cfg = ok("subagents:\n  provider: google\n");
        assert_eq!(
            cfg.subagents,
            Backend {
                provider: "google".into(),
                model: DEFAULT_GOOGLE_MODEL.into()
            }
        );
    }

    // Go: TestLoad_SubagentsBackendAbsentFollowsCoordinator
    #[test]
    fn subagents_backend_absent_follows_coordinator() {
        let cfg = ok("model: main-model\n");
        assert!(!cfg.subagents_configured());
        assert_eq!(cfg.subagents, Backend::default());
    }

    // Go: TestLoad_RejectsUnknownSubagentsProvider
    #[test]
    fn rejects_unknown_subagents_provider() {
        let want = |got: &str| {
            format!("neo.yaml: subagents.provider must be one of \"anthropic\", \"openai\", \"openrouter\", \"google\" (got \"{got}\")")
        };
        assert_eq!(err("subagents:\n  provider: mistral\n"), want("mistral"));
        assert_eq!(
            err("subagents:\n  provider: mystery\n  model: worker\n"),
            want("mystery")
        );
        // An unknown coordinator provider inherited by subagents is rejected too.
        assert_eq!(
            err("provider: mistral\nsubagents:\n  model: w\n"),
            want("mistral")
        );
    }

    // Go: TestLoad_OpenAIDefaultModels
    #[test]
    fn openai_default_models() {
        for auth in [OPENAI_AUTH_API_KEY, OPENAI_AUTH_SUBSCRIPTION] {
            let cfg = ok(&format!(
                "provider: openai\nopenai_auth: {auth}\nsubagents:\n  provider: openai\n"
            ));
            assert_eq!(cfg.model, "gpt-6.1-sol");
            assert_eq!(cfg.subagents.model, "gpt-6.1-sol");
        }
    }

    // Go: TestLoad_CompactionContextWindowOverride
    #[test]
    fn compaction_context_window_override() {
        let cfg = ok("model: m\ncompaction:\n  context_window_tokens: 1000000\n");
        assert_eq!(cfg.compaction.context_window_tokens, 1_000_000);
    }

    // Go: TestFeatures_AgentsFileDefaultsOnWhenAbsent,
    // TestFeatures_AgentsFileExplicitFalseDisables,
    // TestFeatures_SkillsDefaultsOnExplicitFalseDisables,
    // TestFeatures_PromptCachingDefaultsOnExplicitFalseDisables
    #[test]
    fn features_default_on_and_explicit_false_disables() {
        let cfg = ok("model: m\n");
        assert!(cfg.agents_file_enabled());
        assert!(cfg.skills_enabled());
        assert!(cfg.prompt_caching_enabled());
        assert_eq!(cfg.features, Features::default());

        let cfg = ok("model: m\nfeatures:\n  agents_file: false\n");
        assert!(!cfg.agents_file_enabled());
        assert!(cfg.skills_enabled() && cfg.prompt_caching_enabled());

        let cfg = ok("model: m\nfeatures:\n  skills: false\n");
        assert!(!cfg.skills_enabled());
        assert!(cfg.agents_file_enabled() && cfg.prompt_caching_enabled());

        let cfg = ok("model: m\nfeatures:\n  prompt_caching: false\n");
        assert!(!cfg.prompt_caching_enabled());
        assert!(cfg.agents_file_enabled() && cfg.skills_enabled());
    }

    // Go: TestOutput_VerboseDefaultsOffWhenAbsent,
    // TestOutput_VerboseExplicitTrueEnables, TestOutput_VerboseExplicitFalseStaysOff
    #[test]
    fn output_verbose() {
        assert!(!ok("model: m\n").verbose_enabled());
        assert!(ok("model: m\noutput:\n  verbose: true\n").verbose_enabled());
        assert!(!ok("model: m\noutput:\n  verbose: false\n").verbose_enabled());
    }

    // Go: TestToolApprovals_DefaultsEmpty
    #[test]
    fn tool_approvals_default_empty() {
        assert!(ok("model: m\n").tool_approvals.is_empty());
    }

    // Go: TestToolApprovals_TrimsAndDeduplicates
    #[test]
    fn tool_approvals_trim_and_deduplicate() {
        let cfg =
            ok("model: m\ntool_approvals:\n  - ' git '\n  - write_file\n  - git\n  - git push\n");
        assert_eq!(cfg.tool_approvals, ["git", "write_file", "git push"]);
        // Observed from the Go binary: a null entry is skipped, not rejected.
        assert_eq!(
            ok("tool_approvals:\n  - ~\n  - git\n").tool_approvals,
            ["git"]
        );
    }

    // Go: TestToolApprovals_RejectsEmptyEntry
    #[test]
    fn tool_approvals_reject_empty_entry() {
        assert_eq!(
            err("model: m\ntool_approvals:\n  - '   '\n"),
            "neo.yaml: tool_approvals[0] must not be empty"
        );
        assert_eq!(
            err("tool_approvals:\n  - git\n  - '  '\n"),
            "neo.yaml: tool_approvals[1] must not be empty"
        );
    }

    #[test]
    fn embedded_default_is_the_go_file() {
        assert!(EMBEDDED_CONFIG_YAML.starts_with("# neo default configuration."));
        let cfg = Config::parse(EMBEDDED_CONFIG_YAML.as_bytes(), "x").unwrap();
        assert_eq!(cfg.source(), "x");
    }

    /// `Config::load` reads `./neo.yaml` relative to the working directory
    /// and the home file under `$HOME`.
    #[test]
    fn load_uses_the_working_directory_and_home_environment() {
        let _guard = crate::ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let work = dir.path().join("work");
        fs::create_dir_all(home.join(".neo")).unwrap();
        fs::create_dir_all(work.join("pkg")).unwrap();
        fs::write(home.join(".neo/config.yaml"), "model: home-model\n").unwrap();
        fs::write(work.join("neo.yaml"), "model: project-model\n").unwrap();

        let old_cwd = std::env::current_dir().unwrap();
        let old_home = std::env::var_os("HOME");
        std::env::set_var("HOME", &home);

        std::env::set_current_dir(&work).unwrap();
        let project = Config::load();
        // The project file is read from the working directory only, never a parent.
        std::env::set_current_dir(work.join("pkg")).unwrap();
        let from_home = Config::load();
        std::env::set_var("HOME", "");
        let embedded = Config::load();

        std::env::set_current_dir(old_cwd).unwrap();
        match old_home {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }

        let project = project.unwrap();
        assert_eq!(
            (project.source(), project.model.as_str()),
            ("neo.yaml", "project-model")
        );
        let from_home = from_home.unwrap();
        assert_eq!(from_home.model, "home-model");
        assert_eq!(
            from_home.source(),
            home.join(".neo/config.yaml").to_string_lossy()
        );
        assert_eq!(embedded.unwrap().source(), "embedded");
    }
}
