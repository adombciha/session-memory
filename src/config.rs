use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::{SystemTime, UNIX_EPOCH};

use regex::Regex;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::hygiene;

pub const MAX_BOOTSTRAP_TOKENS: usize = 500;
pub const MAX_HANDOFF_BOOTSTRAP_TOKENS: usize = 220;
pub const MAX_SEARCH_TOKENS: usize = 800;
pub const MAX_HANDOFF_CHARS: usize = 1200;
pub const MAX_PIN_CHARS: usize = 800;
pub const MAX_REFERENCED_FILES: usize = 20;
pub const MAX_REFERENCED_FILE_CHARS: usize = 256;
pub const MAX_SNIPPET_BYTES: usize = 512;
pub const MAX_DB_BYTES: u64 = 26_214_400; // 25 MiB
pub const WAL_PASSIVE_THRESHOLD_BYTES: u64 = 1_048_576; // 1 MiB
pub const DIAG_MAX_BYTES: u64 = 5_242_880; // 5 MiB
pub const GC_GRACE_DAYS: u64 = 14;
pub const MAX_CORRUPT_SNAPSHOTS: usize = 3;
pub const MAX_INJECTIONS_AUDIT_ROWS: usize = 500;
pub const GIT_TIMEOUT_MS: u64 = 20;
pub const HOOK_READ_TIMEOUT_MS: u64 = 150;
pub const HOOK_STOP_TIMEOUT_MS: u64 = 250;
pub const READ_BUSY_TIMEOUT_MS: u64 = 50;
pub const WRITE_BUSY_TIMEOUT_MS: u64 = 150;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON parse/serialize error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("Unable to resolve home directory")]
    MissingHomeDir,
    #[error("Unknown enum value: {0}")]
    UnknownEnumValue(String),
}

fn default_ignore_paths() -> Vec<String> {
    vec![
        "*/.cache/auto-improve/*".to_string(),
        "*/.ai-company/*".to_string(),
    ]
}

fn default_pilot_paths() -> Vec<String> {
    Vec::new()
}

fn default_gc_grace_days() -> u64 {
    GC_GRACE_DAYS
}

/// Persistent user configuration loaded from `<data_dir>/config.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Config {
    #[serde(default = "default_ignore_paths")]
    pub ignore_paths: Vec<String>,
    #[serde(default = "default_pilot_paths")]
    pub pilot_paths: Vec<String>,
    #[serde(default = "default_gc_grace_days")]
    pub gc_grace_days: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            ignore_paths: default_ignore_paths(),
            pilot_paths: default_pilot_paths(),
            gc_grace_days: default_gc_grace_days(),
        }
    }
}

impl Config {
    /// Load `<data_dir>/config.json`, returning `Config::default()` if the file does not exist.
    pub fn load(data_dir: &Path) -> Result<Self, ConfigError> {
        let path = data_dir.join("config.json");
        match fs::read_to_string(&path) {
            Ok(raw) => Ok(serde_json::from_str(&raw)?),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(ConfigError::Io(err)),
        }
    }

    /// Fail-open loader for hook paths that falls back to `Config::default()` on error.
    pub fn load_or_default(data_dir: &Path) -> Self {
        Self::load(data_dir).unwrap_or_default()
    }
}

/// Return the current Unix epoch timestamp in seconds.
pub fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Create a directory tree and enforce `0o700` permissions on Unix.
pub fn ensure_dir_0700(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(path)?;
    }
    Ok(())
}

