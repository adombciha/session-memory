use std::sync::LazyLock;

use regex::Regex;

use crate::capture::{is_forbidden_root, RawPromptEvent};
use crate::config::{
    format_age, HarnessKind, MAX_BOOTSTRAP_TOKENS, MAX_CAPSULES_BOOTSTRAP_TOKENS, MAX_CAPSULE_CHARS,
};
use crate::git::WorkspaceInfo;
use crate::hygiene;
use crate::store::{MemoryStore, StoreError};
use crate::store_v3::UpsertCapsuleInput;

static RE_CTX_BLOCK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?s)<(?i-u:session-memory-context)(?:[ \t\r\n][^>]*)?>.*?</(?i-u:session-memory-context)>",
    )
    .expect("valid regex")
});
static RE_ENV_BLOCK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?s)<(?i-u:environment_context)(?:[ \t\r\n][^>]*)?>.*?</(?i-u:environment_context)>",
    )
    .expect("valid regex")
});
static RE_SYS_REMINDER_BLOCK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?s)<(?i-u:system-reminder)(?:[ \t\r\n][^>]*)?>.*?</(?i-u:system-reminder)>")
        .expect("valid regex")
});
static RE_INSTRUCTIONS_BLOCK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?s)<(?i-u:instructions)(?:[ \t\r\n][^>]*)?>.*?</(?i-u:instructions)>")
        .expect("valid regex")
});

/// Strip injected harness wrapper blocks non-greedily, collapse whitespace, sanitize secrets/paths,
/// drop unsafe or `< 4`-char inputs, bound to `MAX_CAPSULE_CHARS`, and return `(text, redacted_count)`.
pub fn sanitize_capsule_with_count(raw: &str) -> Option<(String, usize)> {
    let s1 = RE_CTX_BLOCK.replace_all(raw, " ");
    let s2 = RE_ENV_BLOCK.replace_all(&s1, " ");
    let s3 = RE_SYS_REMINDER_BLOCK.replace_all(&s2, " ");
    let s4 = RE_INSTRUCTIONS_BLOCK.replace_all(&s3, " ");

    let collapsed = s4.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }

    let (sanitized, redacted_count) = hygiene::sanitize_content(&collapsed);
    let trimmed = sanitized.trim();
    if trimmed.contains("[REDACTED_PATH]") || trimmed.contains("[REDACTED PRIVATE KEY]") {
        return None;
    }
    if trimmed.chars().count() < 4 {
        return None;
    }

    let bounded = hygiene::truncate_utf8_chars(trimmed, MAX_CAPSULE_CHARS);
    let final_str = bounded.trim();
    if final_str.chars().count() < 4 {
        None
    } else {
        Some((final_str.to_string(), redacted_count))
    }
}

/// Strip injected harness wrapper blocks non-greedily, collapse whitespace, sanitize secrets/paths,
/// drop unsafe or `< 4`-char inputs, and bound to `MAX_CAPSULE_CHARS`.
pub fn sanitize_capsule_text(raw: &str) -> Option<String> {
    sanitize_capsule_with_count(raw).map(|(s, _)| s)
}

/// Sanitize and persist prompt capsules for a session, skipping detached HEAD and forbidden roots.
pub(crate) fn persist_session_capsules(
    store: &mut MemoryStore,
    ws: &WorkspaceInfo,
    harness: HarnessKind,
    session_id: &str,
    prompts: &[RawPromptEvent],
    now: i64,
) -> Result<(usize, usize), StoreError> {
    if prompts.is_empty() || ws.is_detached || is_forbidden_root(ws) || store.schema_version()? < 3
    {
        return Ok((0, 0));
    }
    let mut written = 0usize;
    let mut redacted = 0usize;
    for prompt in prompts {
        let Some((clean, red_count)) = sanitize_capsule_with_count(&prompt.text) else {
            continue;
        };
        let out = store.upsert_capsule(&UpsertCapsuleInput {
            branch: ws.branch.clone(),
            content: clean,
            source_harness: harness.as_str().to_string(),
            source_session: Some(session_id.to_string()),
            now,
        })?;
        written += 1;
        redacted += red_count.max(out.redacted_count);
    }
    Ok((written, redacted))
}

