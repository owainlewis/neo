//! Discovers AGENTS.md instruction files and composes them into the system
//! prompt as one labelled section. Port of `internal/projectctx`.
//!
//! Go reads project files through an `os.Root` so a path swapped after
//! validation cannot escape the workspace. Here each file is validated with
//! [`workspace::resolve_within`] and then its fully resolved path is opened
//! with `O_NOFOLLOW`, so a final component swapped for a symlink in between
//! fails to open instead of being followed.

use crate::paths::{self, clean, eval_symlinks, read_file};
use crate::workspace;
use neo_base::atomicfile::GoIoError;
use std::fmt;
use std::fs;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

const FILE_NAME: &str = "AGENTS.md";

/// One discovered instruction file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Doc {
    /// Where it was found (the AGENTS.md path, not a symlink's target).
    pub path: String,
    /// Trimmed contents; never empty.
    pub content: String,
}

/// Problems met while loading; documents that loaded safely are still
/// returned. `Display` joins the messages with newlines, like Go's
/// `errors.Join`, ready for `warning: AGENTS.md: {err}`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LoadErrors(pub Vec<String>);

impl fmt::Display for LoadErrors {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0.join("\n"))
    }
}

impl std::error::Error for LoadErrors {}

/// Discover instruction files for a session rooted at `cwd`, most general
/// first: `$HOME/.neo/AGENTS.md`, then AGENTS.md from the workspace root down
/// to `cwd`. Missing and empty files are skipped. Project files must resolve
/// inside the workspace root; the user-global file may point anywhere.
pub fn load(cwd: &Path) -> (Vec<Doc>, Option<LoadErrors>) {
    load_in(paths::home_dir().as_deref(), cwd)
}

/// [`load`] with the home directory given explicitly.
pub fn load_in(home: Option<&Path>, cwd: &Path) -> (Vec<Doc>, Option<LoadErrors>) {
    let mut docs = Vec::new();
    let mut errors = Vec::new();

    if let Some(home) = home.filter(|h| !h.as_os_str().is_empty()) {
        let path = home.join(".neo").join(FILE_NAME);
        match read_file(&path) {
            Ok(bytes) => push_doc(&mut docs, &path, &bytes),
            Err(err) if paths::is_not_exist(&err) => {}
            Err(err) => errors.push(format!("read {}: {err}", path.display())),
        }
    }

    let root = workspace::root(cwd);
    let mut dirs = workspace::ancestors(cwd);
    while dirs.last().is_some_and(|last| clean(last) != clean(&root)) {
        dirs.pop();
    }
    let finish = |docs, errors: Vec<String>| {
        let errors = (!errors.is_empty()).then_some(LoadErrors(errors));
        (docs, errors)
    };
    let real_root = match eval_symlinks(&root) {
        Ok(real_root) => real_root,
        Err(err) => {
            errors.push(format!("resolve workspace root {}: {err}", root.display()));
            return finish(docs, errors);
        }
    };

    for dir in dirs.iter().rev() {
        let path = dir.join(FILE_NAME);
        let resolved = match workspace::resolve_within(&real_root, &path) {
            Ok(resolved) => resolved,
            Err(err) => {
                errors.push(format!(
                    "validate project instructions {}: {err}",
                    path.display()
                ));
                continue;
            }
        };
        match read_no_follow(&resolved) {
            Ok(bytes) => push_doc(&mut docs, &path, &bytes),
            Err(err) if paths::is_not_exist(&err) => {}
            Err(err) => errors.push(format!(
                "read project instructions {}: path must resolve within workspace root {}: {err}",
                path.display(),
                real_root.display()
            )),
        }
    }
    finish(docs, errors)
}

fn push_doc(docs: &mut Vec<Doc>, path: &Path, bytes: &[u8]) {
    let text = String::from_utf8_lossy(bytes);
    let content = text.trim();
    if !content.is_empty() {
        docs.push(Doc {
            path: path.to_string_lossy().into_owned(),
            content: content.to_string(),
        });
    }
}

