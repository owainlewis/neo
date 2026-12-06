//! Append-only JSONL thread ledger (`<state_dir>/threads/<thread_id>.jsonl`).

use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use neo_protocol::{ThreadStatus, ThreadSummary, TranscriptItem, is_valid_thread_id};
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::DaemonError;

/// One append-only record stored per line in `<thread_id>.jsonl`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "record", rename_all = "snake_case")]
pub enum ThreadRecord {
    Summary { summary: Box<ThreadSummary> },
    Item { item: TranscriptItem },
}

/// Append-only JSONL thread store persisted on local disk.
#[derive(Debug, Clone)]
pub struct ThreadStore {
    threads_dir: PathBuf,
}

impl ThreadStore {
    pub fn new(threads_dir: PathBuf) -> Self {
        Self { threads_dir }
    }

    pub fn threads_dir(&self) -> &Path {
        &self.threads_dir
    }

    fn thread_path(&self, thread_id: &str) -> Result<PathBuf, DaemonError> {
        if !is_valid_thread_id(thread_id) {
            return Err(DaemonError::InvalidThreadId(thread_id.to_string()));
        }
        Ok(self.threads_dir.join(format!("{thread_id}.jsonl")))
    }

    fn append_record(&self, thread_id: &str, record: &ThreadRecord) -> Result<(), DaemonError> {
        let path = self.thread_path(thread_id)?;
        fs::create_dir_all(&self.threads_dir)?;

        let mut opts = OpenOptions::new();
        opts.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }

        let mut file = opts.open(&path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
        }

        let mut encoded = serde_json::to_string(record)?;
        encoded.push('\n');
        file.write_all(encoded.as_bytes())?;
        file.flush()?;
        Ok(())
    }

    /// Appends a [`ThreadRecord::Summary`] snapshot; the latest summary wins on reload.
    pub fn save_summary(&self, summary: &ThreadSummary) -> Result<(), DaemonError> {
        self.append_record(
            &summary.id,
            &ThreadRecord::Summary {
                summary: Box::new(summary.clone()),
            },
        )
    }

    /// Appends one finalized [`TranscriptItem`] to the thread's JSONL ledger.
    pub fn append_item(&self, thread_id: &str, item: &TranscriptItem) -> Result<(), DaemonError> {
        self.append_record(thread_id, &ThreadRecord::Item { item: item.clone() })
    }

    /// Loads the latest summary and all transcript items for a thread, or `None` if absent.
    pub fn load_thread(
        &self,
        thread_id: &str,
    ) -> Result<Option<(ThreadSummary, Vec<TranscriptItem>)>, DaemonError> {
        let path = self.thread_path(thread_id)?;
        if !path.is_file() {
            return Ok(None);
        }

        let file = fs::File::open(&path)?;
        let reader = BufReader::new(file);
        let mut latest_summary: Option<ThreadSummary> = None;
        let mut items = Vec::new();

        for (line_no, line_res) in reader.lines().enumerate() {
            let line = line_res?;
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            match serde_json::from_str::<ThreadRecord>(trimmed) {
                Ok(ThreadRecord::Summary { summary }) => {
                    latest_summary = Some(*summary);
                }
                Ok(ThreadRecord::Item { item }) => {
                    items.push(item);
                }
                Err(err) => {
                    warn!(
                        path = %path.display(),
                        line = line_no + 1,
                        error = %err,
                        "skipping malformed thread ledger record"
                    );
                }
            }
        }

        Ok(latest_summary.map(|summary| (summary, items)))
    }

    /// Lists all persisted threads, newest `updated_at` first.
    /// Resets any stale `Running` / `WaitingApproval` status from a previous dead daemon
    /// to `Idle` and clears `pending_permissions`.
    pub fn list_threads(&self) -> Result<Vec<ThreadSummary>, DaemonError> {
        if !self.threads_dir.is_dir() {
            return Ok(Vec::new());
        }

        let mut threads = Vec::new();
        for entry_res in fs::read_dir(&self.threads_dir)? {
            let entry = entry_res?;
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if !is_valid_thread_id(stem) {
                continue;
            }

            match self.load_thread(stem) {
                Ok(Some((mut summary, _))) => {
                    sanitize_reloaded_summary(&mut summary);
                    threads.push(summary);
                }
                Ok(None) => {}
                Err(err) => {
                    warn!(thread_id = %stem, error = %err, "failed to load persisted thread");
                }
            }
        }

        threads.sort_by_key(|t| std::cmp::Reverse(t.updated_at));
        Ok(threads)
    }

    /// Deletes the `.jsonl` file for a thread if it exists.
    pub fn delete_thread(&self, thread_id: &str) -> Result<(), DaemonError> {
        let path = self.thread_path(thread_id)?;
        match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(DaemonError::Io(err)),
        }
    }
}

