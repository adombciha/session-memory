use serde::Deserialize;
use serde_json::json;

use crate::adapters::{AdapterError, HarnessAdapter};
use crate::config::{HarnessKind, HookEventV1, HookPhase};

#[derive(Debug, Default, Clone, Copy)]
pub struct CodexAdapter;

#[derive(Debug, Deserialize)]
struct CodexStartPayload {
    cwd: String,
    session_id: String,
    #[serde(default)]
    source: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CodexStopPayload {
    cwd: String,
    session_id: String,
}

impl HarnessAdapter for CodexAdapter {
    fn kind(&self) -> HarnessKind {
        HarnessKind::Codex
    }

    fn parse_hook_stdin(&self, phase: HookPhase, raw: &str) -> Result<HookEventV1, AdapterError> {
        match phase {
            HookPhase::Start => {
                let payload: CodexStartPayload = serde_json::from_str(raw)?;
                if payload.cwd.trim().is_empty() {
                    return Err(AdapterError::MissingField("cwd"));
                }
                if payload.session_id.trim().is_empty() {
                    return Err(AdapterError::MissingField("session_id"));
                }
                Ok(HookEventV1 {
                    harness: HarnessKind::Codex,
                    phase,
                    session_id: payload.session_id,
                    cwd: payload.cwd.into(),
                    source: payload.source,
                    stop_hook_active: false,
                })
            }
            HookPhase::Stop => {
                let payload: CodexStopPayload = serde_json::from_str(raw)?;
                if payload.cwd.trim().is_empty() {
                    return Err(AdapterError::MissingField("cwd"));
                }
                if payload.session_id.trim().is_empty() {
                    return Err(AdapterError::MissingField("session_id"));
                }
                Ok(HookEventV1 {
                    harness: HarnessKind::Codex,
                    phase,
                    session_id: payload.session_id,
                    cwd: payload.cwd.into(),
                    source: None,
                    stop_hook_active: false,
                })
            }
        }
    }

    fn should_skip_start(&self, event: &HookEventV1) -> bool {
        event.source.as_deref() == Some("resume")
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
    fn codex_parses_start_stop_and_skips_resume_only() {
        let adapter = CodexAdapter;
        let startup = adapter
            .parse_hook_stdin(
                HookPhase::Start,
                r#"{"cwd":"/tmp/demo","session_id":"cx-1","source":"startup"}"#,
            )
            .expect("parse startup");
        assert!(!adapter.should_skip_start(&startup));

        let resume = adapter
            .parse_hook_stdin(
                HookPhase::Start,
                r#"{"cwd":"/tmp/demo","session_id":"cx-1","source":"resume"}"#,
            )
            .expect("parse resume");
        assert!(adapter.should_skip_start(&resume));

        let stop = adapter
            .parse_hook_stdin(
                HookPhase::Stop,
                r#"{"cwd":"/tmp/demo","session_id":"cx-1"}"#,
            )
            .expect("parse stop");
        assert_eq!(stop.phase, HookPhase::Stop);
        assert_eq!(adapter.render_stop_response(), "{}");
        assert_eq!(adapter.render_start_response(None), "");

        let out = adapter.render_start_response(Some("ctx"));
        let v: Value = serde_json::from_str(&out).expect("json");
        assert_eq!(v["hookSpecificOutput"]["hookEventName"], "SessionStart");
        assert_eq!(v["hookSpecificOutput"]["additionalContext"], "ctx");
    }
}
