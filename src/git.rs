use std::collections::HashSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::config::GIT_TIMEOUT_MS;
use crate::hygiene;

#[derive(Debug, Error)]
pub enum GitError {
    #[error("git I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("git subprocess timed out after {0}ms")]
    Timeout(u64),
    #[error("git exited with status {status}: {stderr}")]
    NonZero { status: i32, stderr: String },
    #[error("git output was not valid UTF-8")]
    InvalidUtf8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WitnessStatus {
    Verified,
    FilesChanged,
    AnchorMissing,
}

impl WitnessStatus {
    pub fn witness_penalty(&self) -> f64 {
        match self {
            Self::Verified => 1.0,
            Self::FilesChanged | Self::AnchorMissing => 0.5,
        }
    }

    pub fn tag(&self) -> Option<&'static str> {
        match self {
            Self::Verified => None,
            Self::FilesChanged => Some("[UNVERIFIED / FILES CHANGED]"),
            Self::AnchorMissing => Some("[UNVERIFIED / ANCHOR MISSING]"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceInfo {
    pub canon_cwd: PathBuf,
    pub main_root: PathBuf,
    pub workspace_id: String,
    pub branch: String,
    pub head_sha: Option<String>,
    pub is_git: bool,
    pub is_detached: bool,
    pub dirty_count: usize,
    pub dirty_paths: Vec<String>,
    pub recent_subjects: Vec<String>,
}

impl WorkspaceInfo {
    /// Target branch for a handoff card: an explicit non-blank branch wins; otherwise the
    /// current branch, or `None` on detached HEAD (never an implicit `detached@<sha>` card).
    pub fn handoff_branch(&self, explicit: Option<&str>) -> Option<String> {
        match explicit.map(str::trim).filter(|s| !s.is_empty()) {
            Some(b) => Some(b.to_string()),
            None if self.is_detached => None,
            None => Some(self.branch.clone()),
        }
    }
}

/// Compute the 16-lowercase-hex workspace identifier (first 8 bytes of SHA-256).
pub fn workspace_id_for_path(path: &Path) -> String {
    let mut hasher = Sha256::new();
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        hasher.update(path.as_os_str().as_bytes());
    }
    #[cfg(not(unix))]
    {
        hasher.update(path.to_string_lossy().as_bytes());
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(16);
    for byte in &digest[..8] {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

fn run_git(cwd: &Path, args: &[&str], no_optional_locks: bool) -> Result<String, GitError> {
    run_git_with_timeout(cwd, args, no_optional_locks, GIT_TIMEOUT_MS)
}

fn run_git_with_timeout(
    cwd: &Path,
    args: &[&str],
    no_optional_locks: bool,
    timeout_ms: u64,
) -> Result<String, GitError> {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(cwd).arg("-c").arg("core.fsmonitor=false");
    if no_optional_locks {
        cmd.arg("--no-optional-locks");
    }
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn()?;
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();

    let stdout_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut pipe) = stdout_pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });
    let stderr_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut pipe) = stderr_pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });

    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let status = loop {
        match child.try_wait()? {
            Some(status) => break status,
            None => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = stdout_handle.join();
                    let _ = stderr_handle.join();
                    return Err(GitError::Timeout(timeout_ms));
                }
                thread::sleep(Duration::from_millis(1));
            }
        }
    };

    let stdout_bytes = stdout_handle.join().unwrap_or_default();
    let stderr_bytes = stderr_handle.join().unwrap_or_default();

    if !status.success() {
        return Err(GitError::NonZero {
            status: status.code().unwrap_or(-1),
            stderr: String::from_utf8_lossy(&stderr_bytes).trim().to_string(),
        });
    }

    String::from_utf8(stdout_bytes).map_err(|_| GitError::InvalidUtf8)
}

fn canonicalize_common_dir(canon_cwd: &Path, raw_common_dir: &str) -> PathBuf {
    let raw_path = Path::new(raw_common_dir.trim());
    let joined = if raw_path.is_relative() {
        canon_cwd.join(raw_path)
    } else {
        raw_path.to_path_buf()
    };
    std::fs::canonicalize(&joined).unwrap_or(joined)
}

