//! `neo doctor`: check local config and environment. Port of
//! `cmd/neo/doctor.go`.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use neo_support::auth;
use neo_support::config::Config;
use neo_support::gofmt::quote;
use neo_support::session;

use super::io::Output;
use super::sessions::short_path;
use super::tabwriter;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Status {
    Pass,
    Warn,
    Fail,
}

impl Status {
    fn as_str(self) -> &'static str {
        match self {
            Status::Pass => "pass",
            Status::Warn => "warn",
            Status::Fail => "fail",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Check {
    pub(crate) status: Status,
    pub(crate) name: &'static str,
    pub(crate) detail: String,
}

fn check(status: Status, name: &'static str, detail: impl Into<String>) -> Check {
    Check {
        status,
        name,
        detail: detail.into(),
    }
}

pub(crate) fn run_doctor(out: &Output) -> i32 {
    let checks = doctor_checks();
    let mut table = String::from("STATUS\tCHECK\tDETAIL\n");
    for check in &checks {
        table.push_str(&format!(
            "{}\t{}\t{}\n",
            check.status.as_str(),
            check.name,
            check.detail
        ));
    }
    out.write(&tabwriter::format(&table));
    i32::from(checks.iter().any(|check| check.status == Status::Fail))
}

pub(crate) fn doctor_checks() -> Vec<Check> {
    let mut checks = Vec::with_capacity(8);
    match Config::load() {
        Err(err) => {
            // Config-dependent checks are skipped, but the session store and
            // git diagnostics still run so a broken config does not hide other
            // problems.
            const SKIPPED: &str = "skipped: config failed to load";
            checks.push(check(Status::Fail, "config", err.to_string()));
            checks.push(check(Status::Warn, "provider", SKIPPED));
            checks.push(check(Status::Warn, "credentials", SKIPPED));
            checks.push(check(Status::Warn, "model", SKIPPED));
        }
        Ok(cfg) => {
            checks.push(check(
                Status::Pass,
                "config",
                format!("loaded {}", cfg.source()),
            ));
            checks.push(provider_check(&cfg));
            checks.push(credential_check(&cfg));
            checks.push(model_check(&cfg));
        }
    }
    checks.push(session_store_check());
    checks.push(ripgrep_check());
    checks.extend(git_checks());
    checks
}

/// Whether the grep and glob tools will work. Their absence is a warning
/// rather than a failure: the agent still has bash.
fn ripgrep_check() -> Check {
    match look_path(neo_tools::SEARCH_BINARY) {
        Some(path) => check(Status::Pass, "ripgrep", path.to_string_lossy()),
        None => check(
            Status::Warn,
            "ripgrep",
            "not found: the grep and glob tools are unavailable; the agent will fall back to bash",
        ),
    }
}

pub(crate) fn provider_check(cfg: &Config) -> Check {
    match cfg.provider.as_str() {
        "anthropic" | "openai" | "openrouter" | "google" => {
            check(Status::Pass, "provider", cfg.provider.clone())
        }
        other => check(
            Status::Fail,
            "provider",
            format!("unknown provider {}", quote(other)),
        ),
    }
}

pub(crate) fn credential_check(cfg: &Config) -> Check {
    match cfg.provider.as_str() {
        "anthropic" => env_credential_check("ANTHROPIC_API_KEY"),
        "openrouter" => env_credential_check("OPENROUTER_API_KEY"),
        "google" => env_credential_check("GOOGLE_API_KEY"),
        "openai" => {
            if !cfg.subscription_auth() {
                return env_credential_check("OPENAI_API_KEY");
            }
            let store = match auth::Store::default_store() {
                Ok(store) => store,
                Err(err) => return check(Status::Fail, "credentials", err.to_string()),
            };
            match store.get(auth::PROVIDER_OPENAI_CODEX) {
                Err(_) => check(
                    Status::Fail,
                    "credentials",
                    "could not read OpenAI subscription credentials",
                ),
                Ok(None) => check(
                    Status::Fail,
                    "credentials",
                    "run `neo login` for OpenAI subscription auth",
                ),
                Ok(Some(_)) => check(
                    Status::Pass,
                    "credentials",
                    "OpenAI subscription credentials are present",
                ),
            }
        }
        _ => check(Status::Fail, "credentials", "provider is invalid"),
    }
}

/// Reports the name of the variable, never its value.
fn env_credential_check(name: &str) -> Check {
    if std::env::var(name).unwrap_or_default().trim().is_empty() {
        return check(Status::Fail, "credentials", format!("set {name}"));
    }
    check(Status::Pass, "credentials", format!("{name} is set"))
}

fn model_check(cfg: &Config) -> Check {
    if cfg.model.trim().is_empty() {
        return check(Status::Fail, "model", "model is empty");
    }
    check(Status::Pass, "model", cfg.model.clone())
}

fn session_store_check() -> Check {
    let store = match session::Store::default_store() {
        Ok(store) => store,
        Err(err) => return check(Status::Fail, "sessions", err.to_string()),
    };
    let dir = store.dir();
    let shown = short_path(&dir.to_string_lossy());
    match std::fs::metadata(dir) {
        Ok(info) if info.is_dir() => check(
            Status::Pass,
            "sessions",
            format!("store is available at {shown}"),
        ),
        Ok(_) => check(
            Status::Fail,
            "sessions",
            format!("{} is not a directory", dir.display()),
        ),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let parent_exists = dir
                .parent()
                .is_some_and(|parent| std::fs::metadata(parent).is_ok());
            if parent_exists {
                check(
                    Status::Warn,
                    "sessions",
                    format!("store does not exist yet at {shown}"),
                )
            } else {
                check(
                    Status::Warn,
                    "sessions",
                    format!("store will be created at {shown}"),
                )
            }
        }
        Err(err) => check(
            Status::Fail,
            "sessions",
            neo_base::atomicfile::GoIoError::new("stat", dir, err).to_string(),
        ),
    }
}

fn git_checks() -> Vec<Check> {
    if look_path("git").is_none() {
        return vec![
            check(Status::Fail, "git", "git executable not found in PATH"),
            check(Status::Warn, "workspace", "git workspace check skipped"),
        ];
    }
    let mut checks = vec![check(Status::Pass, "git", "git executable found")];
    let toplevel = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .stdin(Stdio::null())
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string());
    checks.push(match toplevel {
        Some(root) => check(
            Status::Pass,
            "workspace",
            format!("git root {}", short_path(&root)),
        ),
        None => check(
            Status::Warn,
            "workspace",
            "current directory is not a git workspace",
        ),
    });
    checks
}

