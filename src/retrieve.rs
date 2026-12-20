pub use crate::config::format_age;
use crate::config::{
    HandoffCard, MemoryKind, MemoryRecord, MAX_BOOTSTRAP_TOKENS, MAX_HANDOFF_BOOTSTRAP_TOKENS,
};
use crate::git::{self, WitnessStatus, WorkspaceInfo};
use crate::hygiene;
pub use crate::retrieve_search::search_memories;
use crate::store::{MemoryStore, StoreError};

/// Unverified file witness metadata attached to a retrieved `gotcha` record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WitnessTag {
    pub record_id: i64,
    pub status: WitnessStatus,
    pub tag: &'static str,
}

/// Output of Tier-1 Turn-1 Bootstrap rendering.
#[derive(Debug, Clone, PartialEq)]
pub struct BootstrapResult {
    pub text: String,
    pub record_ids: Vec<i64>,
    pub scores: Vec<f64>,
    pub est_tokens: usize,
    pub witness_tags: Vec<WitnessTag>,
}

/// Input parameters for Tier-2 search & ranking.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchParams {
    pub query: String,
    pub synonyms: Vec<String>,
    pub paths: Vec<String>,
    pub error_tokens: Vec<String>,
    pub branch: Option<String>,
    pub include_cold: bool,
    pub limit: usize,
}

impl Default for SearchParams {
    fn default() -> Self {
        Self {
            query: String::new(),
            synonyms: Vec::new(),
            paths: Vec::new(),
            error_tokens: Vec::new(),
            branch: None,
            include_cold: false,
            limit: 5,
        }
    }
}

/// Single ranked search hit with full score decomposition for CLI `--explain` and MCP.
#[derive(Debug, Clone, PartialEq)]
pub struct SearchHit {
    pub record: MemoryRecord,
    pub base: f64,
    pub scope_boost: f64,
    pub recency_decay: f64,
    pub witness_penalty: f64,
    pub score: f64,
    pub witness: WitnessStatus,
    pub rendered_line: String,
}

/// Output of Tier-2 search & ranking.
#[derive(Debug, Clone, PartialEq)]
pub struct SearchResult {
    pub hits: Vec<SearchHit>,
    pub rendered_text: String,
    pub record_ids: Vec<i64>,
    pub scores: Vec<f64>,
    pub est_tokens: usize,
}

/// CJK-aware token estimator: `ceil(ascii / 4 + non_ascii * 1.5)` via integer arithmetic.
pub fn estimate_tokens(s: &str) -> usize {
    let (mut ascii, mut non_ascii) = (0usize, 0usize);
    for ch in s.chars() {
        if ch.is_ascii() {
            ascii += 1;
        } else {
            non_ascii += 1;
        }
    }
    ascii.div_ceil(4) + (non_ascii * 3).div_ceil(2)
}

/// Render `HandoffCard` JSON as `Goal: <goal> | Next: <next_steps>`, or fallback to escaped raw content.
pub fn render_handoff_summary(raw_content: &str) -> String {
    match serde_json::from_str::<HandoffCard>(raw_content) {
        Ok(card) => {
            let goal = hygiene::escape_delimiters(card.goal.trim());
            let next: Vec<String> = card
                .next_steps
                .iter()
                .map(|s| hygiene::escape_delimiters(s.trim()))
                .filter(|s| !s.is_empty())
                .collect();
            if next.is_empty() {
                format!("Goal: {goal}")
            } else {
                format!("Goal: {goal} | Next: {}", next.join("; "))
            }
        }
        Err(_) => hygiene::escape_delimiters(raw_content.trim()),
    }
}

