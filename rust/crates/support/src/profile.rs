//! Agent profiles: markdown files that replace the built-in system prompt.
//! Port of `internal/profile`.
//!
//! A profile is deliberately just a file: no frontmatter, no schema.

use crate::gofmt::quote;
use crate::paths::{self, read_dir_sorted, read_file};
use crate::workspace;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const DIR_NAME: &str = "agents";

/// One discovered agent prompt.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Profile {
    /// Invocation name: the file name without its extension, lower-cased.
    pub name: String,
    /// Instructions replacing the built-in base prompt (trimmed).
    pub body: String,
    /// Source file, shown when listing.
    pub path: PathBuf,
}

/// `Display` is the complete user-facing message.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("agent: name is required")]
    NameRequired,
    #[error("agent {}: name must not contain a path", quote(.0))]
    NameIsPath(String),
    /// `suffix` is `; available: a, b` or the "no agents defined" guidance.
    #[error("agent {} not found{suffix}", quote(name))]
    NotFound { name: String, suffix: String },
    /// A directory or file could not be read: `read <path>: <os error>`.
    #[error("{0}")]
    Read(String),
}

/// The profile directories in increasing priority: user-global, then project.
fn dirs(home: Option<&Path>, cwd: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(home) = home.filter(|h| !h.as_os_str().is_empty()) {
        out.push(home.join(".neo").join(DIR_NAME));
    }
    if !cwd.as_os_str().is_empty() {
        out.push(workspace::root(cwd).join(".neo").join(DIR_NAME));
    }
    out
}

/// The named profile, using `$HOME` for the user-global directory. An unknown
/// name is an error listing what is available.
pub fn load(cwd: &Path, name: &str) -> Result<Profile, Error> {
    load_in(paths::home_dir().as_deref(), cwd, name)
}

/// [`load`] with the home directory given explicitly.
pub fn load_in(home: Option<&Path>, cwd: &Path, name: &str) -> Result<Profile, Error> {
    let name = name.trim().to_lowercase();
    if name.is_empty() {
        return Err(Error::NameRequired);
    }
    if name.contains('/') {
        return Err(Error::NameIsPath(name));
    }
    let found = list_in(home, cwd)?;
    if let Some(profile) = found.iter().find(|p| p.name == name) {
        return Ok(profile.clone());
    }
    let suffix = if found.is_empty() {
        let places: Vec<String> = dirs(home, cwd)
            .iter()
            .map(|d| d.to_string_lossy().into_owned())
            .collect();
        format!(
            "; no agents defined. Create one at {}/<name>.md",
            places.join(" or ")
        )
    } else {
        let names: Vec<&str> = found.iter().map(|p| p.name.as_str()).collect();
        format!("; available: {}", names.join(", "))
    };
    Err(Error::NotFound { name, suffix })
}

/// Every discovered profile sorted by name, project files shadowing
/// user-global ones. A missing directory is not an error.
pub fn list(cwd: &Path) -> Result<Vec<Profile>, Error> {
    list_in(paths::home_dir().as_deref(), cwd)
}

/// [`list`] with the home directory given explicitly.
pub fn list_in(home: Option<&Path>, cwd: &Path) -> Result<Vec<Profile>, Error> {
    let mut by_name: BTreeMap<String, Profile> = BTreeMap::new();
    for dir in dirs(home, cwd) {
        for profile in load_dir(&dir)? {
            by_name.insert(profile.name.clone(), profile);
        }
    }
    Ok(by_name.into_values().collect())
}