/// Go's `exec.LookPath` for a bare command name: the first `PATH` entry that
/// holds an executable regular file of that name.
pub(crate) fn look_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        // An empty or relative entry would resolve against the working
        // directory, which Go refuses to do implicitly.
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(name))
        .find(|candidate| is_executable(candidate))
}

fn is_executable(path: &Path) -> bool {
    std::fs::metadata(path)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::prompt::tests::config;
    use crate::testutil::ENV_LOCK;

    // Go: TestDoctorCredentialCheckFailsWhenEnvCredentialMissing
    #[test]
    fn credential_check_fails_when_env_credential_missing() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::remove_var("ANTHROPIC_API_KEY");
        let got = credential_check(&config("provider: anthropic\n"));
        assert_eq!(
            got,
            check(Status::Fail, "credentials", "set ANTHROPIC_API_KEY")
        );
    }

    // Go: TestDoctorCredentialCheckDoesNotPrintSecretValue
    #[test]
    fn credential_check_does_not_print_secret_value() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::set_var("OPENAI_API_KEY", "sk-test-secret");
        let got = credential_check(&config("provider: openai\nopenai_auth: api_key\n"));
        std::env::remove_var("OPENAI_API_KEY");
        assert_eq!(
            got,
            check(Status::Pass, "credentials", "OPENAI_API_KEY is set")
        );
    }

    // Go: TestDoctorProviderCheckRejectsUnknownProvider
    #[test]
    fn provider_check_rejects_unknown_provider() {
        let got = provider_check(&config("provider: wat\n"));
        assert_eq!(
            got,
            check(Status::Fail, "provider", "unknown provider \"wat\"")
        );
        assert_eq!(
            credential_check(&config("provider: wat\n")),
            check(Status::Fail, "credentials", "provider is invalid")
        );
    }

    // Go: TestDoctorChecksContinueAfterConfigFailure
    #[test]
    fn checks_continue_after_config_failure() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("neo.yaml"), "permissions: [invalid\n").unwrap();
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(root.path()).unwrap();
        std::env::set_var("HOME", home.path());
        std::env::remove_var("PWD");
        let checks = doctor_checks();
        std::env::set_current_dir(previous).unwrap();

        let names: Vec<&str> = checks.iter().map(|c| c.name).collect();
        assert_eq!(
            names,
            [
                "config",
                "provider",
                "credentials",
                "model",
                "sessions",
                "ripgrep",
                "git",
                "workspace"
            ]
        );
        assert_eq!(checks[0].status, Status::Fail);
        for skipped in &checks[1..4] {
            assert_eq!(skipped.status, Status::Warn);
            assert_eq!(skipped.detail, "skipped: config failed to load");
        }
        assert_eq!(checks[4].status, Status::Warn);
        assert!(checks[4]
            .detail
            .starts_with("store will be created at ~/.neo/sessions"));
    }

    #[test]
    fn look_path_requires_an_executable_file() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("plain"), "").unwrap();
        std::fs::write(dir.path().join("tool"), "").unwrap();
        std::fs::set_permissions(
            dir.path().join("tool"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        std::fs::create_dir(dir.path().join("subdir")).unwrap();
        let previous = std::env::var_os("PATH");
        std::env::set_var("PATH", dir.path());
        let found = (look_path("tool"), look_path("plain"), look_path("subdir"));
        if let Some(previous) = previous {
            std::env::set_var("PATH", previous);
        }
        assert_eq!(found, (Some(dir.path().join("tool")), None, None));
    }
}