pub(crate) fn truncate_to_token_budget(
    prefix: &str,
    body: &str,
    max_tokens: usize,
) -> Option<String> {
    let full = format!("{prefix}{body}");
    if estimate_tokens(&full) <= max_tokens {
        return Some(full);
    }
    if estimate_tokens(prefix) > max_tokens {
        return None;
    }
    let mut bounds: Vec<usize> = body.char_indices().map(|(i, _)| i).collect();
    bounds.push(body.len());
    let (mut lo, mut hi, mut best) = (0usize, bounds.len() - 1, 0usize);
    while lo <= hi {
        let mid = lo + (hi - lo) / 2;
        let ell = if bounds[mid] > 0 && bounds[mid] < body.len() {
            "..."
        } else {
            ""
        };
        let cand = format!("{prefix}{}{ell}", &body[..bounds[mid]]);
        if estimate_tokens(&cand) <= max_tokens {
            best = mid;
            lo = mid + 1;
        } else if mid == 0 {
            break;
        } else {
            hi = mid - 1;
        }
    }
    if best == 0 {
        let cand = format!("{prefix}...");
        return Some(if estimate_tokens(&cand) <= max_tokens {
            cand
        } else {
            prefix.trim_end().into()
        });
    }
    let ell = if bounds[best] < body.len() { "..." } else { "" };
    Some(format!("{prefix}{}{ell}", &body[..bounds[best]]))
}

fn format_git_line(br: &str, hd: &str, dirty: usize, paths: &[String], subj: &[String]) -> String {
    let mut line = if paths.is_empty() {
        format!("[git] branch={br} head={hd} dirty={dirty}")
    } else {
        format!(
            "[git] branch={br} head={hd} dirty={dirty} ({})",
            paths.join(", ")
        )
    };
    if !subj.is_empty() {
        line.push_str(" | recent: ");
        line.push_str(&subj.join("; "));
    }
    line
}

fn build_bounded_git_line(open: &str, close: &str, ws: &WorkspaceInfo) -> String {
    let br = hygiene::escape_delimiters(&ws.branch);
    let hd = hygiene::escape_delimiters(ws.head_sha.as_deref().unwrap_or("none"));
    let paths: Vec<String> = ws
        .dirty_paths
        .iter()
        .map(|p| hygiene::escape_delimiters(p))
        .collect();
    let subj: Vec<String> = ws
        .recent_subjects
        .iter()
        .take(3)
        .map(|s| hygiene::escape_delimiters(s))
        .collect();
    let rem = MAX_BOOTSTRAP_TOKENS.saturating_sub(estimate_tokens(&format!("{open}\n\n{close}")));

    for count in (0..=subj.len()).rev() {
        let line = format_git_line(&br, &hd, ws.dirty_count, &paths, &subj[..count]);
        if estimate_tokens(&format!("{open}\n{line}\n{close}")) <= MAX_BOOTSTRAP_TOKENS {
            return line;
        }
        if count == 1 {
            let rp = format!(
                "{} | recent: ",
                format_git_line(&br, &hd, ws.dirty_count, &paths, &[])
            );
            if let Some(t) = truncate_to_token_budget(&rp, &subj[0], rem) {
                if estimate_tokens(&format!("{open}\n{t}\n{close}")) <= MAX_BOOTSTRAP_TOKENS {
                    return t;
                }
            }
        }
    }
    let bare = format_git_line(&br, &hd, ws.dirty_count, &[], &[]);
    if estimate_tokens(&format!("{open}\n{bare}\n{close}")) <= MAX_BOOTSTRAP_TOKENS {
        return bare;
    }
    truncate_to_token_budget("[git] ", bare.trim_start_matches("[git] "), rem)
        .unwrap_or_else(|| format!("[git] head={hd} dirty={}", ws.dirty_count))
}