fn parse_porcelain_v2_path(line: &str) -> Option<&str> {
    if let Some(rest) = line.strip_prefix("? ") {
        return Some(rest);
    }
    if line.starts_with("1 ") {
        return line.splitn(9, ' ').nth(8);
    }
    if line.starts_with("2 ") {
        return line
            .splitn(10, ' ')
            .nth(9)
            .and_then(|pair| pair.split('\t').next());
    }
    if line.starts_with("u ") {
        return line.splitn(11, ' ').nth(10);
    }
    None
}

/// Resolve canonical workspace identity, git branch/HEAD, and optional live snapshot.
pub fn resolve_workspace(cwd: &Path, include_snapshot: bool) -> WorkspaceInfo {
    let canon_cwd = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());

    let mut info = if let Ok(out) = run_git(
        &canon_cwd,
        &["rev-parse", "--git-common-dir", "--abbrev-ref", "HEAD"],
        true,
    ) {
        let lines: Vec<&str> = out.lines().map(str::trim).collect();
        if lines.len() >= 2 {
            let canon_common_dir = canonicalize_common_dir(&canon_cwd, lines[0]);
            let main_root = canon_common_dir
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| canon_cwd.clone());
            let workspace_id = workspace_id_for_path(&canon_common_dir);
            let abbrev_ref = lines[1];
            let head_sha = run_git(&canon_cwd, &["rev-parse", "--short", "HEAD"], true)
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let (is_detached, branch) = if abbrev_ref == "HEAD" {
                let short = head_sha.as_deref().unwrap_or("unknown");
                (true, format!("detached@{short}"))
            } else {
                (false, abbrev_ref.to_string())
            };
            WorkspaceInfo {
                canon_cwd: canon_cwd.clone(),
                main_root,
                workspace_id,
                branch,
                head_sha,
                is_git: true,
                is_detached,
                dirty_count: 0,
                dirty_paths: Vec::new(),
                recent_subjects: Vec::new(),
            }
        } else {
            non_git_workspace(&canon_cwd)
        }
    } else if let Ok(common_out) = run_git(&canon_cwd, &["rev-parse", "--git-common-dir"], true) {
        // Unborn HEAD (empty git repository with no commits yet).
        let canon_common_dir = canonicalize_common_dir(&canon_cwd, common_out.trim());
        let main_root = canon_common_dir
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| canon_cwd.clone());
        let workspace_id = workspace_id_for_path(&canon_common_dir);
        let branch = run_git(&canon_cwd, &["symbolic-ref", "--short", "HEAD"], true)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "HEAD".to_string());

        WorkspaceInfo {
            canon_cwd: canon_cwd.clone(),
            main_root,
            workspace_id,
            branch,
            head_sha: None,
            is_git: true,
            is_detached: false,
            dirty_count: 0,
            dirty_paths: Vec::new(),
            recent_subjects: Vec::new(),
        }
    } else {
        non_git_workspace(&canon_cwd)
    };

    if include_snapshot && info.is_git {
        if let Ok(status_out) = run_git(
            &info.canon_cwd,
            &["status", "--porcelain=v2", "--branch"],
            true,
        ) {
            for line in status_out.lines() {
                if line.starts_with('#') {
                    continue;
                }
                if let Some(raw_path) = parse_porcelain_v2_path(line) {
                    info.dirty_count += 1;
                    if info.dirty_paths.len() < 3 && !hygiene::is_sensitive_path(raw_path) {
                        info.dirty_paths.push(hygiene::escape_delimiters(raw_path));
                    }
                }
            }
        }

        if info.head_sha.is_some() {
            if let Ok(log_out) = run_git(&info.canon_cwd, &["log", "-3", "--format=%s"], true) {
                for subject in log_out.lines().map(str::trim).filter(|s| !s.is_empty()) {
                    if info.recent_subjects.len() >= 3 {
                        break;
                    }
                    let (clean, _) = hygiene::sanitize_snippet(subject);
                    if !clean.is_empty() {
                        info.recent_subjects.push(clean);
                    }
                }
            }
        }
    }

    info
}