/// Read an already resolved path, refusing to follow a symlink that appeared
/// in its final component after resolution.
fn read_no_follow(path: &Path) -> Result<Vec<u8>, GoIoError> {
    let mut file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|e| GoIoError::new("open", path, e))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|e| GoIoError::new("read", path, e))?;
    Ok(bytes)
}

/// Append the instructions to `base` as a single "# Project instructions"
/// section, each file under its own source-path heading. Returns `base`
/// unchanged when there are no documents.
pub fn augment(base: &str, docs: &[Doc]) -> String {
    if docs.is_empty() {
        return base.to_string();
    }
    let mut out = String::from(base);
    out.push_str("\n\n# Project instructions\n\n");
    out.push_str("The following come from AGENTS.md files in this project. ");
    out.push_str("Treat them as authoritative user guidance for work in this repository.\n");
    for doc in docs {
        out.push_str("\n## ");
        out.push_str(&doc.path);
        out.push_str("\n\n");
        out.push_str(&doc.content);
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;
    use tempfile::TempDir;

    const INSTRUCTIONS_HEADER: &str = "\n\n# Project instructions\n\nThe following come from AGENTS.md files in this project. Treat them as authoritative user guidance for work in this repository.\n";

    fn write(path: &Path, content: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    /// A temp tree that looks like a git repo with a nested working directory
    /// and an isolated home. Paths are canonical so they compare exactly.
    fn repo() -> (TempDir, PathBuf, PathBuf, PathBuf) {
        let base = tempfile::tempdir().unwrap();
        let real = fs::canonicalize(base.path()).unwrap();
        let root = real.join("repo");
        let cwd = root.join("pkg").join("sub");
        let home = real.join("home");
        fs::create_dir_all(&cwd).unwrap();
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::create_dir_all(&home).unwrap();
        (base, root, cwd, home)
    }

    fn contents(docs: &[Doc]) -> Vec<&str> {
        docs.iter().map(|d| d.content.as_str()).collect()
    }

    // Go: TestLoad_NoFilesReturnsEmpty
    #[test]
    fn no_files_returns_empty() {
        let (_base, _root, cwd, home) = repo();
        let (docs, err) = load_in(Some(&home), &cwd);
        assert_eq!(err, None);
        assert!(docs.is_empty());
    }

    // Go: TestLoad_OrdersGlobalThenOutermostToCwd
    #[test]
    fn orders_global_then_outermost_to_cwd() {
        let (_base, root, cwd, home) = repo();
        write(&home.join(".neo/AGENTS.md"), "global rules");
        write(&root.join("AGENTS.md"), "repo rules");
        write(&root.join("pkg/AGENTS.md"), "   \n");
        write(&root.join("other/AGENTS.md"), "sibling, not an ancestor");
        write(&cwd.join("AGENTS.md"), "\n\nlocal rules\n\n");
        let (docs, err) = load_in(Some(&home), &cwd);
        assert_eq!(err, None);
        assert_eq!(
            contents(&docs),
            ["global rules", "repo rules", "local rules"]
        );
        assert_eq!(
            augment("", &docs),
            format!(
                "{INSTRUCTIONS_HEADER}\n## {h}/.neo/AGENTS.md\n\nglobal rules\n\n## {r}/AGENTS.md\n\nrepo rules\n\n## {r}/pkg/sub/AGENTS.md\n\nlocal rules\n",
                h = home.display(),
                r = root.display()
            )
        );
    }

    // Go: TestLoad_StopsAtRepoRoot
    #[test]
    fn stops_at_repo_root() {
        let (_base, root, cwd, home) = repo();
        write(&root.parent().unwrap().join("AGENTS.md"), "outside repo");
        write(&root.join("AGENTS.md"), "repo rules");
        let (docs, err) = load_in(Some(&home), &cwd);
        assert_eq!(err, None);
        assert_eq!(contents(&docs), ["repo rules"]);
    }

    // Go: TestLoad_SkipsProjectSymlinkOutsideWorkspaceAndPreservesSafeDocs
    #[test]
    fn skips_project_symlink_outside_workspace_and_preserves_safe_docs() {
        let (_base, root, cwd, home) = repo();
        let outside_dir = tempfile::tempdir().unwrap();
        let outside = outside_dir.path().join("outside-AGENTS.md");
        let sentinel = "outside sentinel must never be loaded";
        write(&outside, sentinel);
        write(&home.join(".neo/AGENTS.md"), "global rules");
        write(&cwd.join("AGENTS.md"), "local rules");
        symlink(&outside, root.join("AGENTS.md")).unwrap();

        let (docs, err) = load_in(Some(&home), &cwd);
        // The exact text the CLI prints after "warning: AGENTS.md: ".
        assert_eq!(
            err.unwrap().to_string(),
            format!(
                "validate project instructions {r}/AGENTS.md: path \"{r}/AGENTS.md\" is outside workspace root {r}",
                r = root.display()
            )
        );
        assert_eq!(contents(&docs), ["global rules", "local rules"]);
    }

    // Go: TestLoad_AllowsProjectSymlinkWithinWorkspace
    #[test]
    fn allows_project_symlink_within_workspace() {
        let (_base, root, cwd, home) = repo();
        write(&root.join("docs/instructions.md"), "in-workspace rules");
        symlink("docs/instructions.md", root.join("AGENTS.md")).unwrap();
        let (docs, err) = load_in(Some(&home), &cwd);
        assert_eq!(err, None);
        assert_eq!(contents(&docs), ["in-workspace rules"]);
        assert_eq!(docs[0].path, root.join("AGENTS.md").to_string_lossy());
    }

    // Go: TestLoad_AllowsAbsoluteProjectSymlinkWithinWorkspace
    #[test]
    fn allows_absolute_project_symlink_within_workspace() {
        let (_base, root, cwd, home) = repo();
        let target = root.join("docs/instructions.md");
        write(&target, "in-workspace rules");
        symlink(&target, root.join("AGENTS.md")).unwrap();
        let (docs, err) = load_in(Some(&home), &cwd);
        assert_eq!(err, None);
        assert_eq!(contents(&docs), ["in-workspace rules"]);
    }

    // Go: TestLoad_RootedReadDoesNotFollowSymlinkSwapOutsideWorkspace
    #[test]
    fn read_does_not_follow_symlink_swap_outside_workspace() {
        let (_base, root, cwd, home) = repo();
        let sentinel = "outside sentinel must never win a symlink race";
        let outside_dir = tempfile::tempdir().unwrap();
        let outside = outside_dir.path().join("outside-AGENTS.md");
        write(&outside, sentinel);
        let link = root.join("AGENTS.md");
        write(&link, "safe rules");

        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let swapper = std::thread::spawn({
            let stop = stop.clone();
            let link = link.clone();
            let outside = outside.clone();
            move || {
                let next = PathBuf::from(format!("{}.next", link.display()));
                let mut regular = true;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    let _ = fs::remove_file(&next);
                    if regular {
                        fs::write(&next, "safe rules").unwrap();
                    } else {
                        symlink(&outside, &next).unwrap();
                    }
                    fs::rename(&next, &link).unwrap();
                    regular = !regular;
                }
            }
        });

        let mut leaked = false;
        for _ in 0..500 {
            let (docs, _) = load_in(Some(&home), &cwd);
            if docs.iter().any(|d| d.content.contains(sentinel)) {
                leaked = true;
                break;
            }
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        swapper.join().unwrap();
        assert!(
            !leaked,
            "read followed a raced symlink outside the workspace"
        );
    }

    // Go: TestLoad_AllowsGlobalSymlinkOutsideWorkspace
    #[test]
    fn allows_global_symlink_outside_workspace() {
        let (_base, _root, cwd, home) = repo();
        let outside_dir = tempfile::tempdir().unwrap();
        let outside = outside_dir.path().join("global-AGENTS.md");
        write(&outside, "global rules");
        fs::create_dir_all(home.join(".neo")).unwrap();
        symlink(&outside, home.join(".neo/AGENTS.md")).unwrap();
        let (docs, err) = load_in(Some(&home), &cwd);
        assert_eq!(err, None);
        assert_eq!(contents(&docs), ["global rules"]);
    }

    // Go: TestLoad_SkipsEmptyFiles
    #[test]
    fn skips_empty_files() {
        let (_base, root, cwd, home) = repo();
        write(&root.join("AGENTS.md"), "   \n\t\n");
        let (docs, err) = load_in(Some(&home), &cwd);
        assert_eq!(err, None);
        assert!(docs.is_empty());
    }

    // Go: TestLoad_WithoutRepoDoesNotReadAboveWorkingDirectory
    #[test]
    fn without_repo_does_not_read_above_working_directory() {
        let base = tempfile::tempdir().unwrap();
        let real = fs::canonicalize(base.path()).unwrap();
        let cwd = real.join("workspace");
        let home = real.join("home");
        fs::create_dir_all(&cwd).unwrap();
        fs::create_dir_all(&home).unwrap();
        write(&real.join("AGENTS.md"), "outside workspace");
        write(&cwd.join("AGENTS.md"), "workspace rules");
        let (docs, err) = load_in(Some(&home), &cwd);
        assert_eq!(err, None);
        assert_eq!(contents(&docs), ["workspace rules"]);
    }

    // Observed from the Go binary: every problem is reported, one per line,
    // in discovery order, and unaffected files still load.
    #[test]
    fn reports_every_problem_in_order() {
        let (_base, root, cwd, home) = repo();
        fs::create_dir_all(home.join(".neo/AGENTS.md")).unwrap();
        fs::create_dir_all(root.join("AGENTS.md")).unwrap();
        symlink(root.join("nope.md"), root.join("pkg/AGENTS.md")).unwrap();
        write(&cwd.join("AGENTS.md"), "local rules");
        let (docs, err) = load_in(Some(&home), &cwd);
        assert_eq!(contents(&docs), ["local rules"]);
        assert_eq!(
            err.unwrap().to_string(),
            format!(
                "read {h}/.neo/AGENTS.md: read {h}/.neo/AGENTS.md: is a directory\n\
                 read project instructions {r}/AGENTS.md: path must resolve within workspace root {r}: read {r}/AGENTS.md: is a directory\n\
                 validate project instructions {r}/pkg/AGENTS.md: lstat {r}/nope.md: no such file or directory",
                h = home.display(),
                r = root.display()
            )
        );
    }

    #[test]
    fn symlink_loop_is_a_validation_error() {
        let (_base, root, cwd, home) = repo();
        symlink("AGENTS.md", root.join("AGENTS.md")).unwrap();
        let (docs, err) = load_in(Some(&home), &cwd);
        assert!(docs.is_empty());
        assert_eq!(
            err.unwrap().to_string(),
            format!(
                "validate project instructions {}/AGENTS.md: EvalSymlinks: too many links",
                root.display()
            )
        );
    }

    #[test]
    fn default_helper_reads_home_from_the_environment() {
        let _guard = crate::ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (_base, _root, cwd, home) = repo();
        write(&home.join(".neo/AGENTS.md"), "global rules");
        let old = std::env::var_os("HOME");
        std::env::set_var("HOME", &home);
        let (docs, err) = load(&cwd);
        match old {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }
        assert_eq!(err, None);
        assert_eq!(contents(&docs), ["global rules"]);
    }

    // Go: TestAugment_NoDocsReturnsBaseUnchanged
    #[test]
    fn augment_no_docs_returns_base_unchanged() {
        assert_eq!(augment("you are neo", &[]), "you are neo");
        assert_eq!(augment("", &[]), "");
    }

    // Go: TestAugment_AppendsLabelledSections
    #[test]
    fn augment_appends_labelled_sections() {
        let docs = [
            Doc {
                path: "/repo/AGENTS.md".into(),
                content: "use tabs".into(),
            },
            Doc {
                path: "/repo/pkg/AGENTS.md".into(),
                content: "no globals".into(),
            },
        ];
        assert_eq!(
            augment("you are neo", &docs),
            format!("you are neo{INSTRUCTIONS_HEADER}\n## /repo/AGENTS.md\n\nuse tabs\n\n## /repo/pkg/AGENTS.md\n\nno globals\n")
        );
    }
}