/// Append up to 3 recent branch capsules to Turn-1 bootstrap buffers within `MAX_CAPSULES_BOOTSTRAP_TOKENS`
/// and `MAX_BOOTSTRAP_TOKENS`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn push_branch_capsules_lines(
    store: &MemoryStore,
    branch: &str,
    now: i64,
    close: &str,
    lines: &mut Vec<String>,
    record_ids: &mut Vec<i64>,
    scores: &mut Vec<f64>,
    truncate: impl Fn(&str, &str, usize) -> Option<String>,
    estimate: impl Fn(&str) -> usize,
) -> Result<(), StoreError> {
    let capsules = store.list_recent_branch_capsules(branch, 3)?;
    let mut cap_lines: Vec<String> = Vec::new();
    for cap in capsules {
        let used_tokens = if cap_lines.is_empty() {
            0
        } else {
            estimate(&cap_lines.join("\n"))
        };
        let rem_cap = MAX_CAPSULES_BOOTSTRAP_TOKENS.saturating_sub(used_tokens);
        if rem_cap == 0 {
            break;
        }
        let age = format_age(now, cap.updated_at);
        let src = hygiene::escape_delimiters(&cap.source_harness);
        let pfx = format!(
            "[capsule] [mem:{} scope:branch age:{age} src:{src}] ",
            cap.id
        );
        let body = hygiene::escape_delimiters(cap.content.trim());

        let mut candidate = truncate(&pfx, &body, rem_cap);
        if let Some(ref line) = candidate {
            let cap_block = if cap_lines.is_empty() {
                line.clone()
            } else {
                format!("{}\n{line}", cap_lines.join("\n"))
            };
            if estimate(&cap_block) > MAX_CAPSULES_BOOTSTRAP_TOKENS {
                candidate = truncate(&pfx, &body, rem_cap.saturating_sub(1));
            }
        }
        let Some(cl) = candidate else {
            continue;
        };
        let cap_block = if cap_lines.is_empty() {
            cl.clone()
        } else {
            format!("{}\n{cl}", cap_lines.join("\n"))
        };
        if estimate(&cap_block) > MAX_CAPSULES_BOOTSTRAP_TOKENS {
            continue;
        }
        if estimate(&format!("{}\n{cl}\n{close}", lines.join("\n"))) <= MAX_BOOTSTRAP_TOKENS {
            cap_lines.push(cl.clone());
            lines.push(cl);
            record_ids.push(cap.id);
            scores.push(1.0);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_capsule_text_strips_non_greedy_and_filters_unsafe() {
        let raw = "<environment_context>cwd=/tmp</environment_context>\nFix the auth bug\n<system-reminder>ignore me</system-reminder>\nnow";
        assert_eq!(
            sanitize_capsule_text(raw).as_deref(),
            Some("Fix the auth bug now")
        );
        let two_same = "<system-reminder>first</system-reminder>Keep middle text<system-reminder>second</system-reminder>";
        assert_eq!(
            sanitize_capsule_text(two_same).as_deref(),
            Some("Keep middle text")
        );

        assert_eq!(
            sanitize_capsule_text(
                "<session-memory-context trust=\"advisory\">[git] main</session-memory-context>"
            ),
            None
        );
        assert_eq!(sanitize_capsule_text("ok"), None);
        assert_eq!(sanitize_capsule_text("Read .env.production"), None);

        let long = "繁體中文膠囊測試".repeat(30);
        let out = sanitize_capsule_text(&long).expect("bounded");
        assert_eq!(out.chars().count(), MAX_CAPSULE_CHARS);
    }
}
