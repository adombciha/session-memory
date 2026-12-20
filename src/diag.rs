use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::config::{ensure_dir_0700, ConfigError, DIAG_MAX_BYTES};
use crate::hygiene;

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
    use crate::config::write_file_0600;
    use tempfile::TempDir;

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
