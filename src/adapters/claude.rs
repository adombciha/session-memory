use std::path::PathBuf;

use serde::Deserialize;
use serde_json::json;

use crate::adapters::{AdapterError, HarnessAdapter};
use crate::config::{HarnessKind, HookEventV1, HookPhase};

#[derive(Debug, Default, Clone, Copy)]
pub struct ClaudeAdapter;

#[derive(Debug, Deserialize)]
struct ClaudeStartPayload {
    cwd: String,
    session_id: String,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    transcript_path: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ClaudeStopPayload {
    cwd: String,
    session_id: String,
    #[serde(default)]
    stop_hook_active: bool,
    #[serde(default)]
    transcript_path: Option<String>,
    #[serde(default)]
    last_assistant_message: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ClaudePreCompactPayload {
    cwd: String,
    session_id: String,
    #[serde(default)]
    transcript_path: Option<String>,
    #[serde(default)]
    trigger: Option<String>,
    #[serde(default)]
    custom_instructions: Option<String>,
}

fn non_empty_path(raw: Option<String>) -> Option<PathBuf> {
    raw.map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

impl HarnessAdapter for ClaudeAdapter {
    fn kind(&self) -> HarnessKind {
        HarnessKind::Claude
    }

    fn parse_hook_stdin(&self, phase: HookPhase, raw: &str) -> Result<HookEventV1, AdapterError> {
        match phase {
            HookPhase::Start => {
                let payload: ClaudeStartPayload = serde_json::from_str(raw)?;
                if payload.cwd.trim().is_empty() {
                    return Err(AdapterError::MissingField("cwd"));
                }
                if payload.session_id.trim().is_empty() {
                    return Err(AdapterError::MissingField("session_id"));
                }
                Ok(HookEventV1 {
                    harness: HarnessKind::Claude,
                    phase,
                    session_id: payload.session_id,
                    cwd: payload.cwd.into(),
                    source: payload.source,
                    stop_hook_active: false,
                    transcript_path: non_empty_path(payload.transcript_path),
                    last_assistant_message: None,
                })
            }
            HookPhase::Stop => {
                let payload: ClaudeStopPayload = serde_json::from_str(raw)?;
                if payload.cwd.trim().is_empty() {
                    return Err(AdapterError::MissingField("cwd"));
                }
                if payload.session_id.trim().is_empty() {
                    return Err(AdapterError::MissingField("session_id"));
                }
                Ok(HookEventV1 {
                    harness: HarnessKind::Claude,
                    phase,
                    session_id: payload.session_id,
                    cwd: payload.cwd.into(),
                    source: None,
                    stop_hook_active: payload.stop_hook_active,
                    transcript_path: non_empty_path(payload.transcript_path),
                    last_assistant_message: payload.last_assistant_message,
                })
            }
            HookPhase::PreCompact => {
                let payload: ClaudePreCompactPayload = serde_json::from_str(raw)?;
                if payload.cwd.trim().is_empty() {
                    return Err(AdapterError::MissingField("cwd"));
                }
                if payload.session_id.trim().is_empty() {
                    return Err(AdapterError::MissingField("session_id"));
                }
                Ok(HookEventV1 {
                    harness: HarnessKind::Claude,
                    phase,
                    session_id: payload.session_id,
                    cwd: payload.cwd.into(),
                    source: payload.trigger,
                    stop_hook_active: false,
                    transcript_path: non_empty_path(payload.transcript_path),
                    last_assistant_message: payload
                        .custom_instructions
                        .filter(|s| !s.trim().is_empty()),
                })
            }
        }
    }

    fn should_skip_start(&self, event: &HookEventV1) -> bool {
        matches!(
            event.source.as_deref(),
            Some("resume" | "clear" | "compact")
        )
    }

    fn render_start_response(&self, ctx: Option<&str>) -> String {
        match ctx {
            Some(context) => json!({
                "hookSpecificOutput": {
                    "hookEventName": "SessionStart",
                    "additionalContext": context,
                }
            })
            .to_string(),
            None => String::new(),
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

    #[test]
    fn claude_parses_start_and_skips_resume_clear_compact() {
        let adapter = ClaudeAdapter;
        let startup = adapter
            .parse_hook_stdin(
                HookPhase::Start,
                r#"{"cwd":"/tmp/demo","session_id":"s-1","source":"startup"}"#,
            )
            .expect("parse startup");
        assert_eq!(startup.harness, HarnessKind::Claude);
        assert_eq!(startup.phase, HookPhase::Start);
        assert_eq!(startup.session_id, "s-1");
        assert!(!adapter.should_skip_start(&startup));

        for src in ["resume", "clear", "compact"] {
            let ev = adapter
                .parse_hook_stdin(
                    HookPhase::Start,
                    &format!(r#"{{"cwd":"/tmp/demo","session_id":"s-1","source":"{src}"}}"#),
                )
                .expect("parse skip");
            assert!(adapter.should_skip_start(&ev), "expected skip for {src}");
        }
    }

    #[test]
    fn claude_parses_stop_and_renders_responses() {
        let adapter = ClaudeAdapter;
        let stop = adapter
            .parse_hook_stdin(
                HookPhase::Stop,
                r#"{"cwd":"/tmp/demo","session_id":"s-1","stop_hook_active":true,"transcript_path":"/tmp/t.jsonl","last_assistant_message":"done"}"#,
            )
            .expect("parse stop");
        assert!(stop.stop_hook_active);
        assert_eq!(stop.transcript_path, Some(PathBuf::from("/tmp/t.jsonl")));
        assert_eq!(stop.last_assistant_message.as_deref(), Some("done"));
        assert_eq!(adapter.render_stop_response(), "{}");
        assert_eq!(adapter.render_start_response(None), "");

        let out = adapter.render_start_response(Some("<session-memory-context>ok"));
        let v: Value = serde_json::from_str(&out).expect("json");
        assert_eq!(v["hookSpecificOutput"]["hookEventName"], "SessionStart");
        assert_eq!(
            v["hookSpecificOutput"]["additionalContext"],
            "<session-memory-context>ok"
        );
    }
}
