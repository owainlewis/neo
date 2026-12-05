//! The filesystem tools: `read_file`, `write_file`, `edit_file`. Port of
//! `fs.go`.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::SystemTime;

use neo_base::atomicfile::{self, strerror, GoIoError};
use neo_base::{BoxFuture, Ctx};
use neo_llm::{Input, ToolSpec};
use serde_json::json;

use crate::gofmt::go_lossy;
use crate::{must_string, opt_int, schema, Tool, ToolCtx, ToolError, MAX_OUTPUT_BYTES};

/// Caps the total bytes `read_file` returns in a single call. Larger files
/// must be paged via offset/limit.
pub const MAX_READ_BYTES: usize = MAX_OUTPUT_BYTES;

/// Builds the filesystem tools (`read_file`, `write_file`, `edit_file`, in
/// that order) sharing one view of what the agent has read. Each agent gets
/// its own set, so a subagent's reads never satisfy the coordinator's edits.
pub fn new_file_tools() -> Vec<Arc<dyn Tool>> {
    let (read, write, edit) = tracked_file_tools();
    vec![Arc::new(read), Arc::new(write), Arc::new(edit)]
}

fn tracked_file_tools() -> (ReadFile, WriteFile, EditFile) {
    let state = Some(Arc::new(FileState::default()));
    (
        ReadFile {
            state: state.clone(),
        },
        WriteFile {
            state: state.clone(),
        },
        EditFile { state },
    )
}

/// Remembers what a file looked like when the agent last read it.
/// `edit_file` consults it so a write cannot land on content the agent never
/// saw: the user saving in their editor, a git checkout, or a concurrent
/// work-mode subagent all change a file without the agent being able to
/// observe it.
#[derive(Debug, Default)]
struct FileState {
    seen: Mutex<HashMap<String, FileStamp>>,
}

/// Enough to catch a real external write. Hashing would be exact but a stat
/// is free and the difference does not come up in practice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    modified: Option<SystemTime>,
    size: u64,
}

fn stamp(path: &str) -> Option<FileStamp> {
    let meta = std::fs::metadata(path).ok()?;
    Some(FileStamp {
        modified: meta.modified().ok(),
        size: meta.len(),
    })
}

/// The absolute, lexically cleaned path (Go's `filepath.Abs`), so `f.txt` and
/// `./f.txt` name the same record.
fn state_key(path: &str) -> String {
    if path.starts_with('/') {
        return clean_path(path);
    }
    match std::env::current_dir() {
        Ok(cwd) => clean_path(&format!("{}/{}", cwd.display(), path)),
        Err(_) => path.to_string(),
    }
}

/// Go's `filepath.Clean` for Unix paths: collapse repeated separators, drop
/// `.` elements and resolve `..` lexically.
fn clean_path(path: &str) -> String {
    let rooted = path.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => match parts.last() {
                Some(&last) if last != ".." => {
                    parts.pop();
                }
                _ if rooted => {}
                _ => parts.push(".."),
            },
            other => parts.push(other),
        }
    }
    let joined = parts.join("/");
    match (rooted, joined.is_empty()) {
        (true, _) => format!("/{joined}"),
        (false, true) => ".".to_string(),
        (false, false) => joined,
    }
}

impl FileState {
    fn seen(&self) -> MutexGuard<'_, HashMap<String, FileStamp>> {
        // The map is only ever inserted into, so a poisoned lock still holds
        // usable data.
        self.seen
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Note the file's current state as what the agent has seen.
    fn record(&self, path: &str) {
        if let Some(current) = stamp(path) {
            self.seen().insert(state_key(path), current);
        }
    }

    /// Whether the file differs from what the agent last read. A path the
    /// agent has never read is not stale: trusting the model to read before
    /// it edits is fine, because that is a decision it can make. This guard
    /// is only for changes it cannot see.
    fn changed_since_read(&self, path: &str) -> bool {
        let Some(previous) = self.seen().get(&state_key(path)).copied() else {
            return false;
        };
        stamp(path).is_some_and(|current| current != previous)
    }
}

fn record(state: &Option<Arc<FileState>>, path: &str) {
    if let Some(state) = state {
        state.record(path);
    }
}

/// Run blocking filesystem work off the async executor.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, ToolError> + Send + 'static,
) -> Result<T, ToolError> {
    match tokio::task::spawn_blocking(work).await {
        Ok(result) => result,
        Err(err) => Err(ToolError::new(format!("tool task failed: {err}"))),
    }
}

fn go_io(op: &'static str, path: &str, err: std::io::Error) -> ToolError {
    ToolError::new(GoIoError::new(op, path, err).to_string())
}

/// Reads a file with a line-number gutter. `ReadFile::default()` tracks
/// nothing; use [`new_file_tools`] for the set that feeds `edit_file`'s
/// staleness guard.
#[derive(Clone, Debug, Default)]
pub struct ReadFile {
    state: Option<Arc<FileState>>,
}

