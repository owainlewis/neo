//! Locates the project on disk: the repository root and the chain of
//! directories from the working directory up to it. Port of
//! `internal/workspace`.

use crate::gofmt::quote;
use crate::paths::{abs, clean, eval_symlinks, EvalSymlinksError};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The root itself could not be resolved.
    #[error("resolve root {}: {source}", root.display())]
    ResolveRoot {
        root: PathBuf,
        source: EvalSymlinksError,
    },
    /// The path resolves to somewhere outside the root. `path` is the path as
    /// given (joined onto the root when relative); `root` is the real root.
    #[error("path {} is outside workspace root {}", quote(&path.to_string_lossy()), root.display())]
    Outside { path: PathBuf, root: PathBuf },
    #[error("no existing parent for {}", .0.display())]
    NoExistingParent(PathBuf),
    /// A symlink on the way could not be resolved (dangling link, loop).
    #[error("{0}")]
    EvalSymlinks(#[from] EvalSymlinksError),
}

/// The working directory and each parent up to and including the repository
/// root (the first ancestor containing a `.git` entry), or up to the
/// filesystem root when there is no repository. Ordered cwd-first.
pub fn ancestors(cwd: &Path) -> Vec<PathBuf> {
    let mut dir = abs(cwd);
    let mut dirs = Vec::new();
    loop {
        dirs.push(dir.clone());
        if is_repo_root(&dir) {
            break;
        }
        match dir.parent() {
            Some(parent) if parent != dir => dir = parent.to_path_buf(),
            _ => break,
        }
    }
    dirs
}

/// The repository root containing `cwd`, or `cwd`'s absolute path when no
/// repository is found.
pub fn root(cwd: &Path) -> PathBuf {
    let mut dirs = ancestors(cwd);
    match dirs.pop() {
        Some(last) if is_repo_root(&last) => last,
        Some(last) => dirs.into_iter().next().unwrap_or(last),
        None => abs(cwd),
    }
}

/// A `.git` entry marks a root; a file counts (worktrees, submodules).
fn is_repo_root(dir: &Path) -> bool {
    fs::metadata(dir.join(".git")).is_ok()
}

/// `path` resolved against `root`, following symlinks far enough to prove the
/// final target stays under `root`. The path need not exist: the nearest
/// existing parent is resolved and the missing suffix appended to it.
///
/// An empty `root` means the working directory; an empty `path` means `root`.
pub fn resolve_within(root: &Path, path: &Path) -> Result<PathBuf, Error> {
    let root = if root.as_os_str().is_empty() {
        Path::new(".")
    } else {
        root
    };
    let abs_root = abs(root);
    let real_root = eval_symlinks(&abs_root).map_err(|source| Error::ResolveRoot {
        root: abs_root.clone(),
        source,
    })?;
    let path = if path.as_os_str().is_empty() {
        abs_root.clone()
    } else if path.is_absolute() {
        path.to_path_buf()
    } else {
        clean(&abs_root.join(path))
    };
    let real_path = clean(&resolve_existing_prefix(&abs(&path))?);
    let real_root = clean(&real_root);
    if real_path.starts_with(&real_root) {
        Ok(real_path)
    } else {
        Err(Error::Outside {
            path,
            root: real_root,
        })
    }
}