/// Render Tier-1 Turn-1 Bootstrap advisory context (`<= 500` tokens).
pub fn render_bootstrap(
    store: &MemoryStore,
    ws: &WorkspaceInfo,
    now: i64,
) -> Result<BootstrapResult, StoreError> {
    let eb = hygiene::escape_delimiters(&ws.branch);
    let open = format!(
        "<session-memory-context trust=\"advisory_only\" workspace=\"{}\" branch=\"{eb}\">\nAdvisory historical context. Live repository files and current user instructions override this block.",
        ws.workspace_id
    );
    let close = "</session-memory-context>";
    let mut lines = vec![open.clone(), build_bounded_git_line(&open, close, ws)];
    let (mut record_ids, mut scores, mut witness_tags) = (Vec::new(), Vec::new(), Vec::new());

    if !ws.is_detached {
        let handoff = store.get_active_handoff(&ws.branch)?;
        if let Some(h) = &handoff {
            let age = format_age(now, h.updated_at);
            let src = hygiene::escape_delimiters(&h.source_harness);
            let pfx = format!("[handoff] [mem:{} scope:branch age:{age} src:{src}] ", h.id);
            let sum = render_handoff_summary(&h.content);
            if let Some(hl) = truncate_to_token_budget(&pfx, &sum, MAX_HANDOFF_BOOTSTRAP_TOKENS) {
                let cand = format!("{}\n{hl}\n{close}", lines.join("\n"));
                if estimate_tokens(&cand) <= MAX_BOOTSTRAP_TOKENS {
                    lines.push(hl);
                    record_ids.push(h.id);
                    scores.push(1.0);
                }
            }
        }
        let (mut l, mut ids, mut sc) = (lines, record_ids, scores);
        crate::capture::push_branch_activity_line(
            store,
            &ws.branch,
            handoff.as_ref(),
            now,
            close,
            &mut l,
            &mut ids,
            &mut sc,
            truncate_to_token_budget,
            estimate_tokens,
        )?;
        (lines, record_ids, scores) = (l, ids, sc);
    }

    let mut repo_added = 0usize;
    for rec in store.list_active_repo_durable()? {
        if repo_added >= 5 {
            break;
        }
        let witness = witness_for(&rec, ws);
        let raw = hygiene::escape_delimiters(rec.content.trim());
        let body = witness.tag().map_or(raw.clone(), |t| format!("{t} {raw}"));
        let age = format_age(now, rec.updated_at);
        let src = hygiene::escape_delimiters(&rec.source_harness);
        let line = format!(
            "[repo] [mem:{} scope:repo age:{age} src:{src}] {body}",
            rec.id
        );
        let cand = format!("{}\n{line}\n{close}", lines.join("\n"));
        if estimate_tokens(&cand) <= MAX_BOOTSTRAP_TOKENS {
            lines.push(line);
            record_ids.push(rec.id);
            scores.push(1.0);
            if let Some(tag) = witness.tag() {
                witness_tags.push(WitnessTag {
                    record_id: rec.id,
                    status: witness,
                    tag,
                });
            }
            repo_added += 1;
        }
    }

    if !ws.is_detached {
        let (mut l, mut ids, mut sc) = (lines, record_ids, scores);
        crate::capture_capsules::push_branch_capsules_lines(
            store,
            &ws.branch,
            now,
            close,
            &mut l,
            &mut ids,
            &mut sc,
            truncate_to_token_budget,
            estimate_tokens,
        )?;
        (lines, record_ids, scores) = (l, ids, sc);
    }

    lines.push(close.into());
    let text = lines.join("\n");
    let est_tokens = estimate_tokens(&text);
    Ok(BootstrapResult {
        text,
        record_ids,
        scores,
        est_tokens,
        witness_tags,
    })
}

