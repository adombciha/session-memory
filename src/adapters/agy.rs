use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::json;

use crate::adapters::{AdapterError, HarnessAdapter};
use crate::config::{self, HarnessKind, HookEventV1, HookPhase};

#[derive(Debug, Default, Clone, Copy)]
pub struct AgyAdapter;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AgyPayload {
    conversation_id: String,
    #[serde(default)]
    workspace_paths: Vec<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default, alias = "transcript_path")]
    transcript_path: Option<String>,
}

/// Resolve the default Antigravity CLI transcript path under `home` if the ID is safe and exists.
pub fn fallback_transcript_path_under(home: &Path, conversation_id: &str) -> Option<PathBuf> {
    let trimmed = conversation_id.trim();
    let safe = sanitize_conversation_id(trimmed).ok()?;
    if safe != trimmed {
        return None;
    }
    let path = home
        .join(".gemini")
        .join("antigravity-cli")
        .join("brain")
        .join(&safe)
        .join(".system_generated")
        .join("logs")
        .join("transcript.jsonl");
    path.is_file().then_some(path)
}

/// Sanitize an `agy` `conversationId` so marker paths cannot traverse outside `runtime_seeded_dir()`.
pub fn sanitize_conversation_id(conversation_id: &str) -> Result<String, AdapterError> {
    let trimmed = conversation_id.trim();
    if trimmed.is_empty() {
        return Err(AdapterError::MissingField("conversationId"));
    }

    let mut clean: String = trimmed
        .chars()
        .map(|ch| match ch {
            '/' | '\\' | '\0' => '_',
            _ => ch,
        })
        .collect();
    while clean.contains("..") {
        clean = clean.replace("..", "_");
    }
    if clean == "." {
        clean = "_".to_string();
    }
    if clean.is_empty() {
        return Err(AdapterError::InvalidField {
            field: "conversationId",
            reason: "empty after sanitization".to_string(),
        });
    }
    Ok(clean)
}

/// Build the per-conversation turn-2+ short-circuit marker path under `seeded_dir`.
pub fn agy_marker_path(seeded_dir: &Path, conversation_id: &str) -> Result<PathBuf, AdapterError> {
    let safe_id = sanitize_conversation_id(conversation_id)?;
    Ok(seeded_dir.join(format!("agy-{safe_id}")))
}

/// Return true if the `agy` turn-2+ short-circuit marker exists on disk.
pub fn agy_marker_exists(seeded_dir: &Path, conversation_id: &str) -> Result<bool, AdapterError> {
    Ok(agy_marker_path(seeded_dir, conversation_id)?.exists())
}

/// Create the `0o600` `agy` turn-2+ short-circuit marker under `seeded_dir`.
pub fn write_agy_marker(seeded_dir: &Path, conversation_id: &str) -> Result<PathBuf, AdapterError> {
    let path = agy_marker_path(seeded_dir, conversation_id)?;
    config::touch_file_0600(&path)?;
    Ok(path)
}

impl HarnessAdapter for AgyAdapter {
    fn kind(&self) -> HarnessKind {
        HarnessKind::Agy
    }

