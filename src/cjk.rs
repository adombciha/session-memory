use std::collections::HashSet;

/// Upper bound on distinct 2-character CJK bigrams emitted per search query.
pub const MAX_QUERY_CJK_BIGRAMS: usize = 64;

/// Return true if `ch` is a CJK Unified Ideograph, Extension A, or Compatibility Ideograph.
pub fn is_cjk_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{4E00}'..='\u{9FFF}' | '\u{3400}'..='\u{4DBF}' | '\u{F900}'..='\u{FAFF}'
    )
}

/// Scan contiguous CJK runs of length `>= 2` and emit deduplicated overlapping 2-char bigrams
/// in encounter order, joined by spaces.
pub fn extract_cjk_bigrams(text: &str) -> String {
    let mut bigrams = Vec::new();
    let mut seen = HashSet::new();
    push_cjk_bigrams_from(text, usize::MAX, &mut seen, &mut bigrams);
    bigrams.join(" ")
}

/// Extract up to `max_bigrams` deduplicated 2-character CJK bigrams across query tokens.
pub fn extract_query_cjk_bigrams(tokens: &[String], max_bigrams: usize) -> Vec<String> {
    if max_bigrams == 0 {
        return Vec::new();
    }
    let mut bigrams = Vec::new();
    let mut seen = HashSet::new();
    for tok in tokens {
        if bigrams.len() >= max_bigrams {
            break;
        }
        push_cjk_bigrams_from(tok, max_bigrams, &mut seen, &mut bigrams);
    }
    bigrams
}

fn push_cjk_bigrams_from(
    text: &str,
    max_bigrams: usize,
    seen: &mut HashSet<String>,
    out: &mut Vec<String>,
) {
    let mut prev: Option<char> = None;
    for ch in text.chars() {
        if is_cjk_char(ch) {
            if let Some(p) = prev {
                let mut bi = String::with_capacity(p.len_utf8() + ch.len_utf8());
                bi.push(p);
                bi.push(ch);
                if seen.insert(bi.clone()) {
                    out.push(bi);
                    if out.len() >= max_bigrams {
                        return;
                    }
                }
            }
            prev = Some(ch);
        } else {
            prev = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cjk_char_ranges_and_bigrams_deduplicate_in_order() {
        assert!(is_cjk_char('快'));
        assert!(is_cjk_char('\u{3400}'));
        assert!(is_cjk_char('\u{F900}'));
        assert!(!is_cjk_char('A'));
        assert!(!is_cjk_char('。'));

        assert_eq!(extract_cjk_bigrams(""), "");
        assert_eq!(extract_cjk_bigrams("書"), "");
        assert_eq!(extract_cjk_bigrams("快取"), "快取");
        assert_eq!(
            extract_cjk_bigrams("快取設定快取更新 a1 test"),
            "快取 取設 設定 定快 取更 更新"
        );
        assert_eq!(extract_cjk_bigrams("a快b取c"), "");
    }

    #[test]
    fn query_cjk_bigrams_respects_cap_and_mixed_tokens() {
        let tokens = vec![
            "-q".to_string(),
            "書".to_string(),
            "快取設定".to_string(),
            "快取".to_string(),
        ];
        assert_eq!(
            extract_query_cjk_bigrams(&tokens, MAX_QUERY_CJK_BIGRAMS),
            vec!["快取".to_string(), "取設".to_string(), "設定".to_string()]
        );
        assert_eq!(
            extract_query_cjk_bigrams(&tokens, 2),
            vec!["快取".to_string(), "取設".to_string()]
        );
        assert!(extract_query_cjk_bigrams(&tokens, 0).is_empty());
    }
}