/// Create or overwrite a file with `0o600` permissions on Unix.
pub fn write_file_0600(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        ensure_dir_0700(parent)?;
    }
    let mut opts = OpenOptions::new();
    opts.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(path)?;
    file.write_all(bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

/// Create an empty marker file with `0o600` permissions on Unix.
pub fn touch_file_0600(path: &Path) -> std::io::Result<()> {
    write_file_0600(path, b"")
}

/// Return the effective UID by inspecting `/proc/self` without external FFI crates.
#[cfg(unix)]
pub fn current_uid() -> std::io::Result<u32> {
    use std::os::unix::fs::MetadataExt;
    Ok(fs::metadata("/proc/self")?.uid())
}

#[cfg(not(unix))]
pub fn current_uid() -> std::io::Result<u32> {
    Ok(0)
}

/// Resolve `$XDG_DATA_HOME/session-memory` or `<home>/.local/share/session-memory`.
pub fn data_dir() -> Result<PathBuf, ConfigError> {
    data_dir_with(&|k| std::env::var(k).ok())
}

/// Resolve `data_dir` using an injectable environment lookup.
pub fn data_dir_with(env: &dyn Fn(&str) -> Option<String>) -> Result<PathBuf, ConfigError> {
    if let Some(xdg) = env("XDG_DATA_HOME").filter(|v| !v.trim().is_empty()) {
        return Ok(PathBuf::from(xdg).join("session-memory"));
    }
    let home = dirs::home_dir().ok_or(ConfigError::MissingHomeDir)?;
    Ok(home.join(".local").join("share").join("session-memory"))
}

/// Resolve `$XDG_RUNTIME_DIR/session-memory/seeded` or `/tmp/session-memory-<uid>/seeded`.
pub fn runtime_seeded_dir() -> Result<PathBuf, ConfigError> {
    runtime_seeded_dir_with(&|k| std::env::var(k).ok())
}

/// Resolve `runtime_seeded_dir` using an injectable environment lookup.
pub fn runtime_seeded_dir_with(
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<PathBuf, ConfigError> {
    if let Some(xdg) = env("XDG_RUNTIME_DIR").filter(|v| !v.trim().is_empty()) {
        return Ok(PathBuf::from(xdg).join("session-memory").join("seeded"));
    }
    let uid = current_uid()?;
    Ok(PathBuf::from(format!("/tmp/session-memory-{uid}/seeded")))
}

/// Return `<data_dir>/workspaces/<workspace_id>`.
pub fn workspace_dir(data_dir: &Path, workspace_id: &str) -> PathBuf {
    data_dir.join("workspaces").join(workspace_id)
}

/// Compile a glob pattern (`*` -> `.*`, `?` -> `.`) into an anchored regex.
pub fn compile_glob(pattern: &str) -> Result<Regex, regex::Error> {
    let mut out = String::with_capacity(pattern.len() + 4);
    out.push('^');
    for ch in pattern.chars() {
        match ch {
            '*' => out.push_str(".*"),
            '?' => out.push('.'),
            _ => out.push_str(&regex::escape(&ch.to_string())),
        }
    }
    out.push('$');
    Regex::new(&out)
}

/// Return true if `path_str` matches any valid compiled glob in `globs`.
pub fn matches_any_glob(path_str: &str, globs: &[String]) -> bool {
    globs.iter().any(|pattern| {
        compile_glob(pattern)
            .map(|re| re.is_match(path_str))
            .unwrap_or(false)
    })
}

fn canonical_path_string(cwd: &Path) -> String {
    fs::canonicalize(cwd)
        .unwrap_or_else(|_| cwd.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

/// Evaluated at the top of both `hook` and all 4 `mcp` tools.
pub fn is_exempt(
    cwd: &Path,
    env: &dyn Fn(&str) -> Option<String>,
    cfg: &Config,
    data_dir: &Path,
) -> bool {
    if env("SESSION_MEMORY_DISABLED").as_deref() == Some("1") {
        return true;
    }
    if data_dir.join("paused").exists() {
        return true;
    }
    let canon = canonical_path_string(cwd);
    matches_any_glob(&canon, &cfg.ignore_paths)
}

/// Evaluated only for Turn-1 hook injection (never blocks Stop maintenance or MCP).
pub fn should_inject_turn1(cwd: &Path, env: &dyn Fn(&str) -> Option<String>, cfg: &Config) -> bool {
    if env("SESSION_MEMORY_INJECT").as_deref() == Some("0") {
        return false;
    }
    if cfg.pilot_paths.is_empty() {
        return true;
    }
    let canon = canonical_path_string(cwd);
    matches_any_glob(&canon, &cfg.pilot_paths)
}

macro_rules! impl_str_enum {
    ($ty:ty, { $($variant:ident => $str:literal),+ $(,)? }) => {
        impl $ty {
            pub fn as_str(&self) -> &'static str {
                match self {
                    $(Self::$variant => $str,)+
                }
            }
        }

        impl fmt::Display for $ty {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl FromStr for $ty {
            type Err = ConfigError;

            fn from_str(s: &str) -> Result<Self, Self::Err> {
                match s {
                    $($str => Ok(Self::$variant),)+
                    other => Err(ConfigError::UnknownEnumValue(other.to_string())),
                }
            }
        }
    };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HarnessKind {
    Claude,
    Codex,
    Agy,
}
impl_str_enum!(HarnessKind, { Claude => "claude", Codex => "codex", Agy => "agy" });

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookPhase {
    Start,
    Stop,
}
impl_str_enum!(HookPhase, { Start => "start", Stop => "stop" });

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookEventV1 {
    pub harness: HarnessKind,
    pub phase: HookPhase,
    pub session_id: String,
    pub cwd: PathBuf,
    pub source: Option<String>,
    pub stop_hook_active: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryScope {
    RepoDurable,
    BranchEphemeral,
    HandoffCheckpoint,
}
impl_str_enum!(MemoryScope, {
    RepoDurable => "repo_durable",
    BranchEphemeral => "branch_ephemeral",
    HandoffCheckpoint => "handoff_checkpoint",
});

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryKind {
    Habit,
    Gotcha,
    BranchState,
    Note,
}
impl_str_enum!(MemoryKind, {
    Habit => "habit",
    Gotcha => "gotcha",
    BranchState => "branch_state",
    Note => "note",
});

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryStatus {
    Active,
    Cold,
}
impl_str_enum!(MemoryStatus, { Active => "active", Cold => "cold" });

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryOrigin {
    McpHandoff,
    McpPin,
    CliNote,
}
impl_str_enum!(MemoryOrigin, {
    McpHandoff => "mcp_handoff",
    McpPin => "mcp_pin",
    CliNote => "cli_note",
});

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryRecord {
    pub id: i64,
    pub scope: MemoryScope,
    pub kind: MemoryKind,
    pub branch: String,
    pub content: String,
    pub content_hash: String,
    pub status: MemoryStatus,
    pub origin: MemoryOrigin,
    pub source_harness: String,
    pub source_session: Option<String>,
    pub anchor_commit: Option<String>,
    pub referenced_files: Vec<String>,
    pub seen_count: i64,
    pub pinned: bool,
    pub created_at: i64,
    pub updated_at: i64,
    pub last_verified_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffCard {
    pub goal: String,
    #[serde(default)]
    pub completed: Vec<String>,
    #[serde(default)]
    pub blockers: Vec<String>,
    #[serde(default)]
    pub next_steps: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InjectionAudit {
    pub id: i64,
    pub ts: i64,
    pub harness: String,
    pub session_id: String,
    pub branch: String,
    pub trigger: String,
    pub record_ids: Vec<i64>,
    pub scores: Vec<f64>,
    pub est_tokens: usize,
    pub latency_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagEvent {
    pub ts: i64,
    pub harness: String,
    pub phase: String,
    pub workspace_id: String,
    pub branch: String,
    pub session_id: String,
    pub outcome: String,
    pub latency_ms: u64,
    pub records_written: usize,
    pub est_tokens: usize,
    pub redacted_count: usize,
    pub error_code: Option<String>,
}

/// Sanitize and append one `DiagEvent` line to `<data_dir>/diag.jsonl`,
/// rotating atomically to `diag.jsonl.1` when size reaches `DIAG_MAX_BYTES`.
pub fn append_diag_event(data_dir: &Path, event: &DiagEvent) -> Result<(), ConfigError> {
    ensure_dir_0700(data_dir)?;

    let mut sanitized = event.clone();
    let (session_id, c1) = hygiene::sanitize_snippet(&sanitized.session_id);
    let (branch, c2) = hygiene::sanitize_snippet(&sanitized.branch);
    sanitized.session_id = session_id;
    sanitized.branch = branch;
    let mut extra_redacted = c1 + c2;
    if let Some(err) = sanitized.error_code.take() {
        let (clean_err, c3) = hygiene::sanitize_snippet(&err);
        extra_redacted += c3;
        sanitized.error_code = Some(clean_err);
    }
    sanitized.redacted_count += extra_redacted;

    let mut line = serde_json::to_string(&sanitized)?;
    line.push('\n');

    let diag_path = data_dir.join("diag.jsonl");
    let backup_path = data_dir.join("diag.jsonl.1");

    let current_size = match fs::metadata(&diag_path) {
        Ok(meta) => meta.len(),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => 0,
        Err(err) => return Err(ConfigError::Io(err)),
    };

    if current_size >= DIAG_MAX_BYTES
        || (current_size > 0 && current_size.saturating_add(line.len() as u64) > DIAG_MAX_BYTES)
    {
        fs::rename(&diag_path, &backup_path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&backup_path, fs::Permissions::from_mode(0o600));
        }
    }

    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&diag_path)?;
    file.write_all(line.as_bytes())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&diag_path, fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use tempfile::TempDir;

    #[test]
    fn partial_config_preserves_per_field_defaults() {
        let dir = TempDir::new().expect("tempdir");
        fs::write(dir.path().join("config.json"), r#"{"gc_grace_days": 30}"#).expect("write");
        let cfg = Config::load(dir.path()).expect("load");
        assert_eq!(cfg.gc_grace_days, 30);
        assert_eq!(
            cfg.ignore_paths,
            vec![
                "*/.cache/auto-improve/*".to_string(),
                "*/.ai-company/*".to_string()
            ]
        );
        assert!(cfg.pilot_paths.is_empty());

        let dir2 = TempDir::new().expect("tempdir2");
        fs::write(
            dir2.path().join("config.json"),
            r#"{"pilot_paths": ["/work/demo*"]}"#,
        )
        .expect("write2");
        let cfg2 = Config::load(dir2.path()).expect("load2");
        assert_eq!(cfg2.gc_grace_days, 14);
        assert_eq!(cfg2.pilot_paths, vec!["/work/demo*".to_string()]);
        assert_eq!(cfg2.ignore_paths.len(), 2);
    }

    #[test]
    fn missing_config_returns_defaults() {
        let dir = TempDir::new().expect("tempdir");
        let cfg = Config::load(dir.path()).expect("load");
        assert_eq!(cfg, Config::default());
    }

    #[test]
    fn glob_matches_nested_worktrees_and_escapes_regex_chars() {
        let globs = vec!["*/.cache/auto-improve/*".to_string()];
        assert!(matches_any_glob(
            "/home/user/.cache/auto-improve/wt-123/repo",
            &globs
        ));
        assert!(!matches_any_glob(
            "/home/user/Xcache/auto-improve/wt",
            &globs
        ));

        let q_globs = vec!["/tmp/proj-?".to_string()];
        assert!(matches_any_glob("/tmp/proj-a", &q_globs));
        assert!(!matches_any_glob("/tmp/proj-ab", &q_globs));
    }

    #[test]
    fn exemption_and_turn1_gates_are_properly_split() {
        let data_dir = TempDir::new().expect("data_dir");
        let work_dir = TempDir::new().expect("work_dir");
        let cfg = Config::default();
        let empty_env = |_: &str| -> Option<String> { None };

        assert!(!is_exempt(
            work_dir.path(),
            &empty_env,
            &cfg,
            data_dir.path()
        ));
        assert!(should_inject_turn1(work_dir.path(), &empty_env, &cfg));

        // SESSION_MEMORY_INJECT=0 disables Turn-1 injection only, not is_exempt.
        let shadow_env = |k: &str| -> Option<String> {
            if k == "SESSION_MEMORY_INJECT" {
                Some("0".to_string())
            } else {
                None
            }
        };
        assert!(!is_exempt(
            work_dir.path(),
            &shadow_env,
            &cfg,
            data_dir.path()
        ));
        assert!(!should_inject_turn1(work_dir.path(), &shadow_env, &cfg));

        // SESSION_MEMORY_DISABLED=1 triggers is_exempt.
        let disabled_env = |k: &str| -> Option<String> {
            if k == "SESSION_MEMORY_DISABLED" {
                Some("1".to_string())
            } else {
                None
            }
        };
        assert!(is_exempt(
            work_dir.path(),
            &disabled_env,
            &cfg,
            data_dir.path()
        ));

        // paused file triggers is_exempt.
        touch_file_0600(&data_dir.path().join("paused")).expect("touch paused");
        assert!(is_exempt(
            work_dir.path(),
            &empty_env,
            &cfg,
            data_dir.path()
        ));
        fs::remove_file(data_dir.path().join("paused")).expect("rm paused");

        // pilot_paths gates Turn-1 injection only.
        let pilot_cfg = Config {
            pilot_paths: vec![format!("{}*", work_dir.path().display())],
            ..Config::default()
        };
        assert!(should_inject_turn1(work_dir.path(), &empty_env, &pilot_cfg));
        let other_dir = TempDir::new().expect("other");
        assert!(!should_inject_turn1(
            other_dir.path(),
            &empty_env,
            &pilot_cfg
        ));
        assert!(!is_exempt(
            other_dir.path(),
            &empty_env,
            &pilot_cfg,
            data_dir.path()
        ));
    }

    #[test]
    fn runtime_seeded_dir_uses_uid_fallback_when_xdg_runtime_unset() {
        let mut map = HashMap::<String, String>::new();
        let env = |k: &str| map.get(k).cloned();
        let fallback = runtime_seeded_dir_with(&env).expect("fallback");
        let uid = current_uid().expect("uid");
        assert_eq!(
            fallback,
            PathBuf::from(format!("/tmp/session-memory-{uid}/seeded"))
        );

        map.insert("XDG_RUNTIME_DIR".to_string(), "/run/user/999".to_string());
        let env2 = |k: &str| map.get(k).cloned();
        let xdg = runtime_seeded_dir_with(&env2).expect("xdg");
        assert_eq!(xdg, PathBuf::from("/run/user/999/session-memory/seeded"));
    }

    #[cfg(unix)]
    #[test]
    fn permissions_enforce_0700_and_0600() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().expect("tempdir");
        let sub = dir.path().join("sec_dir");
        ensure_dir_0700(&sub).expect("dir");
        let file = sub.join("secret.txt");
        write_file_0600(&file, b"ok").expect("file");
        assert_eq!(
            fs::metadata(&sub).expect("meta").permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(&file).expect("meta").permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn diag_jsonl_sanitizes_and_rotates_at_5_mib() {
        let dir = TempDir::new().expect("tempdir");
        let diag_path = dir.path().join("diag.jsonl");
        // Pre-fill diag.jsonl to exactly 5 MiB.
        write_file_0600(&diag_path, &vec![b'a'; DIAG_MAX_BYTES as usize]).expect("prefill");

        let ev = DiagEvent {
            ts: 1_700_000_000,
            harness: "claude".to_string(),
            phase: "start".to_string(),
            workspace_id: "0123456789abcdef".to_string(),
            branch: "main".to_string(),
            session_id: "sess-1".to_string(),
            outcome: "ok".to_string(),
            latency_ms: 4,
            records_written: 0,
            est_tokens: 100,
            redacted_count: 0,
            error_code: Some("Bearer supersecret12345678 <session-memory-context".to_string()),
        };
        append_diag_event(dir.path(), &ev).expect("append");

        let backup = dir.path().join("diag.jsonl.1");
        assert!(backup.exists());
        assert_eq!(fs::metadata(&backup).expect("bmeta").len(), DIAG_MAX_BYTES);

        let content = fs::read_to_string(&diag_path).expect("read rotated");
        assert!(!content.contains("supersecret12345678"));
        assert!(!content.contains("<session-memory-context"));
        assert!(content.contains("Bearer [REDACTED]"));
        assert!(content.contains("[session-memory-context"));
        let parsed: DiagEvent = serde_json::from_str(content.trim()).expect("valid jsonl");
        assert!(parsed.redacted_count >= 1);
    }
}
