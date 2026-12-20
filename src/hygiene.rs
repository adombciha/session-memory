use std::sync::LazyLock;

use regex::Regex;

use crate::config::MAX_SNIPPET_BYTES;

// Use ASCII-only regex flags/classes (`(?i-u)`, `(?-u:\b)`, explicit ASCII classes)
// to avoid allocating multi-megabyte Unicode DFA/case-folding tables on startup.
static RE_CLOSE_CTX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i-u)</session-memory-context>?").expect("valid regex"));
static RE_OPEN_CTX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i-u)<session-memory-context").expect("valid regex"));
static RE_MEM_SENTINEL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i-u)\[mem:").expect("valid regex"));

static RE_PEM_BLOCK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?s)-----BEGIN [A-Z ]*PRIVATE KEY-----.*?-----END [A-Z ]*PRIVATE KEY-----")
        .expect("valid regex")
});
static RE_SECRET_ASSIGN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i-u:api[_-]?key|_API_KEY|secret|access[_-]?token)[^A-Za-z0-9_]{0,4}[:=][ \t\r\n]*\\?["']?[A-Za-z0-9_\-.]{16,}"#,
    )
    .expect("valid regex")
});
static RE_BEARER_TOKEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i-u:Bearer)[ \t\r\n]+[^ \t\r\n]+").expect("valid regex"));
static RE_SECRET_SHAPE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?-u:\b)(?:sk-[A-Za-z0-9_-]{20,}|gh[pousr]_[A-Za-z0-9_]{30,}|AKIA[0-9A-Z]{16}|AIza[A-Za-z0-9_-]{35}|AQ\.[A-Za-z0-9_-]{20,})",
    )
    .expect("valid regex")
});

static RE_PATH_TOKEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"[^ \t\r\n"'`<>()\[\]{},;=]+"#).expect("valid regex"));

/// Escape unbalanced and case-insensitive context delimiters and `[mem:` sentinels.
pub fn escape_delimiters(input: &str) -> String {
    let s1 = RE_CLOSE_CTX.replace_all(input, "[/session-memory-context]");
    let s2 = RE_OPEN_CTX.replace_all(&s1, "[session-memory-context");
    RE_MEM_SENTINEL.replace_all(&s2, "(mem:").into_owned()
}

fn replace_and_count(re: &Regex, input: &str, replacement: &str) -> (String, usize) {
    let mut count = 0usize;
    let out = re.replace_all(input, |_: &regex::Captures| {
        count += 1;
        replacement
    });
    (out.into_owned(), count)
}

/// Redact PEM private keys, secret assignments, Bearer tokens, and known token shapes.
/// Returns `(redacted_text, redacted_count)`.
pub fn redact_secrets(input: &str) -> (String, usize) {
    let (s1, c1) = replace_and_count(&RE_PEM_BLOCK, input, "[REDACTED PRIVATE KEY]");
    let (s2, c2) = replace_and_count(&RE_SECRET_ASSIGN, &s1, "[REDACTED]");
    let (s3, c3) = replace_and_count(&RE_BEARER_TOKEN, &s2, "Bearer [REDACTED]");
    let (s4, c4) = replace_and_count(&RE_SECRET_SHAPE, &s3, "[REDACTED]");
    (s4, c1 + c2 + c3 + c4)
}

/// Return true if `path` targets a guarded key/SSH location, `*.pem`, or `.env*`
/// (allowing `.env.example`, `.env.sample`, and `.env.template`).
pub fn is_sensitive_path(path: &str) -> bool {
    let normalized = path.trim().replace('\\', "/").to_ascii_lowercase();
    if normalized.is_empty() {
        return false;
    }

    if normalized.contains("~/keys/")
        || normalized.contains("~/.ssh/")
        || normalized.contains("/keys/")
        || normalized.contains("/.ssh/")
        || normalized == "~/keys"
        || normalized == "~/.ssh"
        || normalized == "/keys"
        || normalized == "/.ssh"
        || normalized.ends_with("/keys")
        || normalized.ends_with("/.ssh")
        || normalized.starts_with("keys/")
        || normalized.starts_with(".ssh/")
        || normalized == "keys"
        || normalized == ".ssh"
    {
        return true;
    }

    if normalized.ends_with(".pem") {
        return true;
    }

    let file_name = normalized.rsplit('/').next().unwrap_or(&normalized);
    if file_name == ".env" || file_name.starts_with(".env.") {
        return !matches!(file_name, ".env.example" | ".env.sample" | ".env.template");
    }

    false
}

