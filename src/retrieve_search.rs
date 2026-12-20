use std::collections::{HashMap, HashSet};
use std::str::FromStr;

use rusqlite::{params, params_from_iter, types::Value, Row};

use crate::cjk;
use crate::config::{
    format_age, MemoryKind, MemoryRecord, MemoryScope, MemoryStatus, MAX_SEARCH_TOKENS,
};
use crate::git::{WitnessStatus, WorkspaceInfo};
use crate::hygiene;
use crate::retrieve::{
    render_handoff_summary, truncate_to_token_budget, witness_for, SearchHit, SearchParams,
    SearchResult,
};
use crate::store::{MemoryStore, StoreError};

const MEM_COLS: &str = "m.id,m.scope,m.kind,m.branch,m.content,m.content_hash,m.status,m.origin,m.source_harness,m.source_session,m.anchor_commit,m.referenced_files,m.seen_count,m.pinned,m.created_at,m.updated_at,m.last_verified_at";

fn collect_tokens(p: &SearchParams) -> (Vec<String>, Vec<String>, Vec<String>) {
    let (mut seen, mut all, mut fts, mut short) =
        (HashSet::new(), Vec::new(), Vec::new(), Vec::new());
    let iter = p
        .query
        .split_whitespace()
        .chain(p.synonyms.iter().flat_map(|s| s.split_whitespace()))
        .chain(p.paths.iter().flat_map(|s| s.split_whitespace()))
        .chain(p.error_tokens.iter().flat_map(|s| s.split_whitespace()));
    for tok in iter {
        if !seen.insert(tok.to_string()) {
            continue;
        }
        all.push(tok.to_string());
        let n = tok.chars().count();
        if n >= 3 {
            fts.push(tok.to_string());
        } else if (1..=2).contains(&n) {
            short.push(tok.to_string());
        }
    }
    (all, fts, short)
}

fn fsql<E: std::error::Error + Send + Sync + 'static>(i: usize, e: E) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(i, rusqlite::types::Type::Text, Box::new(e))
}