/// Resets transient live-process statuses from a previous daemon lifetime.
pub(crate) fn sanitize_reloaded_summary(summary: &mut ThreadSummary) {
    if matches!(
        summary.status,
        ThreadStatus::Running | ThreadStatus::WaitingApproval
    ) {
        summary.status = ThreadStatus::Idle;
    }
    summary.pending_permissions.clear();
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, Utc};
    use neo_protocol::{DiffStats, PermissionOption, PermissionRequest, UsageStats};

    fn sample_summary(id: &str, status: ThreadStatus, age_secs: i64) -> ThreadSummary {
        let now = Utc::now() - Duration::seconds(age_secs);
        ThreadSummary {
            id: id.to_string(),
            title: format!("Thread {id}"),
            harness_id: "agy".to_string(),
            harness_label: "Antigravity (ACP)".to_string(),
            model: Some("claude-sonnet".to_string()),
            available_models: Vec::new(),
            repo_root: PathBuf::from("/tmp/repo"),
            cwd: PathBuf::from("/tmp/repo"),
            worktree_path: None,
            branch: Some("main".to_string()),
            base_branch: None,
            remote_session_id: Some("sess-1".to_string()),
            status,
            diff_stats: DiffStats::default(),
            usage: UsageStats::default(),
            pending_permissions: Vec::new(),
            created_at: now,
            updated_at: now,
            last_error: None,
        }
    }

    #[test]
    fn append_reload_and_stale_status_reset() {
        let dir = tempfile::tempdir().unwrap();
        let store = ThreadStore::new(dir.path().join("threads"));

        let mut older = sample_summary("t-old", ThreadStatus::Idle, 120);
        store.save_summary(&older).unwrap();
        older.title = "Updated title".to_string();
        older.status = ThreadStatus::Running;
        older.pending_permissions.push(PermissionRequest {
            id: "p1".to_string(),
            thread_id: "t-old".to_string(),
            title: "Run cargo test".to_string(),
            kind: "command".to_string(),
            detail: "cargo test".to_string(),
            options: vec![PermissionOption {
                id: "allow".to_string(),
                label: "Allow".to_string(),
                allow: true,
            }],
        });
        store.save_summary(&older).unwrap();

        let item1 = TranscriptItem::User {
            text: "Fix bug".to_string(),
            timestamp: Utc::now(),
        };
        let item2 = TranscriptItem::Assistant {
            text: "Fixed!".to_string(),
            thinking: "Checking code".to_string(),
            timestamp: Utc::now(),
        };
        store.append_item("t-old", &item1).unwrap();
        store.append_item("t-old", &item2).unwrap();

        let newer = sample_summary("t-new", ThreadStatus::WaitingApproval, 10);
        store.save_summary(&newer).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let meta = fs::metadata(store.threads_dir().join("t-old.jsonl")).unwrap();
            assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        }

        // load_thread returns latest summary + ordered items.
        let (loaded, items) = store.load_thread("t-old").unwrap().unwrap();
        assert_eq!(loaded.title, "Updated title");
        assert_eq!(items.len(), 2);
        assert_eq!(items[0], item1);
        assert_eq!(items[1], item2);

        // list_threads sorts newest first and resets Running/WaitingApproval -> Idle.
        let listed = store.list_threads().unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].id, "t-new");
        assert_eq!(listed[0].status, ThreadStatus::Idle);
        assert_eq!(listed[1].id, "t-old");
        assert_eq!(listed[1].title, "Updated title");
        assert_eq!(listed[1].status, ThreadStatus::Idle);
        assert!(listed[1].pending_permissions.is_empty());

        // Delete removes thread cleanly.
        store.delete_thread("t-old").unwrap();
        assert!(store.load_thread("t-old").unwrap().is_none());
    }

    #[test]
    fn rejects_invalid_thread_ids() {
        let dir = tempfile::tempdir().unwrap();
        let store = ThreadStore::new(dir.path().join("threads"));
        assert!(store.load_thread("../escape").is_err());
        assert!(store.delete_thread("a/b").is_err());
    }
}