impl Tool for ReadFile {
    fn name(&self) -> String {
        "read_file".to_string()
    }

    fn parallel_safe(&self, _input: &Input) -> bool {
        true
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "read_file".to_string(),
            description: "Read a file from disk. Each line is prefixed with its 1-indexed line number and a tab, matching the line numbers grep reports. Use offset/limit to page through large files.".to_string(),
            input_schema: schema(json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Absolute or relative path"},
                    "offset": {"type": "integer", "description": "1-indexed starting line (optional)"},
                    "limit": {"type": "integer", "description": "Maximum number of lines to return (optional)"},
                },
                "required": ["path"],
            })),
        }
    }

    fn run<'a>(
        &'a self,
        tcx: &'a ToolCtx,
        input: Input,
    ) -> BoxFuture<'a, Result<String, ToolError>> {
        Box::pin(async move {
            let path = must_string(&input, "path")?;
            let (offset, limit) = (opt_int(&input, "offset"), opt_int(&input, "limit"));
            let (ctx, state) = (tcx.ctx.clone(), self.state.clone());
            let read = blocking(move || {
                let out = read_file_window(&ctx, &path, offset, limit)?;
                // A partial read still counts: the stamp records that the
                // agent looked at this file, not that it saw all of it.
                record(&state, &path);
                Ok(out)
            });
            // The reader checks the context between chunks; racing it as well
            // covers an open that blocks (a FIFO with no writer).
            tcx.ctx.run(read).await?
        })
    }
}

/// The gutter for one line. The tab keeps the content column stable and gives
/// the model an unambiguous place to cut when it needs the raw text back for
/// `edit_file`.
fn line_number_prefix(line: i64) -> String {
    format!("{line:6}\t")
}

fn append_read_chunk(out: &mut Vec<u8>, chunk: &[u8]) -> Result<(), ToolError> {
    if out.len() + chunk.len() > MAX_READ_BYTES {
        return Err(ToolError::new(format!(
            "read_file: selection exceeds {MAX_READ_BYTES} bytes; narrow with offset/limit"
        )));
    }
    out.extend_from_slice(chunk);
    Ok(())
}

fn read_file_window(ctx: &Ctx, path: &str, offset: i64, limit: i64) -> Result<String, ToolError> {
    // Check before opening: a cancelled turn should report cancellation
    // rather than a filesystem error.
    if let Some(err) = ctx.err() {
        return Err(err.into());
    }
    let file = std::fs::File::open(path).map_err(|err| go_io("open", path, err))?;
    let file_empty = file.metadata().is_ok_and(|meta| meta.len() == 0);
    let mut reader = BufReader::new(file);

    let start_line = if offset > 0 { offset } else { 1 };
    let mut out: Vec<u8> = Vec::new();
    let mut line_no: i64 = 1;
    let mut selected: i64 = 0;
    let mut wrote_line = false;
    let mut in_selected_line = false;
    let mut last_line_ended_with_newline = false;

    while limit <= 0 || selected < limit {
        if let Some(err) = ctx.err() {
            return Err(ToolError::with_output(err.to_string(), go_lossy(&out)));
        }
        // Lines arrive in buffer-sized pieces, so a huge line is rejected by
        // the size cap without first being held in memory.
        let buffered = match reader.fill_buf() {
            Ok(buffered) => buffered,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(go_io("read", path, err)),
        };
        if buffered.is_empty() {
            // End of file. The position just after a final newline is
            // addressable and empty.
            if last_line_ended_with_newline && line_no >= start_line {
                if wrote_line {
                    append_read_chunk(&mut out, b"\n")?;
                }
                wrote_line = true;
            }
            break;
        }
        let (part, ends_line, consumed) = match buffered.iter().position(|&b| b == b'\n') {
            Some(i) => (&buffered[..i], true, i + 1),
            None => (buffered, false, buffered.len()),
        };
        last_line_ended_with_newline = ends_line;
        if line_no >= start_line {
            if !in_selected_line {
                if wrote_line {
                    append_read_chunk(&mut out, b"\n")?;
                }
                wrote_line = true;
                append_read_chunk(&mut out, line_number_prefix(line_no).as_bytes())?;
                in_selected_line = true;
            }
            append_read_chunk(&mut out, part)?;
        }
        if ends_line {
            if line_no >= start_line {
                selected += 1;
                in_selected_line = false;
            }
            line_no += 1;
        }
        reader.consume(consumed);
    }

    if offset > 0 && !wrote_line && (!file_empty || offset != 1) {
        return Err(ToolError::new(format!(
            "read_file: offset {offset} is past end of file"
        )));
    }
    Ok(go_lossy(&out))
}

fn atomic_write(path: &str, content: &[u8]) -> Result<(), ToolError> {
    atomicfile::write_preserve_mode(path, content, 0o644, 0o755).map_err(|err| match err {
        // Go renders the failed rename as an `os.LinkError`, naming both paths.
        atomicfile::Error::Replace { path, source } => ToolError::new(format!(
            "replace {}: rename {} {}: {}",
            path.display(),
            source.path.display(),
            path.display(),
            strerror(&source.source)
        )),
        other => ToolError::new(other.to_string()),
    })
}