fn pcol<T: FromStr>(r: &Row<'_>, i: usize) -> rusqlite::Result<T>
where
    T::Err: std::error::Error + Send + Sync + 'static,
{
    T::from_str(&r.get::<_, String>(i)?).map_err(|e| fsql(i, e))
}

fn pjson<T: serde::de::DeserializeOwned>(r: &Row<'_>, i: usize) -> rusqlite::Result<T> {
    serde_json::from_str(&r.get::<_, String>(i)?).map_err(|e| fsql(i, e))
}

fn row_to_memory(r: &Row<'_>) -> rusqlite::Result<MemoryRecord> {
    Ok(MemoryRecord {
        id: r.get(0)?,
        scope: pcol(r, 1)?,
        kind: pcol(r, 2)?,
        branch: r.get(3)?,
        content: r.get(4)?,
        content_hash: r.get(5)?,
        status: pcol(r, 6)?,
        origin: pcol(r, 7)?,
        source_harness: r.get(8)?,
        source_session: r.get(9)?,
        anchor_commit: r.get(10)?,
        referenced_files: pjson(r, 11)?,
        seen_count: r.get(12)?,
        pinned: r.get::<_, i64>(13)? != 0,
        created_at: r.get(14)?,
        updated_at: r.get(15)?,
        last_verified_at: r.get(16)?,
    })
}

fn format_search_parts(rec: &MemoryRecord, witness: WitnessStatus, now: i64) -> (String, String) {
    let sc = match rec.scope {
        MemoryScope::RepoDurable => "repo",
        MemoryScope::BranchEphemeral => "branch",
        MemoryScope::HandoffCheckpoint => "handoff",
    };
    let cold = if rec.status == MemoryStatus::Cold {
        " status:cold"
    } else {
        ""
    };
    let age = format_age(now, rec.updated_at);
    let src = hygiene::escape_delimiters(&rec.source_harness);
    let prefix = format!(
        "[mem:{} scope:{sc} kind:{}{cold} age:{age} src:{src}] ",
        rec.id,
        rec.kind.as_str()
    );
    let raw = if rec.scope == MemoryScope::HandoffCheckpoint {
        render_handoff_summary(&rec.content)
    } else {
        hygiene::escape_delimiters(rec.content.trim())
    };
    let body = witness.tag().map_or(raw.clone(), |t| format!("{t} {raw}"));
    (prefix, body)
}

fn scope_weight(rec: &MemoryRecord, target_branch: &str) -> f64 {
    if rec.status == MemoryStatus::Cold {
        0.7
    } else if rec.scope == MemoryScope::HandoffCheckpoint && rec.branch == target_branch {
        1.6
    } else if rec.kind == MemoryKind::Capsule && rec.branch == target_branch {
        1.1
    } else if rec.scope == MemoryScope::BranchEphemeral && rec.branch == target_branch {
        1.5
    } else if rec.scope == MemoryScope::RepoDurable && rec.pinned {
        1.35
    } else if rec.scope == MemoryScope::RepoDurable {
        1.2
    } else {
        1.0
    }
}

/// Run Tier-2 FTS5 trigram + optional CJK bigram FTS5 + `<3`-char `instr()` search,
/// rank results, and cap output at `<= 800` tokens.
pub fn search_memories(
    store: &MemoryStore,
    ws: &WorkspaceInfo,
    params: &SearchParams,
    now: i64,
) -> Result<SearchResult, StoreError> {
    let (all_tokens, fts_tokens, short_tokens) = collect_tokens(params);
    if fts_tokens.is_empty() && short_tokens.is_empty() {
        return Ok(SearchResult {
            hits: vec![],
            rendered_text: String::new(),
            record_ids: vec![],
            scores: vec![],
            est_tokens: 0,
        });
    }
    let br = params.branch.as_deref().unwrap_or(&ws.branch);
    let cold = i64::from(params.include_cold);
    let mut merged: HashMap<i64, (MemoryRecord, Option<f64>, bool)> = HashMap::new();

    if !fts_tokens.is_empty() {
        let expr: Vec<String> = fts_tokens
            .iter()
            .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
            .collect();
        let sql = format!(
            "SELECT {MEM_COLS}, (-bm25(memories_fts, 1.0, 0.5)) FROM memories_fts JOIN memories m ON m.id = memories_fts.rowid \
             WHERE memories_fts MATCH ?1 AND (m.status = 'active' OR (?2 = 1 AND m.status = 'cold')) AND (m.scope = 'repo_durable' OR m.branch = ?3)"
        );
        let mut stmt = store.conn().prepare(&sql)?;
        let rows = stmt.query_map(params![expr.join(" OR "), cold, br], |r| {
            let raw: f64 = r.get(17)?;
            let base = if raw.is_finite() { raw.max(0.01) } else { 0.01 };
            Ok((row_to_memory(r)?, base))
        })?;
        for item in rows {
            let (rec, fb) = item?;
            merged
                .entry(rec.id)
                .and_modify(|e| e.1 = Some(e.1.map_or(fb, |p| p.max(fb))))
                .or_insert((rec, Some(fb), false));
        }
    }

    if store.cjk_bigram_fts() && store.schema_version()? >= 3 {
        let bigrams = cjk::extract_query_cjk_bigrams(&all_tokens, cjk::MAX_QUERY_CJK_BIGRAMS);
        if !bigrams.is_empty() {
            let expr: Vec<String> = bigrams
                .iter()
                .map(|b| format!("\"{}\"", b.replace('"', "\"\"")))
                .collect();
            let sql = format!(
                "SELECT {MEM_COLS}, (-bm25(memories_cjk_fts)) FROM memories_cjk_fts JOIN memories m ON m.id = memories_cjk_fts.rowid \
                 WHERE memories_cjk_fts MATCH ?1 AND (m.status = 'active' OR (?2 = 1 AND m.status = 'cold')) AND (m.scope = 'repo_durable' OR m.branch = ?3)"
            );
            let mut stmt = store.conn().prepare(&sql)?;
            let rows = stmt.query_map(params![expr.join(" OR "), cold, br], |r| {
                let raw: f64 = r.get(17)?;
                let base = if raw.is_finite() { raw.max(0.01) } else { 0.01 };
                Ok((row_to_memory(r)?, base))
            })?;
            for item in rows {
                let (rec, fb) = item?;
                merged
                    .entry(rec.id)
                    .and_modify(|e| e.1 = Some(e.1.map_or(fb, |p| p.max(fb))))
                    .or_insert((rec, Some(fb), false));
            }
        }
    }

    let cjk_ready = store.cjk_bigram_fts() && store.is_cjk_fts_ready()?;
    let instr_tokens: Vec<String> = short_tokens
        .into_iter()
        .filter(|tok| !(cjk_ready && !cjk::extract_cjk_bigrams(tok).is_empty()))
        .collect();

    for chunk in instr_tokens.chunks(100) {
        let mut clauses = Vec::with_capacity(chunk.len());
        let mut vals = Vec::with_capacity(chunk.len() + 2);
        for (i, tok) in chunk.iter().enumerate() {
            let p = i + 1;
            clauses.push(format!("(instr(lower(m.content), lower(?{p})) > 0 OR instr(lower(m.referenced_files), lower(?{p})) > 0)"));
            vals.push(Value::from(tok.clone()));
        }
        let (ci, bi) = (chunk.len() + 1, chunk.len() + 2);
        vals.push(Value::from(cold));
        vals.push(Value::from(br.to_string()));
        let sql = format!(
            "SELECT {MEM_COLS} FROM memories m WHERE ({}) AND (m.status = 'active' OR (?{ci} = 1 AND m.status = 'cold')) AND (m.scope = 'repo_durable' OR m.branch = ?{bi})",
            clauses.join(" OR ")
        );
        let mut stmt = store.conn().prepare(&sql)?;
        for item in stmt.query_map(params_from_iter(vals), row_to_memory)? {
            let rec = item?;
            merged
                .entry(rec.id)
                .and_modify(|e| e.2 = true)
                .or_insert((rec, None, true));
        }
    }

    let mut ranked = Vec::with_capacity(merged.len());
    for (_, (rec, fts_opt, hit_short)) in merged {
        let base = match (fts_opt, hit_short) {
            (Some(fb), true) => fb.max(1.0),
            (Some(fb), false) => fb,
            (None, true) => 1.0,
            (None, false) => continue,
        };
        let scope_boost = scope_weight(&rec, br);
        let age_days = (now.saturating_sub(rec.updated_at).max(0) as f64) / 86_400.0;
        let recency_decay = if rec.pinned {
            1.0
        } else {
            1.0 / (1.0 + age_days / 30.0)
        };
        let witness = witness_for(&rec, ws);
        let witness_penalty = witness.witness_penalty();
        let score = base * scope_boost * recency_decay * witness_penalty;
        ranked.push((
            rec,
            base,
            scope_boost,
            recency_decay,
            witness_penalty,
            score,
            witness,
        ));
    }
    ranked.sort_by(|a, b| {
        b.5.total_cmp(&a.5)
            .then_with(|| b.0.updated_at.cmp(&a.0.updated_at))
            .then_with(|| a.0.id.cmp(&b.0.id))
    });

    let limit = params.limit.clamp(1, 5);
    let (mut hits, mut lines, mut record_ids, mut scores) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for (rec, base, scope_boost, recency_decay, witness_penalty, score, witness) in ranked {
        if hits.len() >= limit {
            break;
        }
        let (prefix, body) = format_search_parts(&rec, witness, now);
        let full = format!("{prefix}{body}");
        let chosen = if lines.is_empty() {
            if estimate_tokens_val(&full) <= MAX_SEARCH_TOKENS {
                full
            } else if let Some(t) = truncate_to_token_budget(&prefix, &body, MAX_SEARCH_TOKENS) {
                t
            } else {
                continue;
            }
        } else if estimate_tokens_val(&format!("{}\n{full}", lines.join("\n"))) <= MAX_SEARCH_TOKENS
        {
            full
        } else {
            break;
        };
        record_ids.push(rec.id);
        scores.push(score);
        lines.push(chosen.clone());
        hits.push(SearchHit {
            record: rec,
            base,
            scope_boost,
            recency_decay,
            witness_penalty,
            score,
            witness,
            rendered_line: chosen,
        });
    }
    let rendered_text = lines.join("\n");
    let est_tokens = estimate_tokens_val(&rendered_text);
    Ok(SearchResult {
        hits,
        rendered_text,
        record_ids,
        scores,
        est_tokens,
    })
}

fn estimate_tokens_val(s: &str) -> usize {
    crate::retrieve::estimate_tokens(s)
}
