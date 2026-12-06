//! Git worktree lifecycle, diff accounting, commit, and merge helpers.

use std::path::{Path, PathBuf};
use std::process::Stdio;

use neo_protocol::{DiffStats, is_valid_thread_id};
use tokio::process::Command;
use tracing::warn;

use crate::DaemonError;

/// Maximum size of a unified diff returned over IPC (256 KiB).
pub const MAX_UNIFIED_DIFF_BYTES: usize = 256 * 1024;

/// Maximum size of an untracked file inspected for line counting (1 MiB).
const MAX_UNTRACKED_COUNT_BYTES: u64 = 1024 * 1024;

/// Maximum preview size per untracked file in `unified_diff` (16 KiB).
const MAX_UNTRACKED_PREVIEW_BYTES: usize = 16 * 1024;

/// Metadata for a git worktree provisioned for a Neo thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeInfo {
    pub repo_root: PathBuf,
    pub worktree_path: PathBuf,
    pub branch: String,
    pub base_branch: String,
}

struct GitOutput {
    status_ok: bool,
    stdout: String,
    stderr: String,
}

async fn run_git(cwd: &Path, args: &[&str]) -> Result<GitOutput, DaemonError> {
    let output = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await?;

    Ok(GitOutput {
        status_ok: output.status.success(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

fn format_git_failure(action: &str, out: &GitOutput) -> DaemonError {
    let stderr = out.stderr.trim();
    let stdout = out.stdout.trim();
    let detail = match (stderr.is_empty(), stdout.is_empty()) {
        (false, false) => format!("{stderr} | {stdout}"),
        (false, true) => stderr.to_string(),
        (true, false) => stdout.to_string(),
        (true, true) => "git exited with non-zero status".to_string(),
    };
    DaemonError::Git(format!("{action}: {detail}"))
}

/// Returns the git repository (or worktree) top-level directory containing `cwd`.
pub async fn repo_root(cwd: &Path) -> Option<PathBuf> {
    let out = run_git(cwd, &["rev-parse", "--show-toplevel"]).await.ok()?;
    if !out.status_ok {
        return None;
    }
    let trimmed = out.stdout.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(PathBuf::from(trimmed))
    }
}

/// Returns the active branch name in `repo_root`, falling back to short SHA if detached.
pub async fn current_branch(repo_root: &Path) -> Result<String, DaemonError> {
    let out = run_git(repo_root, &["rev-parse", "--abbrev-ref", "HEAD"]).await?;
    if !out.status_ok {
        return Err(format_git_failure("failed to resolve HEAD", &out));
    }
    let branch = out.stdout.trim();
    if branch == "HEAD" || branch.is_empty() {
        let sha_out = run_git(repo_root, &["rev-parse", "--short", "HEAD"]).await?;
        if !sha_out.status_ok {
            return Err(format_git_failure("failed to resolve short SHA", &sha_out));
        }
        return Ok(sha_out.stdout.trim().to_string());
    }
    Ok(branch.to_string())
}

/// Creates an isolated git worktree on branch `neo/<thread_id>` at
/// `<worktrees_base>/<repo_name>/<thread_id>`.
pub async fn create_worktree(
    repo_root: &Path,
    worktrees_base: &Path,
    thread_id: &str,
) -> Result<WorktreeInfo, DaemonError> {
    if !is_valid_thread_id(thread_id) {
        return Err(DaemonError::InvalidThreadId(thread_id.to_string()));
    }

    let base_branch = current_branch(repo_root).await?;
    let repo_name = repo_root
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("repo");
    let parent_dir = worktrees_base.join(repo_name);
    tokio::fs::create_dir_all(&parent_dir).await?;

    let worktree_path = parent_dir.join(thread_id);
    let branch = format!("neo/{thread_id}");
    let wt_str = worktree_path.to_string_lossy().into_owned();

    let out = run_git(
        repo_root,
        &["worktree", "add", "-b", &branch, &wt_str, "HEAD"],
    )
    .await?;
    if !out.status_ok {
        return Err(format_git_failure("git worktree add failed", &out));
    }

    Ok(WorktreeInfo {
        repo_root: repo_root.to_path_buf(),
        worktree_path,
        branch,
        base_branch,
    })
}

/// Computes compact git diff statistics (including untracked files) for `cwd`.
/// Non-git directories return [`DiffStats::default()`].
pub async fn diff_stats(cwd: &Path) -> DiffStats {
    let Some(root) = repo_root(cwd).await else {
        return DiffStats::default();
    };

    let mut stats = DiffStats::default();

    if let Ok(numstat) = run_git(&root, &["diff", "--numstat", "HEAD"]).await
        && numstat.status_ok
    {
        for line in numstat.stdout.lines() {
            let mut parts = line.splitn(3, '\t');
            let (Some(ins_s), Some(del_s), Some(_path)) =
                (parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            stats.files_changed += 1;
            if let Ok(ins) = ins_s.parse::<usize>() {
                stats.insertions += ins;
            }
            if let Ok(del) = del_s.parse::<usize>() {
                stats.deletions += del;
            }
        }
    }

    for rel in untracked_files(&root).await {
        stats.files_changed += 1;
        let full_path = root.join(&rel);
        if let Ok(meta) = tokio::fs::metadata(&full_path).await
            && meta.is_file()
            && meta.len() <= MAX_UNTRACKED_COUNT_BYTES
            && let Ok(bytes) = tokio::fs::read(&full_path).await
            && !looks_binary(&bytes)
        {
            let text = String::from_utf8_lossy(&bytes);
            stats.insertions += text.lines().count();
        }
    }

    stats
}

/// Returns `git diff HEAD` plus a compact preview of untracked files,
/// capped at [`MAX_UNIFIED_DIFF_BYTES`] (256 KiB).
pub async fn unified_diff(cwd: &Path) -> String {
    let Some(root) = repo_root(cwd).await else {
        return String::new();
    };

    let mut out = String::new();
    if let Ok(diff_out) = run_git(&root, &["diff", "HEAD"]).await
        && diff_out.status_ok
    {
        out.push_str(&diff_out.stdout);
    }

    let untracked = untracked_files(&root).await;
    if !untracked.is_empty() && out.len() < MAX_UNIFIED_DIFF_BYTES {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str("# Untracked files\n");
        for rel in &untracked {
            if out.len() >= MAX_UNIFIED_DIFF_BYTES {
                break;
            }
            let full_path = root.join(rel);
            out.push_str(&format!(
                "diff --git a/{rel} b/{rel}\nnew file\n--- /dev/null\n+++ b/{rel}\n"
            ));
            match tokio::fs::metadata(&full_path).await {
                Ok(meta) if meta.is_file() => {
                    if meta.len() > MAX_UNTRACKED_PREVIEW_BYTES as u64 {
                        out.push_str(&format!(
                            "@@ untracked file ({} bytes, preview omitted) @@\n",
                            meta.len()
                        ));
                    } else if let Ok(bytes) = tokio::fs::read(&full_path).await {
                        if looks_binary(&bytes) {
                            out.push_str(&format!(
                                "@@ binary untracked file ({} bytes) @@\n",
                                bytes.len()
                            ));
                        } else {
                            let text = String::from_utf8_lossy(&bytes);
                            let line_count = text.lines().count();
                            out.push_str(&format!("@@ -0,0 +1,{line_count} @@\n"));
                            for line in text.lines() {
                                if out.len() >= MAX_UNIFIED_DIFF_BYTES {
                                    break;
                                }
                                out.push('+');
                                out.push_str(line);
                                out.push('\n');
                            }
                        }
                    }
                }
                _ => {
                    out.push_str("@@ untracked entry @@\n");
                }
            }
        }
    }

    truncate_diff_to_cap(out, MAX_UNIFIED_DIFF_BYTES)
}

/// Stages all changes (`git add -A`) and commits with `message`,
/// returning the short commit SHA and subject line.
pub async fn commit_all(cwd: &Path, message: &str) -> Result<String, DaemonError> {
    let trimmed = message.trim();
    if trimmed.is_empty() {
        return Err(DaemonError::Git("commit message cannot be empty".into()));
    }

    let add_out = run_git(cwd, &["add", "-A"]).await?;
    if !add_out.status_ok {
        return Err(format_git_failure("git add failed", &add_out));
    }

    let commit_out = run_git(cwd, &["commit", "-m", trimmed]).await?;
    if !commit_out.status_ok {
        return Err(format_git_failure("git commit failed", &commit_out));
    }

    let log_out = run_git(cwd, &["log", "-1", "--oneline"]).await?;
    if log_out.status_ok && !log_out.stdout.trim().is_empty() {
        Ok(log_out.stdout.trim().to_string())
    } else {
        Ok(commit_out.stdout.trim().to_string())
    }
}

/// Merges `branch` into `base_branch` inside `repo_root`.
/// Fails cleanly if `repo_root` has uncommitted changes or if the merge conflicts.
pub async fn merge_into_base(
    repo_root: &Path,
    branch: &str,
    base_branch: &str,
) -> Result<String, DaemonError> {
    let status = run_git(repo_root, &["status", "--porcelain"]).await?;
    if !status.status_ok {
        return Err(format_git_failure("git status failed", &status));
    }
    if !status.stdout.trim().is_empty() {
        return Err(DaemonError::Git(format!(
            "cannot merge '{branch}' into '{base_branch}': repository working tree has uncommitted changes"
        )));
    }

    let active = current_branch(repo_root).await?;
    if active != base_branch {
        let checkout = run_git(repo_root, &["checkout", base_branch]).await?;
        if !checkout.status_ok {
            return Err(format_git_failure(
                &format!("failed to checkout base branch '{base_branch}'"),
                &checkout,
            ));
        }
    }

    let merge = run_git(repo_root, &["merge", "--no-edit", branch]).await?;
    if !merge.status_ok {
        let _ = run_git(repo_root, &["merge", "--abort"]).await;
        return Err(format_git_failure(
            &format!("merge of '{branch}' into '{base_branch}' failed"),
            &merge,
        ));
    }

    let summary = merge.stdout.trim();
    if summary.is_empty() {
        Ok(format!("Merged {branch} into {base_branch}"))
    } else {
        Ok(summary.to_string())
    }
}

/// Removes a worktree forcefully and optionally deletes its branch (best effort).
pub async fn remove_worktree(
    repo_root: &Path,
    worktree_path: &Path,
    branch: Option<&str>,
) -> Result<(), DaemonError> {
    let wt_str = worktree_path.to_string_lossy().into_owned();
    let rm_out = run_git(repo_root, &["worktree", "remove", "--force", &wt_str]).await?;
    if !rm_out.status_ok {
        if !worktree_path.exists() {
            let _ = run_git(repo_root, &["worktree", "prune"]).await;
        } else {
            return Err(format_git_failure("git worktree remove failed", &rm_out));
        }
    }

    if let Some(branch_name) = branch
        && !branch_name.is_empty()
    {
        match run_git(repo_root, &["branch", "-D", branch_name]).await {
            Ok(out) if !out.status_ok => {
                warn!(
                    branch = %branch_name,
                    stderr = %out.stderr.trim(),
                    "best-effort branch delete failed"
                );
            }
            Err(err) => {
                warn!(branch = %branch_name, error = %err, "best-effort branch delete failed");
            }
            Ok(_) => {}
        }
    }

    Ok(())
}

async fn untracked_files(repo_root: &Path) -> Vec<String> {
    let Ok(out) = run_git(
        repo_root,
        &[
            "-c",
            "core.quotepath=false",
            "status",
            "--porcelain",
            "-uall",
        ],
    )
    .await
    else {
        return Vec::new();
    };
    if !out.status_ok {
        return Vec::new();
    }

    let mut files = Vec::new();
    for line in out.stdout.lines() {
        if let Some(rest) = line.strip_prefix("?? ") {
            let trimmed = rest.trim();
            let unquoted = trimmed
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .unwrap_or(trimmed);
            if !unquoted.is_empty() {
                files.push(unquoted.to_string());
            }
        }
    }
    files
}

fn looks_binary(bytes: &[u8]) -> bool {
    let sample_len = bytes.len().min(8192);
    bytes[..sample_len].contains(&0)
}

fn truncate_diff_to_cap(mut text: String, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text;
    }
    const NOTICE: &str = "\n... [diff truncated at 256 KiB]\n";
    let target = max_bytes.saturating_sub(NOTICE.len());
    let mut end = target.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text.push_str(NOTICE);
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn init_test_repo(dir: &Path) {
        for args in [
            &["init", "-b", "main"][..],
            &["config", "user.name", "Neo Test"][..],
            &["config", "user.email", "neo@example.com"][..],
            &["config", "commit.gpgsign", "false"][..],
        ] {
            let out = run_git(dir, args).await.unwrap();
            assert!(out.status_ok, "git {:?} failed: {}", args, out.stderr);
        }
        tokio::fs::write(dir.join("README.md"), "line1\nline2\n")
            .await
            .unwrap();
        let out = run_git(dir, &["add", "-A"]).await.unwrap();
        assert!(out.status_ok);
        let out = run_git(dir, &["commit", "-m", "initial commit"])
            .await
            .unwrap();
        assert!(out.status_ok, "initial commit failed: {}", out.stderr);
    }

    #[tokio::test]
    async fn repo_root_and_non_git_dir() {
        let non_git = tempfile::tempdir().unwrap();
        assert_eq!(repo_root(non_git.path()).await, None);
        assert_eq!(diff_stats(non_git.path()).await, DiffStats::default());
        assert_eq!(unified_diff(non_git.path()).await, "");

        let repo = tempfile::tempdir().unwrap();
        init_test_repo(repo.path()).await;
        let sub = repo.path().join("nested");
        tokio::fs::create_dir_all(&sub).await.unwrap();

        let root = repo_root(&sub).await.unwrap();
        assert_eq!(
            tokio::fs::canonicalize(&root).await.unwrap(),
            tokio::fs::canonicalize(repo.path()).await.unwrap()
        );
        assert_eq!(current_branch(&root).await.unwrap(), "main");
    }

    #[tokio::test]
    async fn worktree_diff_commit_merge_and_remove_lifecycle() {
        let repo = tempfile::tempdir().unwrap();
        let wt_base = tempfile::tempdir().unwrap();
        init_test_repo(repo.path()).await;

        let info = create_worktree(repo.path(), wt_base.path(), "t-001")
            .await
            .unwrap();
        assert_eq!(info.branch, "neo/t-001");
        assert_eq!(info.base_branch, "main");
        assert!(info.worktree_path.is_dir());

        // Modify tracked file and create an untracked file.
        tokio::fs::write(
            info.worktree_path.join("README.md"),
            "line1\nchanged\nline3\n",
        )
        .await
        .unwrap();
        tokio::fs::write(info.worktree_path.join("new_file.txt"), "hello\nworld\n")
            .await
            .unwrap();

        let stats = diff_stats(&info.worktree_path).await;
        assert_eq!(stats.files_changed, 2);
        assert_eq!(stats.insertions, 4); // 2 lines in README + 2 lines in new_file
        assert_eq!(stats.deletions, 1);

        let diff = unified_diff(&info.worktree_path).await;
        assert!(diff.contains("README.md"));
        assert!(diff.contains("+changed"));
        assert!(diff.contains("new_file.txt"));
        assert!(diff.contains("+hello"));

        // Commit changes in worktree.
        let commit_summary = commit_all(&info.worktree_path, "feat: update readme and add file")
            .await
            .unwrap();
        assert!(commit_summary.contains("feat: update readme and add file"));
        assert!(diff_stats(&info.worktree_path).await.is_empty());

        // Dirty repo blocks merge cleanly.
        tokio::fs::write(repo.path().join("dirty.tmp"), "dirty")
            .await
            .unwrap();
        let dirty_err = merge_into_base(repo.path(), &info.branch, &info.base_branch)
            .await
            .unwrap_err();
        assert!(dirty_err.to_string().contains("uncommitted changes"));
        tokio::fs::remove_file(repo.path().join("dirty.tmp"))
            .await
            .unwrap();

        // Clean merge succeeds and lands file on main.
        let merge_msg = merge_into_base(repo.path(), &info.branch, &info.base_branch)
            .await
            .unwrap();
        assert!(!merge_msg.is_empty());
        let merged_content = tokio::fs::read_to_string(repo.path().join("new_file.txt"))
            .await
            .unwrap();
        assert_eq!(merged_content, "hello\nworld\n");

        // Remove worktree + branch.
        remove_worktree(repo.path(), &info.worktree_path, Some(&info.branch))
            .await
            .unwrap();
        assert!(!info.worktree_path.exists());
    }

    #[tokio::test]
    async fn merge_conflict_aborts_cleanly_with_error() {
        let repo = tempfile::tempdir().unwrap();
        let wt_base = tempfile::tempdir().unwrap();
        init_test_repo(repo.path()).await;

        let info = create_worktree(repo.path(), wt_base.path(), "t-conflict")
            .await
            .unwrap();

        // Diverging edits to README.md on worktree vs main.
        tokio::fs::write(info.worktree_path.join("README.md"), "branch edit\n")
            .await
            .unwrap();
        commit_all(&info.worktree_path, "branch change")
            .await
            .unwrap();

        tokio::fs::write(repo.path().join("README.md"), "main edit\n")
            .await
            .unwrap();
        commit_all(repo.path(), "main change").await.unwrap();

        let err = merge_into_base(repo.path(), &info.branch, &info.base_branch)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("merge of"));

        // Repo working tree was cleanly aborted back to clean state.
        let status = run_git(repo.path(), &["status", "--porcelain"])
            .await
            .unwrap();
        assert!(status.stdout.trim().is_empty());
    }

    #[tokio::test]
    async fn detached_head_falls_back_to_short_sha() {
        let repo = tempfile::tempdir().unwrap();
        init_test_repo(repo.path()).await;
        let out = run_git(repo.path(), &["checkout", "--detach", "HEAD"])
            .await
            .unwrap();
        assert!(out.status_ok);
        let branch = current_branch(repo.path()).await.unwrap();
        assert_ne!(branch, "HEAD");
        assert!(branch.len() >= 7);
    }

    #[test]
    fn truncate_diff_respects_cap_and_utf8_boundaries() {
        let big = "é".repeat(100);
        let capped = truncate_diff_to_cap(big, 80);
        assert!(capped.len() <= 80);
        assert!(capped.contains("truncated"));
    }
}