fn non_git_workspace(canon_cwd: &Path) -> WorkspaceInfo {
    WorkspaceInfo {
        canon_cwd: canon_cwd.to_path_buf(),
        main_root: canon_cwd.to_path_buf(),
        workspace_id: workspace_id_for_path(canon_cwd),
        branch: "_default".to_string(),
        head_sha: None,
        is_git: false,
        is_detached: false,
        dirty_count: 0,
        dirty_paths: Vec::new(),
        recent_subjects: Vec::new(),
    }
}

/// List local branches (`refs/heads`) for `Stop` and `gc` stale-branch demotion only.
pub fn local_branches(cwd: &Path) -> Result<HashSet<String>, GitError> {
    let canon_cwd = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let out = run_git(
        &canon_cwd,
        &["for-each-ref", "--format=%(refname:short)", "refs/heads"],
        true,
    )?;
    Ok(out
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect())
}

/// Verify whether any `referenced_files` changed since `anchor_commit` in `canon_cwd`.
pub fn check_file_witness(
    canon_cwd: &Path,
    anchor_commit: Option<&str>,
    referenced_files: &[String],
) -> WitnessStatus {
    let Some(anchor_raw) = anchor_commit else {
        return WitnessStatus::Verified;
    };
    let anchor = anchor_raw.trim();
    if anchor.is_empty() || referenced_files.is_empty() {
        return WitnessStatus::Verified;
    }
    if anchor.starts_with('-') || anchor.chars().any(char::is_whitespace) {
        return WitnessStatus::AnchorMissing;
    }

    let range = format!("{anchor}..HEAD");
    let diff_out = match run_git(canon_cwd, &["diff", "--name-only", &range], true) {
        Ok(out) => out,
        Err(_) => return WitnessStatus::AnchorMissing,
    };

    let changed: HashSet<&str> = diff_out
        .lines()
        .map(|l| l.trim().trim_start_matches("./"))
        .filter(|l| !l.is_empty())
        .collect();

    for path in referenced_files {
        let normalized = path.trim().trim_start_matches("./");
        if changed.contains(normalized) {
            return WitnessStatus::FilesChanged;
        }
    }

    WitnessStatus::Verified
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    fn git_ok(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn init_repo(dir: &Path) {
        git_ok(dir, &["init", "-b", "main"]);
        git_ok(dir, &["config", "user.name", "Test Bot"]);
        git_ok(dir, &["config", "user.email", "test@example.invalid"]);
    }

    #[test]
    fn resolves_non_git_workspace() {
        let dir = TempDir::new().expect("tempdir");
        let ws = resolve_workspace(dir.path(), true);
        let canon = fs::canonicalize(dir.path()).expect("canon");
        assert!(!ws.is_git);
        assert!(!ws.is_detached);
        assert_eq!(ws.branch, "_default");
        assert_eq!(ws.head_sha, None);
        assert_eq!(ws.canon_cwd, canon);
        assert_eq!(ws.main_root, canon);
        assert_eq!(ws.workspace_id.len(), 16);
        assert!(ws.workspace_id.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn resolves_unborn_head_repo() {
        let dir = TempDir::new().expect("tempdir");
        init_repo(dir.path());
        let ws = resolve_workspace(dir.path(), true);
        let canon = fs::canonicalize(dir.path()).expect("canon");
        assert!(ws.is_git);
        assert!(!ws.is_detached);
        assert_eq!(ws.branch, "main");
        assert_eq!(ws.head_sha, None);
        assert_eq!(ws.main_root, canon);
    }

    #[test]
    fn resolves_linked_worktree_and_detached_head_and_snapshot() {
        let root_tmp = TempDir::new().expect("root");
        let repo = root_tmp.path().join("repo");
        fs::create_dir(&repo).expect("mkdir");
        init_repo(&repo);

        fs::write(repo.join("a.txt"), "one\n").expect("write");
        git_ok(&repo, &["add", "a.txt"]);
        git_ok(&repo, &["commit", "-m", "initial commit"]);
        let c1 = git_ok(&repo, &["rev-parse", "--short", "HEAD"]);

        let sub = repo.join("nested/sub");
        fs::create_dir_all(&sub).expect("sub");

        // Linked worktree on branch feat/wt
        let wt_dir = root_tmp.path().join("wt-feat");
        git_ok(
            &repo,
            &[
                "worktree",
                "add",
                "-b",
                "feat/wt",
                wt_dir.to_str().expect("utf8"),
            ],
        );

        // Dirty sensitive and non-sensitive files in linked worktree
        fs::write(wt_dir.join(".env"), "SECRET=1\n").expect("env");
        fs::write(wt_dir.join("notes.md"), "wip\n").expect("notes");

        let ws_sub = resolve_workspace(&sub, false);
        let ws_wt = resolve_workspace(&wt_dir, true);

        let canon_repo = fs::canonicalize(&repo).expect("canon repo");
        let canon_wt = fs::canonicalize(&wt_dir).expect("canon wt");

        assert_eq!(ws_sub.workspace_id, ws_wt.workspace_id);
        assert_eq!(ws_sub.main_root, canon_repo);
        assert_eq!(ws_wt.main_root, canon_repo);
        assert_eq!(ws_wt.canon_cwd, canon_wt);
        assert_eq!(ws_wt.branch, "feat/wt");
        assert_eq!(ws_wt.head_sha.as_deref(), Some(c1.as_str()));
        assert_eq!(ws_wt.dirty_count, 2);
        assert_eq!(ws_wt.dirty_paths, vec!["notes.md".to_string()]);
        assert_eq!(ws_wt.recent_subjects, vec!["initial commit".to_string()]);

        // Local branches
        let branches = local_branches(&wt_dir).expect("branches");
        assert!(branches.contains("main"));
        assert!(branches.contains("feat/wt"));

        // Detached HEAD
        git_ok(&wt_dir, &["checkout", "--detach", "HEAD"]);
        let ws_det = resolve_workspace(&wt_dir, false);
        assert!(ws_det.is_detached);
        assert_eq!(ws_det.branch, format!("detached@{c1}"));
    }

    #[test]
    fn witness_checks_verified_changed_and_missing_anchor() {
        let dir = TempDir::new().expect("tempdir");
        init_repo(dir.path());
        fs::write(dir.path().join("src.rs"), "v1\n").expect("w1");
        fs::write(dir.path().join("other.rs"), "o1\n").expect("o1");
        git_ok(dir.path(), &["add", "."]);
        git_ok(dir.path(), &["commit", "-m", "c1"]);
        let anchor = git_ok(dir.path(), &["rev-parse", "HEAD"]);

        let canon = fs::canonicalize(dir.path()).expect("canon");
        assert_eq!(
            check_file_witness(&canon, Some(&anchor), &["src.rs".to_string()]),
            WitnessStatus::Verified
        );

        fs::write(dir.path().join("src.rs"), "v2\n").expect("w2");
        git_ok(dir.path(), &["add", "src.rs"]);
        git_ok(dir.path(), &["commit", "-m", "c2"]);

        assert_eq!(
            check_file_witness(&canon, Some(&anchor), &["other.rs".to_string()]),
            WitnessStatus::Verified
        );
        assert_eq!(
            check_file_witness(&canon, Some(&anchor), &["src.rs".to_string()]),
            WitnessStatus::FilesChanged
        );
        assert_eq!(
            check_file_witness(
                &canon,
                Some("deadbeefdeadbeefdeadbeefdeadbeefdeadbeef"),
                &["src.rs".to_string()]
            ),
            WitnessStatus::AnchorMissing
        );
        assert_eq!(
            check_file_witness(&canon, None, &["src.rs".to_string()]),
            WitnessStatus::Verified
        );
    }
}