    fn parse_hook_stdin(&self, phase: HookPhase, raw: &str) -> Result<HookEventV1, AdapterError> {
        if phase == HookPhase::PreCompact {
            return Err(AdapterError::UnsupportedPhase {
                harness: "agy",
                phase: phase.as_str(),
            });
        }
        let payload: AgyPayload = serde_json::from_str(raw)?;
        if payload.conversation_id.trim().is_empty() {
            return Err(AdapterError::MissingField("conversationId"));
        }

        let resolved_cwd = payload
            .cwd
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                payload
                    .workspace_paths
                    .iter()
                    .map(String::as_str)
                    .map(str::trim)
                    .find(|s| !s.is_empty())
            })
            .ok_or(AdapterError::MissingField("cwd"))?;

        let transcript_path = payload
            .transcript_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                dirs::home_dir()
                    .and_then(|h| fallback_transcript_path_under(&h, &payload.conversation_id))
            });

        Ok(HookEventV1 {
            harness: HarnessKind::Agy,
            phase,
            session_id: payload.conversation_id,
            cwd: resolved_cwd.into(),
            source: None,
            stop_hook_active: false,
            transcript_path,
            last_assistant_message: None,
        })
    }

    fn should_skip_start(&self, _event: &HookEventV1) -> bool {
        false
    }

    fn render_start_response(&self, ctx: Option<&str>) -> String {
        match ctx {
            Some(context) => json!({
                "injectSteps": [
                    {
                        "systemMessage": {
                            "systemMessage": context
                        }
                    }
                ]
            })
            .to_string(),
            None => "{}".to_string(),
        }
    }

    fn render_stop_response(&self) -> String {
        "{}".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use tempfile::TempDir;

    #[test]
    fn agy_parses_cwd_or_workspace_paths_fallback() {
        let adapter = AgyAdapter;
        let from_ws = adapter
            .parse_hook_stdin(
                HookPhase::Start,
                r#"{"conversationId":"conv-123","workspacePaths":["/tmp/ws-one","/tmp/ws-two"]}"#,
            )
            .expect("parse workspacePaths");
        assert_eq!(from_ws.session_id, "conv-123");
        assert_eq!(from_ws.cwd, PathBuf::from("/tmp/ws-one"));

        let from_cwd = adapter
            .parse_hook_stdin(
                HookPhase::Stop,
                r#"{"conversationId":"conv-123","cwd":"/tmp/explicit","workspacePaths":["/tmp/ws-one"],"transcriptPath":"/tmp/agy.jsonl"}"#,
            )
            .expect("parse explicit cwd");
        assert_eq!(from_cwd.cwd, PathBuf::from("/tmp/explicit"));
        assert_eq!(
            from_cwd.transcript_path,
            Some(PathBuf::from("/tmp/agy.jsonl"))
        );
    }

    #[test]
    fn agy_fallback_transcript_path_rejects_traversal_and_checks_existence() {
        let dir = TempDir::new().expect("tempdir");
        assert!(fallback_transcript_path_under(dir.path(), "../evil").is_none());
        assert!(fallback_transcript_path_under(dir.path(), "conv-missing").is_none());
        let target = dir
            .path()
            .join(".gemini/antigravity-cli/brain/conv-ok/.system_generated/logs/transcript.jsonl");
        std::fs::create_dir_all(target.parent().expect("parent")).expect("mkdir");
        std::fs::write(&target, "{}\n").expect("write");
        assert_eq!(
            fallback_transcript_path_under(dir.path(), "conv-ok"),
            Some(target)
        );
    }

    #[test]
    fn agy_renders_inject_steps_and_empty_json() {
        let adapter = AgyAdapter;
        assert_eq!(adapter.render_start_response(None), "{}");
        assert_eq!(adapter.render_stop_response(), "{}");

        let rendered = adapter.render_start_response(Some("context block"));
        let v: Value = serde_json::from_str(&rendered).expect("json");
        assert_eq!(
            v["injectSteps"][0]["systemMessage"]["systemMessage"],
            "context block"
        );
    }

    #[test]
    fn agy_sanitizes_conversation_id_and_manages_0600_marker() {
        let safe = sanitize_conversation_id("../../etc/passwd").expect("sanitize");
        assert!(!safe.contains('/'));
        assert!(!safe.contains(".."));
        assert!(sanitize_conversation_id("   ").is_err());

        let dir = TempDir::new().expect("tempdir");
        let seeded = dir.path().join("seeded");
        assert!(!agy_marker_exists(&seeded, "../evil/id").expect("exists false"));

        let marker = write_agy_marker(&seeded, "../evil/id").expect("write");
        assert!(marker.starts_with(&seeded));
        assert!(agy_marker_exists(&seeded, "../evil/id").expect("exists true"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&marker)
                .expect("meta")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
    }
}