fn resolve_existing_prefix(path: &Path) -> Result<PathBuf, Error> {
    if let Ok(real) = eval_symlinks(path) {
        return Ok(real);
    }
    let mut dir = path;
    loop {
        if fs::symlink_metadata(dir).is_ok() {
            let real_dir = eval_symlinks(dir)?;
            return Ok(match path.strip_prefix(dir) {
                Ok(rest) if !rest.as_os_str().is_empty() => real_dir.join(rest),
                _ => real_dir,
            });
        }
        match dir.parent() {
            Some(parent) if parent != dir => dir = parent,
            _ => return Err(Error::NoExistingParent(path.to_path_buf())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    // Go: TestAncestors_StopsAtRepoRoot
    #[test]
    fn ancestors_stop_at_repo_root() {
        let base = tempfile::tempdir().unwrap();
        let root = base.path().join("repo");
        let cwd = root.join("a").join("b");
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::create_dir_all(&cwd).unwrap();
        assert_eq!(ancestors(&cwd), vec![cwd.clone(), root.join("a"), root]);
    }

    // Go: TestRoot_FindsRepoRoot
    #[test]
    fn root_finds_repo_root() {
        let base = tempfile::tempdir().unwrap();
        let repo = base.path().join("repo");
        let cwd = repo.join("pkg");
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::create_dir_all(&cwd).unwrap();
        assert_eq!(root(&cwd), repo);
    }

    #[test]
    fn git_file_marks_a_worktree_root() {
        let base = tempfile::tempdir().unwrap();
        let repo = base.path().join("repo");
        let cwd = repo.join("pkg");
        fs::create_dir_all(&cwd).unwrap();
        fs::write(repo.join(".git"), "gitdir: /elsewhere/.git/worktrees/x\n").unwrap();
        assert_eq!(root(&cwd), repo);
        assert_eq!(root(&repo), repo);
    }

    // Go: TestRoot_FallsBackToCwdWhenNoRepo
    #[test]
    fn root_falls_back_to_cwd_when_no_repo() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("x").join("y");
        fs::create_dir_all(&nested).unwrap();
        assert_eq!(root(dir.path()), dir.path());
        // Not the filesystem root, and not a parent: cwd itself.
        assert_eq!(root(&nested), nested);
        assert_eq!(ancestors(&nested).last(), Some(&PathBuf::from("/")));
    }

    // Go: TestResolveWithinRejectsSymlinkEscape
    #[test]
    fn resolve_within_rejects_symlink_escape() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("secret.txt"), "secret").unwrap();
        symlink(outside.path(), root.path().join("link")).unwrap();
        let target = root.path().join("link").join("secret.txt");
        let err = resolve_within(root.path(), &target).unwrap_err();
        let real_root = fs::canonicalize(root.path()).unwrap();
        assert_eq!(
            err.to_string(),
            format!(
                "path \"{}\" is outside workspace root {}",
                target.display(),
                real_root.display()
            )
        );
    }

    // Go: TestResolveWithinRejectsNewFileUnderSymlinkEscape
    #[test]
    fn resolve_within_rejects_new_file_under_symlink_escape() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        symlink(outside.path(), root.path().join("link")).unwrap();
        let target = root.path().join("link").join("new.txt");
        assert!(matches!(
            resolve_within(root.path(), &target),
            Err(Error::Outside { .. })
        ));
    }

    // Go: TestResolveWithinAllowsMissingPathUnderRoot
    #[test]
    fn resolve_within_allows_missing_path_under_root() {
        let root = tempfile::tempdir().unwrap();
        let got = resolve_within(root.path(), &root.path().join("new").join("file.txt")).unwrap();
        let real_root = fs::canonicalize(root.path()).unwrap();
        assert_eq!(got, real_root.join("new").join("file.txt"));
    }

    #[test]
    fn resolve_within_handles_relative_empty_and_dotdot_paths() {
        let root = tempfile::tempdir().unwrap();
        let real_root = fs::canonicalize(root.path()).unwrap();
        fs::create_dir(root.path().join("sub")).unwrap();
        assert_eq!(
            resolve_within(root.path(), Path::new("")).unwrap(),
            real_root
        );
        assert_eq!(
            resolve_within(root.path(), Path::new("sub/../sub/x.txt")).unwrap(),
            real_root.join("sub").join("x.txt")
        );
        let err = resolve_within(root.path(), Path::new("../elsewhere")).unwrap_err();
        let joined = clean(&root.path().join("../elsewhere"));
        assert_eq!(
            err.to_string(),
            format!(
                "path \"{}\" is outside workspace root {}",
                joined.display(),
                real_root.display()
            )
        );
        // A sibling whose name merely shares the root's prefix is outside.
        let sibling = PathBuf::from(format!("{}-other", root.path().display()));
        assert!(resolve_within(root.path(), &sibling).is_err());
    }

    #[test]
    fn resolve_within_reports_a_missing_root() {
        let base = tempfile::tempdir().unwrap();
        let missing = base.path().join("nope");
        let err = resolve_within(&missing, Path::new("x")).unwrap_err();
        assert_eq!(
            err.to_string(),
            format!(
                "resolve root {0}: lstat {0}: no such file or directory",
                missing.display()
            )
        );
    }
}