fn load_dir(dir: &Path) -> Result<Vec<Profile>, Error> {
    let entries = match read_dir_sorted(dir) {
        Ok(entries) => entries,
        Err(err) if paths::is_not_exist(&err) => return Ok(Vec::new()),
        Err(err) => return Err(Error::Read(format!("read {}: {err}", dir.display()))),
    };
    let mut out = Vec::new();
    for (file_name, is_dir) in entries {
        if is_dir {
            continue;
        }
        // Like Go's filepath.Ext: everything from the last dot.
        let Some(dot) = file_name.rfind('.') else {
            continue;
        };
        let (stem, ext) = file_name.split_at(dot);
        if !ext.eq_ignore_ascii_case(".md") {
            continue;
        }
        let path = dir.join(&file_name);
        let bytes = read_file(&path)
            .map_err(|err| Error::Read(format!("read {}: {err}", path.display())))?;
        let text = String::from_utf8_lossy(&bytes);
        let body = text.trim();
        if body.is_empty() {
            continue; // nothing to say; not a usable prompt
        }
        out.push(Profile {
            name: stem.to_lowercase(),
            body: body.to_string(),
            path,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    /// A repo whose `.neo/agents` holds `files`, plus a separate home tree.
    fn workspace_with_agents(files: &[(&str, &str)]) -> (TempDir, PathBuf, PathBuf) {
        let base = tempfile::tempdir().unwrap();
        let home = base.path().join("home");
        let cwd = base.path().join("work");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(cwd.join(".git")).unwrap();
        write_agents(&cwd.join(".neo").join("agents"), files);
        (base, cwd, home)
    }

    fn write_agents(dir: &Path, files: &[(&str, &str)]) {
        if files.is_empty() {
            return;
        }
        fs::create_dir_all(dir).unwrap();
        for (name, body) in files {
            fs::write(dir.join(name), body).unwrap();
        }
    }

    // Go: TestLoad_ReturnsTheBody
    #[test]
    fn load_returns_the_body() {
        let (_base, cwd, home) =
            workspace_with_agents(&[("assistant.md", "\nYou are a calm personal assistant.\n\n")]);
        let got = load_in(Some(&home), &cwd, "assistant").unwrap();
        assert_eq!(got.name, "assistant");
        assert_eq!(got.body, "You are a calm personal assistant.");
        assert_eq!(got.path, cwd.join(".neo/agents/assistant.md"));
        // The name is trimmed and lower-cased.
        assert_eq!(load_in(Some(&home), &cwd, " Assistant ").unwrap(), got);
    }

    // Go: TestLoad_ProjectShadowsGlobal
    #[test]
    fn project_shadows_global() {
        let (_base, cwd, home) = workspace_with_agents(&[("reviewer.md", "project version")]);
        write_agents(
            &home.join(".neo").join("agents"),
            &[
                ("reviewer.md", "global version"),
                ("solo.md", "only global"),
            ],
        );
        assert_eq!(
            load_in(Some(&home), &cwd, "reviewer").unwrap().body,
            "project version"
        );
        assert_eq!(
            load_in(Some(&home), &cwd, "solo").unwrap().body,
            "only global"
        );
    }

    #[test]
    fn project_directory_is_the_workspace_root() {
        let (_base, cwd, home) = workspace_with_agents(&[("reviewer.md", "From project root.")]);
        let sub = cwd.join("pkg");
        fs::create_dir_all(&sub).unwrap();
        assert_eq!(
            load_in(Some(&home), &sub, "reviewer").unwrap().body,
            "From project root."
        );
    }

    // Go: TestLoad_UnknownNameListsWhatExists
    #[test]
    fn unknown_name_lists_what_exists() {
        let (_base, cwd, home) =
            workspace_with_agents(&[("reviewer.md", "x"), ("architect.md", "y")]);
        write_agents(&home.join(".neo").join("agents"), &[("beta.md", "b")]);
        let err = load_in(Some(&home), &cwd, "assistant").unwrap_err();
        assert_eq!(
            err.to_string(),
            "agent \"assistant\" not found; available: architect, beta, reviewer"
        );
    }

    // Go: TestLoad_NoAgentsDefinedSaysWhereToPutThem
    #[test]
    fn no_agents_defined_says_where_to_put_them() {
        let (_base, cwd, home) = workspace_with_agents(&[]);
        let err = load_in(Some(&home), &cwd, "ghost").unwrap_err();
        assert_eq!(
            err.to_string(),
            format!(
                "agent \"ghost\" not found; no agents defined. Create one at {}/.neo/agents or {}/.neo/agents/<name>.md",
                home.display(),
                cwd.display()
            )
        );
    }

    // Go: TestLoad_RejectsPathTraversal
    #[test]
    fn rejects_path_traversal() {
        let (_base, cwd, home) = workspace_with_agents(&[("ok.md", "x")]);
        assert_eq!(
            load_in(Some(&home), &cwd, "../etc/passwd")
                .unwrap_err()
                .to_string(),
            "agent \"../etc/passwd\": name must not contain a path"
        );
        assert_eq!(
            load_in(Some(&home), &cwd, "sub/nested").unwrap_err(),
            Error::NameIsPath("sub/nested".to_string())
        );
        assert_eq!(
            load_in(Some(&home), &cwd, "  ").unwrap_err().to_string(),
            "agent: name is required"
        );
    }

    // Go: TestList_SkipsNonMarkdownAndEmptyFiles
    #[test]
    fn list_skips_non_markdown_and_empty_files() {
        let (_base, cwd, home) = workspace_with_agents(&[
            ("good.md", "instructions"),
            ("blank.md", "   \n\n"),
            ("notes.txt", "not a profile"),
            ("UPPER.MD", "case insensitive extension"),
        ]);
        fs::create_dir_all(cwd.join(".neo/agents/dir.md")).unwrap();
        let names: Vec<String> = list_in(Some(&home), &cwd)
            .unwrap()
            .into_iter()
            .map(|p| p.name)
            .collect();
        assert_eq!(names, ["good", "upper"]);
    }

    #[test]
    fn list_without_home_or_directories_is_empty() {
        let (_base, cwd, _home) = workspace_with_agents(&[]);
        assert!(list_in(None, &cwd).unwrap().is_empty());
    }

    #[test]
    fn unreadable_directory_is_reported_with_its_path() {
        let (_base, cwd, home) = workspace_with_agents(&[]);
        fs::create_dir_all(cwd.join(".neo")).unwrap();
        fs::write(cwd.join(".neo/agents"), "a file, not a directory").unwrap();
        let err = list_in(Some(&home), &cwd).unwrap_err();
        let dir = cwd.join(".neo/agents");
        assert_eq!(
            err.to_string(),
            format!("read {0}: open {0}: not a directory", dir.display())
        );
    }

    #[test]
    fn default_helpers_read_home_from_the_environment() {
        let _guard = crate::ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (_base, cwd, home) = workspace_with_agents(&[]);
        write_agents(
            &home.join(".neo").join("agents"),
            &[("solo.md", "only global")],
        );
        let old = std::env::var_os("HOME");
        std::env::set_var("HOME", &home);
        let got = load(&cwd, "solo");
        let listed = list(&cwd);
        match old {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }
        assert_eq!(got.unwrap().body, "only global");
        assert_eq!(listed.unwrap().len(), 1);
    }
}