/// Writes a whole file atomically, creating parent directories.
#[derive(Clone, Debug, Default)]
pub struct WriteFile {
    state: Option<Arc<FileState>>,
}

impl Tool for WriteFile {
    fn name(&self) -> String {
        "write_file".to_string()
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "write_file".to_string(),
            description:
                "Write content to a file, creating parent directories. Overwrites if exists."
                    .to_string(),
            input_schema: schema(json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "content": {"type": "string"},
                },
                "required": ["path", "content"],
            })),
        }
    }

    fn run<'a>(
        &'a self,
        _tcx: &'a ToolCtx,
        input: Input,
    ) -> BoxFuture<'a, Result<String, ToolError>> {
        Box::pin(async move {
            let path = must_string(&input, "path")?;
            let content = must_string(&input, "content")?;
            let state = self.state.clone();
            blocking(move || {
                atomic_write(&path, content.as_bytes())?;
                // Re-stamp so this write does not read as an external change
                // later.
                record(&state, &path);
                Ok(format!("wrote {} bytes to {}", content.len(), path))
            })
            .await
        })
    }
}

/// Replaces exactly one occurrence of a string in a file.
#[derive(Clone, Debug, Default)]
pub struct EditFile {
    state: Option<Arc<FileState>>,
}

impl Tool for EditFile {
    fn name(&self) -> String {
        "edit_file".to_string()
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "edit_file".to_string(),
            description: "Replace exactly one occurrence of old_string with new_string in a file. Fails if old_string is missing or appears more than once. Strip the line-number prefix read_file adds before matching; old_string must be the file's raw text.".to_string(),
            input_schema: schema(json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "old_string": {"type": "string"},
                    "new_string": {"type": "string"},
                },
                "required": ["path", "old_string", "new_string"],
            })),
        }
    }

    fn run<'a>(
        &'a self,
        _tcx: &'a ToolCtx,
        input: Input,
    ) -> BoxFuture<'a, Result<String, ToolError>> {
        Box::pin(async move {
            let path = must_string(&input, "path")?;
            let old = must_string(&input, "old_string")?;
            if old.is_empty() {
                return Err(ToolError::new(
                    "edit_file: old_string must not be empty; provide exact unique text to replace",
                ));
            }
            let new = must_string(&input, "new_string")?;
            let state = self.state.clone();
            blocking(move || edit_file(&state, &path, old.as_bytes(), new.as_bytes())).await
        })
    }
}

fn edit_file(
    state: &Option<Arc<FileState>>,
    path: &str,
    old: &[u8],
    new: &[u8],
) -> Result<String, ToolError> {
    if state.as_ref().is_some_and(|s| s.changed_since_read(path)) {
        return Err(ToolError::new(format!(
            "edit_file: {path} changed since you read it; read it again and redo the edit against its current contents"
        )));
    }
    let content = read_whole_file(path)
        .map_err(|err| ToolError::new(format!("edit_file: read {path}: {}", err.message)))?;
    let matches = find_all(&content, old);
    let at = match matches.as_slice() {
        [] => {
            return Err(ToolError::new(format!(
                "edit_file: old_string not found in {path}; read the file and retry with exact text"
            )))
        }
        [at] => *at,
        many => {
            return Err(ToolError::new(format!(
                "edit_file: old_string found {} times in {path}; include more surrounding text so it is unique",
                many.len()
            )))
        }
    };
    let mut out = Vec::with_capacity(content.len() - old.len() + new.len());
    out.extend_from_slice(&content[..at]);
    out.extend_from_slice(new);
    out.extend_from_slice(&content[at + old.len()..]);
    atomic_write(path, &out)?;
    // The agent has seen the result of its own edit, so it is not stale.
    record(state, path);
    Ok(format!("edited {path}"))
}

fn read_whole_file(path: &str) -> Result<Vec<u8>, ToolError> {
    let mut file = std::fs::File::open(path).map_err(|err| go_io("open", path, err))?;
    let mut content = Vec::new();
    file.read_to_end(&mut content)
        .map_err(|err| go_io("read", path, err))?;
    Ok(content)
}