pub(crate) fn witness_for(rec: &MemoryRecord, ws: &WorkspaceInfo) -> WitnessStatus {
    if rec.kind == MemoryKind::Gotcha {
        git::check_file_witness(
            &ws.canon_cwd,
            rec.anchor_commit.as_deref(),
            &rec.referenced_files,
        )
    } else {
        WitnessStatus::Verified
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{MemoryOrigin, MemoryScope, MAX_SEARCH_TOKENS};
    use crate::store::{OpenMode, ReplaceHandoffInput, UpsertMemoryInput};
    use std::{fs, path::Path, process::Command};
    use tempfile::TempDir;

    fn git_ok(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("git");
        assert!(out.status.success());
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }
    fn init_repo(dir: &Path) -> String {
        git_ok(dir, &["init", "-b", "main"]);
        git_ok(dir, &["config", "user.name", "Test"]);
        git_ok(dir, &["config", "user.email", "test@example.invalid"]);
        fs::write(dir.join("src_a.rs"), "fn a() {}\n").expect("w");
        git_ok(dir, &["add", "."]);
        git_ok(dir, &["commit", "-m", "init"]);
        git_ok(dir, &["rev-parse", "HEAD"])
    }
    fn setup() -> (TempDir, TempDir, String, WorkspaceInfo, MemoryStore) {
        let (d, r) = (TempDir::new().expect("d"), TempDir::new().expect("r"));
        let c1 = init_repo(r.path());
        let ws = git::resolve_workspace(r.path(), true);
        let st = MemoryStore::open(d.path(), &ws.workspace_id, OpenMode::Write)
            .expect("st")
            .0;
        (d, r, c1, ws, st)
    }
    fn pin(
        st: &mut MemoryStore,
        k: MemoryKind,
        c: &str,
        anc: Option<(&str, &str)>,
        p: bool,
        now: i64,
    ) -> i64 {
        let (a, f) = anc.map_or((None, vec![]), |(a, f)| (Some(a.into()), vec![f.into()]));
        st.upsert_memory(&UpsertMemoryInput {
            scope: MemoryScope::RepoDurable,
            kind: k,
            branch: String::new(),
            content: c.into(),
            origin: MemoryOrigin::CliNote,
            source_harness: "cli".into(),
            source_session: None,
            anchor_commit: a,
            referenced_files: f,
            pinned: p,
            now,
        })
        .expect("pin")
        .id
    }
    fn ho(st: &mut MemoryStore, br: &str, g: &str, next: &[&str], anc: &str, now: i64) -> i64 {
        let card = HandoffCard {
            goal: g.into(),
            completed: vec![],
            blockers: vec![],
            next_steps: next.iter().map(|s| (*s).into()).collect(),
        };
        st.replace_handoff(&ReplaceHandoffInput {
            branch: br.into(),
            card,
            source_harness: "claude".into(),
            source_session: None,
            anchor_commit: Some(anc.into()),
            referenced_files: vec![],
            now,
        })
        .expect("ho")
        .id
    }
    fn q(s: &str) -> SearchParams {
        SearchParams {
            query: s.into(),
            ..Default::default()
        }
    }

    #[test]
    fn estimate_tokens_and_handoff_summary_work() {
        assert_eq!(estimate_tokens(""), 0);
        assert_eq!(estimate_tokens("abcd"), 1);
        assert_eq!(estimate_tokens("abcde"), 2);
        assert_eq!(estimate_tokens("快取"), 3);
        assert_eq!(estimate_tokens("測試abcd"), 4);
        let j = r#"{"goal":"Fix <session-memory-context","completed":[],"blockers":[],"next_steps":["Run","[mem:9] Log"]}"#;
        assert_eq!(
            render_handoff_summary(j),
            "Goal: Fix [session-memory-context | Next: Run; (mem:9] Log"
        );
        assert_eq!(render_handoff_summary(r#"{"goal":"Ship"}"#), "Goal: Ship");
        assert_eq!(
            render_handoff_summary("Raw </session-memory-context>"),
            "Raw [/session-memory-context]"
        );
    }

    #[test]
    fn tier1_bootstrap_enforces_budget_escaping_handoff_and_witness() {
        let (_d, r, c1, ws, mut st) = setup();
        let now = 1_700_000_000i64;
        let long = "繁體中文步驟說明 ".repeat(40);
        ho(
            &mut st,
            &ws.branch,
            "Goal [mem:77]",
            &[&long],
            &c1,
            now - 3_600,
        );
        fs::write(r.path().join("src_a.rs"), "fn a() { /* changed */ }\n").expect("w");
        git_ok(r.path(), &["add", "src_a.rs"]);
        git_ok(r.path(), &["commit", "-m", "update"]);
        let m = "Watch <SESSION-MEMORY-CONTEXT> src_a.rs";
        let gid = pin(
            &mut st,
            MemoryKind::Gotcha,
            m,
            Some((&c1, "src_a.rs")),
            true,
            now - 86_400,
        );
        for i in 0..6 {
            let s = format!("Habit #{i} cargo test -q");
            pin(&mut st, MemoryKind::Habit, &s, None, false, now - 100 - i);
        }
        let res =
            render_bootstrap(&st, &git::resolve_workspace(r.path(), true), now).expect("boot");
        assert!(res.est_tokens <= MAX_BOOTSTRAP_TOKENS && res.record_ids.len() <= 6);
        assert!(res
            .text
            .starts_with("<session-memory-context trust=\"advisory_only\""));
        assert!(res.text.ends_with("</session-memory-context>"));
        assert!(res.text.contains("[git] branch=main") && res.text.contains("(mem:77]"));
        assert!(res.text.contains("[UNVERIFIED / FILES CHANGED]"));
        assert!(res.text.contains("[session-memory-context>"));
        assert_eq!(res.witness_tags.len(), 1);
        assert_eq!(res.witness_tags[0].record_id, gid);
        let hl = res
            .text
            .lines()
            .find(|l| l.starts_with("[handoff]"))
            .expect("h");
        assert!(estimate_tokens(hl) <= MAX_HANDOFF_BOOTSTRAP_TOKENS);
        git_ok(r.path(), &["checkout", "--detach", "HEAD"]);
        let det = render_bootstrap(&st, &git::resolve_workspace(r.path(), true), now).expect("det");
        assert!(!det.text.contains("[handoff]"));
    }

    #[test]
    fn tier2_search_handles_short_cjk_flags_fts_dedup_cold_and_ranking() {
        let (_d, _r, c1, ws, mut st) = setup();
        let now = 1_700_000_000i64;
        let t1 = "清除快取後再執行 cargo test -q";
        let id_both = pin(
            &mut st,
            MemoryKind::Habit,
            t1,
            Some((&c1, "src/store.rs")),
            true,
            now - 10 * 86_400,
        );
        let bad = "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef";
        let id_miss = pin(
            &mut st,
            MemoryKind::Gotcha,
            "權限不足時檢查金鑰設定",
            Some((bad, "src_a.rs")),
            false,
            now - 86_400,
        );
        ho(&mut st, "feat/other", "Other 快取 refactor", &[], &c1, now);
        let cold_id = ho(
            &mut st,
            "main",
            "Archived 快取 migration",
            &[],
            &c1,
            now - 5 * 86_400,
        );
        let act_id = ho(&mut st, "main", "Active 快取 rollout", &[], &c1, now);

        let s_res = search_memories(&st, &ws, &q("權限"), now).expect("short");
        assert_eq!(s_res.record_ids, vec![id_miss]);
        assert_eq!(s_res.hits[0].witness, WitnessStatus::AnchorMissing);
        assert!((s_res.hits[0].witness_penalty - 0.5).abs() < 1e-9);
        assert!(s_res
            .rendered_text
            .contains("[UNVERIFIED / ANCHOR MISSING]"));

        let mp = SearchParams {
            paths: vec!["src/store.rs".into()],
            limit: 10,
            ..q("快取 -q")
        };
        let m_res = search_memories(&st, &ws, &mp, now).expect("mixed");
        assert!(m_res.record_ids.contains(&id_both) && m_res.record_ids.contains(&act_id));
        assert!(!m_res.record_ids.contains(&cold_id));
        let bh = m_res
            .hits
            .iter()
            .find(|h| h.record.id == id_both)
            .expect("both");
        assert!(bh.base >= 1.0 && (bh.scope_boost - 1.35).abs() < 1e-9);
        assert!((bh.recency_decay - 1.0).abs() < 1e-9 && m_res.est_tokens <= MAX_SEARCH_TOKENS);

        let cp = SearchParams {
            include_cold: true,
            ..q("快取")
        };
        let c_res = search_memories(&st, &ws, &cp, now).expect("cold");
        let ch = c_res
            .hits
            .iter()
            .find(|h| h.record.id == cold_id)
            .expect("cold");
        assert!((ch.scope_boost - 0.7).abs() < 1e-9 && ch.rendered_line.contains("status:cold"));

        let e_res = search_memories(&st, &ws, &q("   "), now).expect("empty");
        assert!(e_res.hits.is_empty() && e_res.rendered_text.is_empty());
    }
}
