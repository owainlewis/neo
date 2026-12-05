//! Path helpers with Go `path/filepath` and `os` semantics.

use neo_base::atomicfile::GoIoError;
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

/// The user's home directory from `$HOME`, like Go's `os.UserHomeDir` on Unix.
/// `None` when the variable is unset or empty.
pub fn home_dir() -> Option<PathBuf> {
    match std::env::var_os("HOME") {
        Some(home) if !home.is_empty() => Some(PathBuf::from(home)),
        _ => None,
    }
}

/// The error text Go reports when `$HOME` is unset.
pub const HOME_NOT_DEFINED: &str = "$HOME is not defined";

/// `filepath.Clean`: lexical normalisation, no filesystem access.
pub fn clean(path: &Path) -> PathBuf {
    let mut out: Vec<Component<'_>> = Vec::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => match out.last() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                Some(Component::RootDir) | Some(Component::Prefix(_)) => {}
                _ => out.push(component),
            },
            other => out.push(other),
        }
    }
    if out.is_empty() {
        return PathBuf::from(".");
    }
    out.iter().map(|c| c.as_os_str()).collect()
}

/// `filepath.Abs`: join a relative path onto the working directory and clean
/// it. When the working directory is unavailable the cleaned path is returned
/// as is.
pub fn abs(path: &Path) -> PathBuf {
    if path.is_absolute() {
        return clean(path);
    }
    match std::env::current_dir() {
        Ok(cwd) => clean(&cwd.join(path)),
        Err(_) => clean(path),
    }
}

/// Why [`eval_symlinks`] failed. `Display` matches Go's `filepath.EvalSymlinks`.
#[derive(Debug, thiserror::Error)]
pub enum EvalSymlinksError {
    /// `lstat <first missing or unreadable component>: <strerror>`.
    #[error("{0}")]
    Io(GoIoError),
    #[error("EvalSymlinks: too many links")]
    TooManyLinks,
}

/// `filepath.EvalSymlinks`: the path with every symbolic link resolved.
/// Unlike `fs::canonicalize`, a relative path stays relative and the error
/// names the component that could not be examined.
pub fn eval_symlinks(path: &Path) -> Result<PathBuf, EvalSymlinksError> {
    let mut pending: Vec<std::ffi::OsString> = Vec::new();
    let push_components = |pending: &mut Vec<std::ffi::OsString>, p: &Path| {
        // Stored reversed so the next component is at the end.
        let parts: Vec<_> = p
            .components()
            .filter(|c| !matches!(c, Component::RootDir | Component::Prefix(_)))
            .map(|c| c.as_os_str().to_os_string())
            .collect();
        pending.extend(parts.into_iter().rev());
    };
    let mut dest = if path.is_absolute() {
        PathBuf::from("/")
    } else {
        PathBuf::new()
    };
    push_components(&mut pending, path);
    let mut links = 0;
    while let Some(part) = pending.pop() {
        if part == "." {
            continue;
        }
        if part == ".." {
            // Step back lexically unless there is nothing concrete to drop.
            match dest.components().next_back() {
                Some(Component::Normal(_)) => {
                    dest.pop();
                }
                Some(Component::RootDir) => {}
                _ => dest.push(".."),
            }
            continue;
        }
        let candidate = dest.join(&part);
        let meta = fs::symlink_metadata(&candidate)
            .map_err(|e| EvalSymlinksError::Io(GoIoError::new("lstat", &candidate, e)))?;
        if !meta.file_type().is_symlink() {
            dest = candidate;
            continue;
        }
        links += 1;
        if links > 255 {
            return Err(EvalSymlinksError::TooManyLinks);
        }
        let target = fs::read_link(&candidate)
            .map_err(|e| EvalSymlinksError::Io(GoIoError::new("readlink", &candidate, e)))?;
        if target.is_absolute() {
            dest = PathBuf::from("/");
        }
        push_components(&mut pending, &target);
    }
    Ok(clean(&dest))
}

/// `os.ReadFile` with Go's error shape: `open <path>: <strerror>` when the
/// file cannot be opened, `read <path>: <strerror>` when reading fails.
pub fn read_file(path: &Path) -> Result<Vec<u8>, GoIoError> {
    let mut file = fs::File::open(path).map_err(|e| GoIoError::new("open", path, e))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|e| GoIoError::new("read", path, e))?;
    Ok(bytes)
}

/// `os.IsNotExist` for a [`GoIoError`].
pub fn is_not_exist(err: &GoIoError) -> bool {
    err.source.kind() == std::io::ErrorKind::NotFound
}

/// A directory's entries sorted by file name, like Go's `os.ReadDir`.
/// Each item is `(file name, is a real directory)`; symlinks are not followed.
pub fn read_dir_sorted(dir: &Path) -> Result<Vec<(String, bool)>, GoIoError> {
    let reader = fs::read_dir(dir).map_err(|e| GoIoError::new("open", dir, e))?;
    let mut entries = Vec::new();
    for entry in reader {
        let entry = entry.map_err(|e| GoIoError::new("readdirent", dir, e))?;
        let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
        entries.push((entry.file_name(), is_dir));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(entries
        .into_iter()
        .map(|(name, is_dir)| (name.to_string_lossy().into_owned(), is_dir))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_matches_filepath_clean() {
        for (input, want) in [
            ("/a/b/../c", "/a/c"),
            ("/a/./b//c/", "/a/b/c"),
            ("/..", "/"),
            ("a/../..", ".."),
            ("", "."),
            ("./x", "x"),
            ("/", "/"),
        ] {
            assert_eq!(clean(Path::new(input)), PathBuf::from(want), "{input}");
        }
    }

    #[test]
    fn eval_symlinks_matches_go() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let real = fs::canonicalize(dir.path()).unwrap();
        fs::create_dir_all(real.join("a/b")).unwrap();
        fs::write(real.join("a/b/f.txt"), "x").unwrap();
        symlink("a/b", real.join("rel")).unwrap();
        symlink(real.join("a"), real.join("abs")).unwrap();
        symlink("missing-target", real.join("dangling")).unwrap();
        symlink("loop", real.join("loop")).unwrap();
        assert_eq!(
            eval_symlinks(&real.join("rel/f.txt")).unwrap(),
            real.join("a/b/f.txt")
        );
        assert_eq!(
            eval_symlinks(&real.join("abs/b/../b/f.txt")).unwrap(),
            real.join("a/b/f.txt")
        );
        assert_eq!(eval_symlinks(&real.join("rel/..")).unwrap(), real.join("a"));
        assert_eq!(
            eval_symlinks(&real.join("dangling"))
                .unwrap_err()
                .to_string(),
            format!(
                "lstat {}: no such file or directory",
                real.join("missing-target").display()
            )
        );
        assert_eq!(
            eval_symlinks(&real.join("nope/deeper"))
                .unwrap_err()
                .to_string(),
            format!(
                "lstat {}: no such file or directory",
                real.join("nope").display()
            )
        );
        assert_eq!(
            eval_symlinks(&real.join("loop")).unwrap_err().to_string(),
            "EvalSymlinks: too many links"
        );
    }

    #[test]
    fn read_file_reports_go_style_errors() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.txt");
        let err = read_file(&missing).unwrap_err();
        assert!(is_not_exist(&err));
        assert_eq!(
            err.to_string(),
            format!("open {}: no such file or directory", missing.display())
        );
        let err = read_file(dir.path()).unwrap_err();
        assert!(!is_not_exist(&err));
        assert_eq!(
            err.to_string(),
            format!("read {}: is a directory", dir.path().display())
        );
    }
}