/// Offsets of the non-overlapping occurrences of `needle` (Go's
/// `strings.Count` semantics). Works on bytes so files that are not UTF-8 can
/// still be edited.
fn find_all(haystack: &[u8], needle: &[u8]) -> Vec<usize> {
    let mut found = Vec::new();
    if needle.is_empty() || needle.len() > haystack.len() {
        return found;
    }
    let mut at = 0;
    while at + needle.len() <= haystack.len() {
        if haystack[at..].starts_with(needle) {
            found.push(at);
            at += needle.len();
        } else {
            // Jump to the next candidate first byte.
            match haystack[at + 1..].iter().position(|&b| b == needle[0]) {
                Some(skip) => at += 1 + skip,
                None => break,
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{cancelled, input, require_ripgrep, tcx};
    use crate::Grep;
    use serde_json::Value;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::time::Duration;

    async fn read(args: Value) -> Result<String, ToolError> {
        ReadFile::default().run(&tcx(), input(args)).await
    }

    async fn write(args: Value) -> Result<String, ToolError> {
        WriteFile::default().run(&tcx(), input(args)).await
    }

    async fn edit(args: Value) -> Result<String, ToolError> {
        EditFile::default().run(&tcx(), input(args)).await
    }

    fn file(dir: &tempfile::TempDir, name: &str, content: impl AsRef<[u8]>) -> String {
        let path = dir.path().join(name);
        std::fs::write(&path, content).unwrap();
        path.to_str().unwrap().to_string()
    }

    fn file_with_mode(dir: &tempfile::TempDir, name: &str, content: &str, mode: u32) -> String {
        let path = file(dir, name, content);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        path
    }

    fn file_mode(path: &str) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    /// Advance the modification time past the filesystem's timestamp
    /// granularity so the change is observable however fast the test runs.
    fn touch(path: &str) {
        let future = SystemTime::now() + Duration::from_secs(2);
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(future)
            .unwrap();
    }

    // Go: TestReadFile_Basic (+ conformance test_numbers_lines,
    // test_no_trailing_newline, test_long_line)
    #[tokio::test]
    async fn read_numbers_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = file(&dir, "hello.txt", "hi\nthere\n");
        assert_eq!(
            read(json!({"path": path})).await.unwrap(),
            "     1\thi\n     2\tthere\n"
        );
        let path = file(&dir, "blank.txt", "alpha\nbeta\n\ngamma\n");
        assert_eq!(
            read(json!({"path": path})).await.unwrap(),
            "     1\talpha\n     2\tbeta\n     3\t\n     4\tgamma\n"
        );
        let path = file(&dir, "open.txt", "alpha\nbeta");
        assert_eq!(
            read(json!({"path": path})).await.unwrap(),
            "     1\talpha\n     2\tbeta"
        );
        let long = "a".repeat(9000);
        let path = file(&dir, "long.txt", format!("{long}\nb\n"));
        assert_eq!(
            read(json!({"path": path})).await.unwrap(),
            format!("     1\t{long}\n     2\tb\n")
        );
        let path = file(&dir, "wide.txt", "x\n".repeat(1_000_000 / 2).as_bytes());
        let out = read(json!({"path": path, "offset": 123456, "limit": 1}))
            .await
            .unwrap();
        assert_eq!(out, "123456\tx");
    }

    // Go: TestReadFile_OffsetLimit (+ conformance test_offset_and_limit)
    #[tokio::test]
    async fn read_offset_and_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = file(&dir, "lines.txt", "a\nb\nc\nd\ne");
        // JSON numbers may arrive as floats.
        let out = read(json!({"path": path, "offset": 2.0, "limit": 2.0}))
            .await
            .unwrap();
        assert_eq!(out, "     2\tb\n     3\tc");

        let ten: String = (1..=10).map(|i| format!("line {i}\n")).collect();
        let path = file(&dir, "ten.txt", &ten);
        let get = |args: Value| read(args);
        assert_eq!(
            get(json!({"path": path, "offset": 4, "limit": 2}))
                .await
                .unwrap(),
            "     4\tline 4\n     5\tline 5"
        );
        assert_eq!(
            get(json!({"path": path, "limit": 1})).await.unwrap(),
            "     1\tline 1"
        );
        assert_eq!(
            get(json!({"path": path, "offset": 10})).await.unwrap(),
            "    10\tline 10\n"
        );
        assert_eq!(
            get(json!({"path": path, "offset": 9, "limit": 50}))
                .await
                .unwrap(),
            "     9\tline 9\n    10\tline 10\n"
        );
        let all = get(json!({"path": path, "offset": 0, "limit": 0}))
            .await
            .unwrap();
        assert_eq!(all.matches('\n').count(), 10);
        // Observed from the Go binary: negative and non-numeric values mean "unset".
        let all = get(json!({"path": path, "offset": -3, "limit": -1}))
            .await
            .unwrap();
        assert_eq!(all.matches('\n').count(), 10);
        let all = get(json!({"path": path, "offset": "2"})).await.unwrap();
        assert!(all.starts_with("     1\tline 1\n"));
    }

    // Go: TestReadFile_LargePaginatedRead
    #[tokio::test]
    async fn read_large_paginated() {
        let dir = tempfile::tempdir().unwrap();
        let mut content = String::new();
        let mut i = 1;
        while content.len() <= MAX_READ_BYTES + 1024 {
            content.push_str(&format!("line-{i:05}\n"));
            i += 1;
        }
        let path = file(&dir, "large-lines.txt", &content);
        let out = read(json!({"path": path, "offset": 250, "limit": 3}))
            .await
            .unwrap();
        assert_eq!(
            out,
            "   250\tline-00250\n   251\tline-00251\n   252\tline-00252"
        );
    }

    // Go: TestReadFile_OffsetPastEOF (+ conformance test_offset_past_end)
    #[tokio::test]
    async fn read_offset_past_end() {
        let dir = tempfile::tempdir().unwrap();
        let path = file(&dir, "short.txt", "a\nb");
        let err = read(json!({"path": path, "offset": 10, "limit": 2}))
            .await
            .unwrap_err();
        assert_eq!(
            err,
            ToolError::new("read_file: offset 10 is past end of file")
        );
        let err = read(json!({"path": path, "offset": 3})).await.unwrap_err();
        assert_eq!(err.message, "read_file: offset 3 is past end of file");

        let path = file(&dir, "two.txt", "one\ntwo\n");
        let err = read(json!({"path": path, "offset": 4})).await.unwrap_err();
        assert_eq!(err.message, "read_file: offset 4 is past end of file");
        // The position just after a final newline is addressable and empty.
        assert_eq!(read(json!({"path": path, "offset": 3})).await.unwrap(), "");

        let path = file(&dir, "empty.txt", "");
        let err = read(json!({"path": path, "offset": 2})).await.unwrap_err();
        assert_eq!(err.message, "read_file: offset 2 is past end of file");
    }

    // Go: TestReadFile_EmptyFileOffsetOne (+ conformance test_empty_file)
    #[tokio::test]
    async fn read_empty_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = file(&dir, "empty.txt", "");
        assert_eq!(read(json!({"path": path})).await.unwrap(), "");
        assert_eq!(read(json!({"path": path, "offset": 1})).await.unwrap(), "");
        assert_eq!(
            read(json!({"path": path, "offset": 1, "limit": 1}))
                .await
                .unwrap(),
            ""
        );
    }

    // Go: TestReadFile_OversizedNeedsPagination (+ conformance
    // test_selection_too_large)
    #[tokio::test]
    async fn read_oversized_needs_pagination() {
        let dir = tempfile::tempdir().unwrap();
        let want = "read_file: selection exceeds 65536 bytes; narrow with offset/limit";
        let path = file(&dir, "big.bin", "x".repeat(MAX_READ_BYTES + 1024));
        assert_eq!(
            read(json!({"path": path})).await.unwrap_err(),
            ToolError::new(want)
        );

        let path = file(&dir, "big.txt", format!("{}\n", "x".repeat(99)).repeat(700));
        assert_eq!(read(json!({"path": path})).await.unwrap_err().message, want);
        let out = read(json!({"path": path, "limit": 10})).await.unwrap();
        assert_eq!(out.len(), 10 * 106 + 9);
    }

    // Go: TestReadFile_PaginatedSelectionExceedsCap
    #[tokio::test]
    async fn read_paginated_selection_exceeds_cap() {
        let dir = tempfile::tempdir().unwrap();
        let path = file(&dir, "long-line.txt", "x".repeat(MAX_READ_BYTES + 1));
        let err = read(json!({"path": path, "offset": 1, "limit": 1}))
            .await
            .unwrap_err();
        assert_eq!(
            err.message,
            "read_file: selection exceeds 65536 bytes; narrow with offset/limit"
        );
    }

    #[tokio::test]
    async fn read_fills_the_cap_exactly() {
        let dir = tempfile::tempdir().unwrap();
        // One line: 7 bytes of gutter plus content, no trailing newline.
        let path = file(&dir, "fits.txt", "x".repeat(MAX_READ_BYTES - 7));
        assert_eq!(
            read(json!({"path": path})).await.unwrap().len(),
            MAX_READ_BYTES
        );
        let path = file(&dir, "over.txt", "x".repeat(MAX_READ_BYTES - 6));
        assert!(read(json!({"path": path})).await.is_err());
    }

    // Conformance: test_missing_file, test_directory, test_input_validation
    #[tokio::test]
    async fn read_errors_are_rendered_go_style() {
        let err = read(json!({"path": "nope/missing.txt"})).await.unwrap_err();
        assert_eq!(
            err,
            ToolError::new("open nope/missing.txt: no such file or directory")
        );
        let err = read(json!({"path": ""})).await.unwrap_err();
        assert_eq!(err.message, "open : no such file or directory");

        let dir = tempfile::tempdir().unwrap();
        let d = dir.path().to_str().unwrap();
        let err = read(json!({"path": d})).await.unwrap_err();
        assert_eq!(err.message, format!("read {d}: is a directory"));

        assert_eq!(
            read(json!({})).await.unwrap_err().message,
            "missing required input: path"
        );
        assert_eq!(
            read(json!({"path": 42})).await.unwrap_err().message,
            "input path must be a string"
        );
    }

    #[tokio::test]
    async fn read_replaces_invalid_utf8() {
        let dir = tempfile::tempdir().unwrap();
        let path = file(&dir, "latin1.txt", b"caf\xe9\n");
        assert_eq!(
            read(json!({"path": path})).await.unwrap(),
            "     1\tcaf\u{fffd}\n"
        );
    }

    // Go: TestReadFile_CancelledContextBeforeOpen
    #[tokio::test]
    async fn read_reports_cancellation_before_filesystem_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = file(&dir, "file.txt", "hi\n");
        let tcx = cancelled();
        let err = ReadFile::default()
            .run(&tcx, input(json!({"path": path})))
            .await
            .unwrap_err();
        assert_eq!(err.message, "context canceled");
        let absent = dir.path().join("absent");
        let err = ReadFile::default()
            .run(&tcx, input(json!({"path": absent.to_str().unwrap()})))
            .await
            .unwrap_err();
        assert_eq!(err.message, "context canceled");
    }

    // Go: TestReadFile_NumbersMatchGrep
    #[tokio::test]
    async fn read_numbers_match_grep() {
        require_ripgrep();
        let dir = tempfile::tempdir().unwrap();
        let path = file(&dir, "src.txt", "alpha\nbravo\nneedle\ndelta\n");
        let text = read(json!({"path": path})).await.unwrap();
        let found = Grep {
            root: dir.path().to_path_buf(),
        }
        .run(&tcx(), input(json!({"pattern": "needle"})))
        .await
        .unwrap();
        assert_eq!(found, "src.txt:3:needle");
        let line: i64 = found.split(':').nth(1).unwrap().parse().unwrap();
        assert!(
            text.contains(&format!("{}needle", line_number_prefix(line))),
            "{text}"
        );
    }

    // Go: TestWriteFile_CreatesAndIsAtomic (+ conformance
    // test_creates_file_and_parents, test_empty_content)
    #[tokio::test]
    async fn write_creates_file_and_parents() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/deeper/out.txt");
        let p = path.to_str().unwrap();
        let out = write(json!({"path": p, "content": "héllo\n"}))
            .await
            .unwrap();
        assert_eq!(out, format!("wrote 7 bytes to {p}"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "héllo\n");
        assert_eq!(file_mode(p), 0o644);
        let names: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["out.txt"], "leftover temp file");

        let empty = dir.path().join("empty.txt");
        let e = empty.to_str().unwrap();
        assert_eq!(
            write(json!({"path": e, "content": ""})).await.unwrap(),
            format!("wrote 0 bytes to {e}")
        );
        assert_eq!(std::fs::read(&empty).unwrap(), b"");
    }

    // Go: TestWriteFile_PreservesExistingMode
    #[tokio::test]
    async fn write_preserves_existing_mode() {
        for mode in [0o755, 0o600, 0o750] {
            let dir = tempfile::tempdir().unwrap();
            let path = file_with_mode(&dir, "f.txt", "old", mode);
            let out = write(json!({"path": path, "content": "new"}))
                .await
                .unwrap();
            assert_eq!(out, format!("wrote 3 bytes to {path}"));
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
            assert_eq!(file_mode(&path), mode);
        }
    }

    // Conformance: WriteFile.test_input_validation, test_parent_is_a_file
    #[tokio::test]
    async fn write_input_validation_and_errors() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("x.txt");
        let t = target.to_str().unwrap();
        assert_eq!(
            write(json!({"content": "x"})).await.unwrap_err().message,
            "missing required input: path"
        );
        assert_eq!(
            write(json!({"path": t})).await.unwrap_err().message,
            "missing required input: content"
        );
        assert_eq!(
            write(json!({"path": t, "content": 5}))
                .await
                .unwrap_err()
                .message,
            "input content must be a string"
        );
        assert!(!target.exists());

        let blocker = file(&dir, "blocker", "x");
        let child = format!("{blocker}/child.txt");
        let err = write(json!({"path": child, "content": "x"}))
            .await
            .unwrap_err();
        assert_eq!(
            err,
            ToolError::new(format!("stat {child}: not a directory"))
        );
    }

    // Observed from the Go binary: `replace d/: rename d/.tmp-N d/: file exists`.
    #[tokio::test]
    async fn write_onto_a_directory_names_both_paths_like_go() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("d")).unwrap();
        std::fs::write(dir.path().join("d/keep"), "x").unwrap();
        let target = format!("{}/d", dir.path().display());
        let err = write(json!({"path": target, "content": "x"}))
            .await
            .unwrap_err();
        let prefix = format!("replace {target}: rename {}/.tmp-", dir.path().display());
        assert!(err.message.starts_with(&prefix), "{}", err.message);
        assert!(
            err.message.contains(&format!(" {target}: ")),
            "{}",
            err.message
        );
    }

    // Go: TestEditFile_UniqueMatch (+ conformance
    // test_replaces_single_occurrence, test_multiline_and_deletion)
    #[tokio::test]
    async fn edit_replaces_single_occurrence() {
        let dir = tempfile::tempdir().unwrap();
        let path = file(&dir, "f.txt", "alpha bravo charlie");
        let out = edit(json!({"path": path, "old_string": "bravo", "new_string": "BRAVO"}))
            .await
            .unwrap();
        assert_eq!(out, format!("edited {path}"));
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "alpha BRAVO charlie"
        );

        let path = file(&dir, "multi.txt", "a\nb\nc\n");
        edit(json!({"path": path, "old_string": "b\nc\n", "new_string": ""}))
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "a\n");
    }

    #[tokio::test]
    async fn edit_works_on_files_that_are_not_utf8() {
        let dir = tempfile::tempdir().unwrap();
        let path = file(&dir, "latin1.txt", b"caf\xe9 one\ncaf\xe9 two\n");
        edit(json!({"path": path, "old_string": "one", "new_string": "1"}))
            .await
            .unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"caf\xe9 1\ncaf\xe9 two\n");
    }

    // Go: TestEditFile_PreservesExistingMode
    #[tokio::test]
    async fn edit_preserves_existing_mode() {
        for mode in [0o755, 0o600] {
            let dir = tempfile::tempdir().unwrap();
            let path = file_with_mode(&dir, "f.txt", "alpha bravo charlie", mode);
            edit(json!({"path": path, "old_string": "bravo", "new_string": "BRAVO"}))
                .await
                .unwrap();
            assert_eq!(file_mode(&path), mode);
        }
    }

    // Go: TestEditFile_AmbiguousMatchFailsAndDoesNotMutate (+ conformance
    // test_non_unique_match)
    #[tokio::test]
    async fn edit_ambiguous_match_fails_and_does_not_mutate() {
        let dir = tempfile::tempdir().unwrap();
        let path = file(&dir, "f.txt", "x x\nx\n");
        let err = edit(json!({"path": path, "old_string": "x", "new_string": "y"}))
            .await
            .unwrap_err();
        assert_eq!(
            err,
            ToolError::new(format!(
                "edit_file: old_string found 3 times in {path}; include more surrounding text so it is unique"
            ))
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "x x\nx\n");
    }

    #[test]
    fn occurrences_are_counted_without_overlap_like_go() {
        assert_eq!(find_all(b"foo foo foo", b"foo"), [0, 4, 8]);
        assert_eq!(find_all(b"aaaa", b"aa"), [0, 2]);
        assert_eq!(find_all(b"aaa", b"aa"), [0]);
        assert_eq!(find_all(b"abcabc", b"cab"), [2]);
        assert_eq!(find_all(b"abc", b"abcd"), Vec::<usize>::new());
        assert_eq!(find_all(b"abc", b"x"), Vec::<usize>::new());
        assert_eq!(find_all(b"", b"x"), Vec::<usize>::new());
        assert_eq!(find_all(b"xay", b"a"), [1]);
    }

    // Go: TestEditFile_MissingMatch (+ conformance test_target_not_found,
    // test_missing_file)
    #[tokio::test]
    async fn edit_missing_match_and_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = file(&dir, "f.txt", "nothing here");
        let err = edit(json!({"path": path, "old_string": "missing", "new_string": "x"}))
            .await
            .unwrap_err();
        assert_eq!(
            err,
            ToolError::new(format!(
                "edit_file: old_string not found in {path}; read the file and retry with exact text"
            ))
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "nothing here");

        let err = edit(json!({"path": "gone.txt", "old_string": "a", "new_string": "b"}))
            .await
            .unwrap_err();
        assert_eq!(
            err.message,
            "edit_file: read gone.txt: open gone.txt: no such file or directory"
        );
        let d = dir.path().to_str().unwrap();
        let err = edit(json!({"path": d, "old_string": "a", "new_string": "b"}))
            .await
            .unwrap_err();
        assert_eq!(
            err.message,
            format!("edit_file: read {d}: read {d}: is a directory")
        );
    }

    // Go: TestEditFile_EmptyMatchFailsAndDoesNotMutate (+ conformance
    // test_empty_old_string, EditFile.test_input_validation)
    #[tokio::test]
    async fn edit_empty_match_and_input_validation() {
        let dir = tempfile::tempdir().unwrap();
        let path = file(&dir, "f.txt", "leave me alone");
        let err = edit(json!({"path": path, "old_string": "", "new_string": "surprise"}))
            .await
            .unwrap_err();
        assert_eq!(
            err.message,
            "edit_file: old_string must not be empty; provide exact unique text to replace"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "leave me alone");

        let err = edit(json!({"path": path, "new_string": "y"}))
            .await
            .unwrap_err();
        assert_eq!(err.message, "missing required input: old_string");
        let err = edit(json!({"path": path, "old_string": "leave"}))
            .await
            .unwrap_err();
        assert_eq!(err.message, "missing required input: new_string");
        // Go checks the empty old_string before it looks for new_string.
        let err = edit(json!({"path": path, "old_string": ""}))
            .await
            .unwrap_err();
        assert!(err.message.contains("must not be empty"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "leave me alone");
    }

    // Go: TestEditFile_RejectsExternalChangeSinceRead (+ conformance
    // test_refuses_when_file_changed_since_it_was_read,
    // test_consecutive_edits_do_not_need_a_reread)
    #[tokio::test]
    async fn edit_rejects_external_change_since_read() {
        let tools = new_file_tools();
        let (read, write, edit) = (&tools[0], &tools[1], &tools[2]);
        assert_eq!(
            [read.name(), write.name(), edit.name()],
            ["read_file", "write_file", "edit_file"]
        );
        let tcx = tcx();
        let dir = tempfile::tempdir().unwrap();
        let path = file(&dir, "code.go", "original\n");

        read.run(&tcx, input(json!({"path": path}))).await.unwrap();
        // Something outside the agent rewrites the file. The unique-match
        // check would still pass, so only the stamp catches this.
        std::fs::write(&path, "original\nadded by the user\n").unwrap();
        touch(&path);

        let args = json!({"path": path, "old_string": "original", "new_string": "edited"});
        let err = edit.run(&tcx, input(args.clone())).await.unwrap_err();
        assert_eq!(
            err,
            ToolError::new(format!(
                "edit_file: {path} changed since you read it; read it again and redo the edit against its current contents"
            ))
        );

        // Re-reading clears it, under a different spelling of the same path.
        let respelled = format!("{}/./code.go", dir.path().display());
        read.run(&tcx, input(json!({"path": respelled})))
            .await
            .unwrap();
        assert_eq!(
            edit.run(&tcx, input(args)).await.unwrap(),
            format!("edited {path}")
        );

        // The agent's own edits and writes are not external changes.
        edit.run(
            &tcx,
            input(json!({"path": path, "old_string": "edited", "new_string": "again"})),
        )
        .await
        .unwrap();
        write
            .run(&tcx, input(json!({"path": path, "content": "replaced\n"})))
            .await
            .unwrap();
        edit.run(
            &tcx,
            input(json!({"path": path, "old_string": "replaced", "new_string": "final"})),
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "final\n");
    }

    #[tokio::test]
    async fn edit_detects_a_size_change_with_the_same_mtime() {
        let (read, _, edit) = tracked_file_tools();
        let tcx = tcx();
        let dir = tempfile::tempdir().unwrap();
        let path = file(&dir, "f.txt", "original\n");
        let mtime = std::fs::metadata(&path).unwrap().modified().unwrap();
        read.run(&tcx, input(json!({"path": path}))).await.unwrap();
        std::fs::write(&path, "original\nmore\n").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        let err = edit
            .run(
                &tcx,
                input(json!({"path": path, "old_string": "original", "new_string": "x"})),
            )
            .await
            .unwrap_err();
        assert!(
            err.message.contains("changed since you read it"),
            "{}",
            err.message
        );
    }

    // Go: TestEditFile_UnreadFileIsNotStale
    #[tokio::test]
    async fn edit_unread_file_is_not_stale() {
        let tools = new_file_tools();
        let dir = tempfile::tempdir().unwrap();
        let path = file(&dir, "never-read.txt", "hello\n");
        tools[2]
            .run(
                &tcx(),
                input(json!({"path": path, "old_string": "hello", "new_string": "bye"})),
            )
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "bye\n");
    }

    // Go: TestFileState_IsPerAgent
    #[tokio::test]
    async fn file_state_is_per_agent() {
        let dir = tempfile::tempdir().unwrap();
        let path = file(&dir, "shared.txt", "v1\n");
        let (_, _, coordinator_edit) = tracked_file_tools();
        let (subagent_read, _, subagent_edit) = tracked_file_tools();
        subagent_read
            .run(&tcx(), input(json!({"path": path})))
            .await
            .unwrap();
        std::fs::write(&path, "v2 from elsewhere\n").unwrap();
        touch(&path);
        let stale = |tool: &EditFile| tool.state.as_ref().unwrap().changed_since_read(&path);
        assert!(stale(&subagent_edit));
        assert!(
            !stale(&coordinator_edit),
            "a subagent's read must not register as the coordinator having read the file"
        );
    }

    #[test]
    fn paths_clean_like_go() {
        let cases = [
            ("/a/b/../c", "/a/c"),
            ("/a/./b//c/", "/a/b/c"),
            ("/..", "/"),
            ("/", "/"),
            ("a/../..", ".."),
            ("./f.txt", "f.txt"),
            ("", "."),
            ("../../a", "../../a"),
        ];
        for (path, want) in cases {
            assert_eq!(clean_path(path), want, "{path:?}");
        }
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(
            state_key("./x/../f.txt"),
            format!("{}/f.txt", cwd.display())
        );
        assert_eq!(state_key("f.txt"), state_key("./f.txt"));
        assert!(Path::new(&state_key("f.txt")).is_absolute());
    }
}
