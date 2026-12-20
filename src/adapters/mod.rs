pub mod agy;
pub mod claude;
pub mod codex;

use thiserror::Error;

use crate::config::{HarnessKind, HookEventV1, HookPhase};

use agy::AgyAdapter;
use claude::ClaudeAdapter;
use codex::CodexAdapter;

#[derive(Debug, Error)]
pub enum AdapterError {
    #[error("hook stdin JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("missing required hook payload field: {0}")]
    MissingField(&'static str),
    #[error("invalid hook payload field `{field}`: {reason}")]
    InvalidField { field: &'static str, reason: String },
    #[error("marker I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("unsupported hook phase `{phase}` for harness `{harness}`")]
    UnsupportedPhase {
        harness: &'static str,
        phase: &'static str,
    },
}

/// Unified interface across Claude Code, Codex CLI, and Antigravity CLI (`agy`).
pub trait HarnessAdapter: Send + Sync {
    fn kind(&self) -> HarnessKind;
    fn parse_hook_stdin(&self, phase: HookPhase, raw: &str) -> Result<HookEventV1, AdapterError>;
    fn should_skip_start(&self, event: &HookEventV1) -> bool;
    fn render_start_response(&self, ctx: Option<&str>) -> String;
    fn render_stop_response(&self) -> String;
    fn render_precompact_response(&self) -> String {
        "{}".to_string()
    }
}

/// Return the concrete adapter implementation for the requested harness.
pub fn adapter_for(kind: HarnessKind) -> Box<dyn HarnessAdapter> {
    match kind {
        HarnessKind::Claude => Box::new(ClaudeAdapter),
        HarnessKind::Codex => Box::new(CodexAdapter),
        HarnessKind::Agy => Box::new(AgyAdapter),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adapter_for_returns_matching_kind() {
        for kind in [HarnessKind::Claude, HarnessKind::Codex, HarnessKind::Agy] {
            let adapter = adapter_for(kind);
            assert_eq!(adapter.kind(), kind);
        }
    }
}