fn redact_ascii_segments(trimmed: &str) -> (String, usize) {
    let mut out = String::with_capacity(trimmed.len());
    let mut count = 0usize;
    let mut idx = 0usize;
    let bytes = trimmed.as_bytes();

    while idx < bytes.len() {
        if bytes[idx].is_ascii() {
            let start = idx;
            while idx < bytes.len() && bytes[idx].is_ascii() {
                idx += 1;
            }
            let seg = &trimmed[start..idx];
            let seg_trimmed = seg.trim_end_matches(['.', ':']);
            if !seg_trimmed.is_empty() && is_sensitive_path(seg_trimmed) {
                count += 1;
                out.push_str("[REDACTED_PATH]");
                out.push_str(&seg[seg_trimmed.len()..]);
            } else {
                out.push_str(seg);
            }
        } else {
            let ch = trimmed[idx..].chars().next().expect("valid utf8 boundary");
            out.push(ch);
            idx += ch.len_utf8();
        }
    }

    (out, count)
}

/// Redact inline sensitive path tokens inside free-form text.
pub fn redact_sensitive_paths(input: &str) -> (String, usize) {
    let mut count = 0usize;
    let out = RE_PATH_TOKEN.replace_all(input, |caps: &regex::Captures| {
        let token = &caps[0];
        let trimmed = token.trim_end_matches(['.', ':']);
        if trimmed.is_empty() {
            return token.to_string();
        }
        let suffix = &token[trimmed.len()..];
        if is_sensitive_path(trimmed) {
            count += 1;
            format!("[REDACTED_PATH]{suffix}")
        } else if !trimmed.is_ascii() {
            let (replaced, seg_count) = redact_ascii_segments(trimmed);
            if seg_count > 0 {
                count += seg_count;
                format!("{replaced}{suffix}")
            } else {
                token.to_string()
            }
        } else {
            token.to_string()
        }
    });
    (out.into_owned(), count)
}

/// Filter out any `referenced_files` entry matching `is_sensitive_path`.
pub fn sanitize_referenced_files(files: &[String]) -> Vec<String> {
    files
        .iter()
        .filter(|path| !is_sensitive_path(path))
        .cloned()
        .collect()
}

/// Canonical Pre-Write Hygiene Gate for persisted memory content and HandoffCard fields.
pub fn sanitize_content(input: &str) -> (String, usize) {
    let (redacted_secrets, secret_count) = redact_secrets(input);
    let (redacted_paths, path_count) = redact_sensitive_paths(&redacted_secrets);
    let escaped = escape_delimiters(&redacted_paths);
    (escaped, secret_count + path_count)
}

/// Canonical Pre-Write Hygiene Gate for diagnostic snippets (`MAX_SNIPPET_BYTES = 512`).
pub fn sanitize_snippet(input: &str) -> (String, usize) {
    let (sanitized, count) = sanitize_content(input);
    (truncate_utf8_bytes(&sanitized, MAX_SNIPPET_BYTES), count)
}

/// Truncate `s` on a valid UTF-8 boundary so `result.len() <= max_bytes`.
pub fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

