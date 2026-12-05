//! Atomic single-file replacement. Port of `internal/atomicfile`.
//!
//! Atomicity protects against partial writes, not concurrent logical updates.

use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Errors keep Go's `<what>: <os error>` wording because tool results show them
/// to the model.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("create dir {}: {source}", dir.display())]
    CreateDir { dir: PathBuf, source: GoIoError },
    #[error("create temp file: {0}")]
    CreateTemp(GoIoError),
    #[error("chmod temp file: {0}")]
    Chmod(GoIoError),
    #[error("write temp file: {0}")]
    Write(GoIoError),
    #[error("close temp file: {0}")]
    Close(GoIoError),
    #[error("replace {}: {source}", path.display())]
    Replace { path: PathBuf, source: GoIoError },
    #[error("{0}")]
    Stat(GoIoError),
}

/// An I/O error rendered the way Go renders `*fs.PathError`:
/// `<op> <path>: <strerror in lower case>` (for example
/// `open missing.txt: no such file or directory`).
#[derive(Debug)]
pub struct GoIoError {
    pub op: &'static str,
    pub path: PathBuf,
    pub source: io::Error,
}

impl GoIoError {
    pub fn new(op: &'static str, path: impl AsRef<Path>, source: io::Error) -> Self {
        GoIoError {
            op,
            path: path.as_ref().to_path_buf(),
            source,
        }
    }
}

impl std::fmt::Display for GoIoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} {}: {}",
            self.op,
            self.path.display(),
            strerror(&self.source)
        )
    }
}

impl std::error::Error for GoIoError {}

/// The OS error text as Go prints it: the bare lower-case `strerror` string,
/// without Rust's ` (os error N)` suffix.
pub fn strerror(err: &io::Error) -> String {
    let text = err.to_string();
    let text = match text.find(" (os error ") {
        Some(i) => &text[..i],
        None => &text,
    };
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_lowercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_path(dir: &Path) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    dir.join(format!(".tmp-{}-{}-{}", std::process::id(), nanos, n))
}

/// Write `bytes` to `path` atomically with mode `perm`, creating parent
/// directories with mode `dir_perm`.
pub fn write(path: impl AsRef<Path>, bytes: &[u8], perm: u32, dir_perm: u32) -> Result<(), Error> {
    let path = path.as_ref();
    let dir = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };
    fs::DirBuilder::new()
        .recursive(true)
        .mode(dir_perm)
        .create(&dir)
        .map_err(|e| Error::CreateDir {
            dir: dir.clone(),
            source: GoIoError::new("mkdir", &dir, e),
        })?;

    let mut attempts = 0;
    let (tmp, mut file) = loop {
        let tmp = temp_path(&dir);
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
        {
            Ok(f) => break (tmp, f),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && attempts < 100 => attempts += 1,
            Err(e) => return Err(Error::CreateTemp(GoIoError::new("open", &tmp, e))),
        }
    };
    let result = (|| {
        file.set_permissions(fs::Permissions::from_mode(perm))
            .map_err(|e| Error::Chmod(GoIoError::new("chmod", &tmp, e)))?;
        file.write_all(bytes)
            .map_err(|e| Error::Write(GoIoError::new("write", &tmp, e)))?;
        file.flush()
            .map_err(|e| Error::Close(GoIoError::new("close", &tmp, e)))?;
        drop(file);
        fs::rename(&tmp, path).map_err(|e| Error::Replace {
            path: path.to_path_buf(),
            source: GoIoError::new("rename", &tmp, e),
        })
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// Like [`write`], but keeps the permission bits of an existing file and uses
/// `default_perm` only for a new one.
pub fn write_preserve_mode(
    path: impl AsRef<Path>,
    bytes: &[u8],
    default_perm: u32,
    dir_perm: u32,
) -> Result<(), Error> {
    let path = path.as_ref();
    let perm = match fs::metadata(path) {
        Ok(meta) => meta.permissions().mode() & 0o7777,
        Err(e) if e.kind() == io::ErrorKind::NotFound => default_perm,
        Err(e) => return Err(Error::Stat(GoIoError::new("stat", path, e))),
    };
    write(path, bytes, perm, dir_perm)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_and_creates_parents() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a/b/c.txt");
        write(&path, b"hello", 0o600, 0o755).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"hello");
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let names: Vec<_> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(
            names,
            vec![std::ffi::OsString::from("c.txt")],
            "temp file left behind"
        );
    }

    #[test]
    fn replaces_existing_content() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f");
        write(&path, b"one", 0o644, 0o755).unwrap();
        write(&path, b"two", 0o644, 0o755).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"two");
    }

    #[test]
    fn preserve_mode_keeps_existing_bits_and_defaults_new_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run.sh");
        write_preserve_mode(&path, b"a", 0o644, 0o755).unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o644
        );
        fs::set_permissions(&path, fs::Permissions::from_mode(0o750)).unwrap();
        write_preserve_mode(&path, b"b", 0o644, 0o755).unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o750
        );
    }

    #[test]
    fn parent_that_is_a_file_reports_go_style_stat_error() {
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("blocker");
        fs::write(&blocker, b"x").unwrap();
        let err = write_preserve_mode(blocker.join("child.txt"), b"x", 0o644, 0o755).unwrap_err();
        assert_eq!(
            err.to_string(),
            format!(
                "stat {}: not a directory",
                blocker.join("child.txt").display()
            )
        );
    }

    #[test]
    fn strerror_matches_go_wording() {
        let err = fs::read("/definitely/not/here").unwrap_err();
        assert_eq!(strerror(&err), "no such file or directory");
    }
}