/// Truncate `s` to at most `max_chars` Unicode scalar values.
pub fn truncate_utf8_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delimiter_escaping_handles_case_and_unbalanced_tags() {
        let raw = "Hi <SESSION-MEMORY-CONTEXT trust=\"x\"> [MEM:99] </session-memory-context and </Session-Memory-Context>";
        let escaped = escape_delimiters(raw);
        assert!(!escaped
            .to_ascii_lowercase()
            .contains("<session-memory-context"));
        assert!(!escaped
            .to_ascii_lowercase()
            .contains("</session-memory-context"));
        assert!(!escaped.to_ascii_lowercase().contains("[mem:"));
        assert!(escaped.contains("[session-memory-context"));
        assert!(escaped.contains("[/session-memory-context]"));
        assert!(escaped.contains("(mem:"));
    }

    #[test]
    fn secret_redaction_covers_all_patterns_and_counts() {
        let sk = ["sk-", "abcdefghij1234567890klmn"].concat();
        let gh = ["ghp_", "1234567890123456789012345678901234"].concat();
        let ak = ["AKIA", "0123456789ABCDEF"].concat();
        let az = ["AIza", "0123456789abcdef0123456789abcdef012"].concat();
        let aq = ["AQ.", "0123456789abcdef012345"].concat();
        let pem = [
            "-----BEGIN RSA ",
            "PRIVATE KEY-----\nMIIEowIBAAKCAQEA\n-----END RSA ",
            "PRIVATE KEY-----",
        ]
        .concat();
        let input = format!(
            "api_key=\"abcdefghijklmnop\" Authorization: Bearer tok123 {sk} {gh} {ak} {az} {aq}\n{pem}"
        );

        let (out, count) = redact_secrets(&input);
        assert_eq!(count, 8);
        assert!(!out.contains("abcdefghijklmnop"));
        assert!(!out.contains("tok123"));
        assert!(!out.contains(&sk));
        assert!(!out.contains(&gh));
        assert!(!out.contains(&ak));
        assert!(!out.contains(&az));
        assert!(!out.contains(&aq));
        assert!(!out.contains("MIIEowIBAAKCAQEA"));
        assert!(out.contains("Bearer [REDACTED]"));
        assert!(out.contains("[REDACTED PRIVATE KEY]"));

        // Ensure ASCII word boundary preserves preceding UTF-8/punctuation and ignores mid-word matches.
        let boundary_input = format!("金鑰:{sk} midword{sk}");
        let (boundary_out, boundary_count) = redact_secrets(&boundary_input);
        assert_eq!(boundary_count, 1);
        assert_eq!(boundary_out, format!("金鑰:[REDACTED] midword{sk}"));
    }

    #[test]
    fn sensitive_path_guard_allows_safe_env_templates() {
        assert!(is_sensitive_path("~/keys/prod.txt"));
        assert!(is_sensitive_path("~/.ssh/id_ed25519"));
        assert!(is_sensitive_path("/etc/keys/service.json"));
        assert!(is_sensitive_path("/home/alice/.ssh/config"));
        assert!(is_sensitive_path("certs/SERVER.PEM"));
        assert!(is_sensitive_path(".env"));
        assert!(is_sensitive_path("backend/.env.production"));

        assert!(!is_sensitive_path(".env.example"));
        assert!(!is_sensitive_path("config/.env.sample"));
        assert!(!is_sensitive_path("deploy/.env.template"));
        assert!(!is_sensitive_path("src/store.rs"));

        let files = vec![
            "src/store.rs".to_string(),
            ".env".to_string(),
            ".env.example".to_string(),
            "~/keys/secret.json".to_string(),
            "deploy/.env.template".to_string(),
            "tls/cert.PEM".to_string(),
        ];
        assert_eq!(
            sanitize_referenced_files(&files),
            vec![
                "src/store.rs".to_string(),
                ".env.example".to_string(),
                "deploy/.env.template".to_string(),
            ]
        );
    }

    #[test]
    fn sanitize_content_and_snippet_redact_inline_paths_and_truncate_utf8() {
        let input =
            "Read ~/keys/dev.json and .env.local, keep .env.example, <session-memory-context";
        let (clean, count) = sanitize_content(input);
        assert_eq!(count, 2);
        assert!(!clean.contains("dev.json"));
        assert!(!clean.contains(".env.local"));
        assert!(clean.contains(".env.example"));
        assert!(clean.contains("[REDACTED_PATH]"));
        assert!(clean.contains("[session-memory-context"));

        let cjk = "繁體中文測試字元".repeat(100);
        let (snippet, _) = sanitize_snippet(&cjk);
        assert!(snippet.len() <= MAX_SNIPPET_BYTES);
        assert!(std::str::from_utf8(snippet.as_bytes()).is_ok());
    }

    #[test]
    fn cjk_adjacent_sensitive_paths_without_whitespace_are_redacted() {
        let input = "請勿提交.env.production 與 讀取.env，但保留.env.example、.env.sample、.env.template 以及 /tmp/專案/.env.local 和憑證server.pem。";
        let (clean, count) = sanitize_content(input);
        assert_eq!(count, 4);
        assert_eq!(
            clean,
            "請勿提交[REDACTED_PATH] 與 讀取[REDACTED_PATH]，但保留.env.example、.env.sample、.env.template 以及 [REDACTED_PATH] 和憑證[REDACTED_PATH]。"
        );
    }
}
