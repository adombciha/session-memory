use std::fmt::Display;
use std::path::{Path, PathBuf};
use std::{env, fs, io};

use crate::config::{
    self, Config, DiagEvent, HandoffCard, MAX_HANDOFF_CHARS, MAX_REFERENCED_FILES,
    MAX_REFERENCED_FILE_CHARS,
};
use crate::git::{self, WorkspaceInfo};
use crate::hygiene;
use crate::retrieve;
use crate::store::{self, MemoryStore, OpenMode, ReplaceHandoffInput, StoreError};
use crate::store_v3::HandoffMode;

pub(crate) fn em<T, E: Display>(r: Result<T, E>, m: &str) -> Result<T, String> {
    r.map_err(|e| format!("{m}: {e}"))
}

pub(crate) fn ws_data(snap: bool) -> Result<(PathBuf, WorkspaceInfo), String> {
    Ok((
        em(config::data_dir(), "無法解析資料目錄")?,
        git::resolve_workspace(&em(env::current_dir(), "無法取得工作目錄")?, snap),
    ))
}

pub(crate) fn open_ws(
    m: OpenMode,
    snap: bool,
) -> Result<(PathBuf, WorkspaceInfo, MemoryStore), String> {
    let (dd, ws) = ws_data(snap)?;
    let (st, _) = em(
        MemoryStore::open(&dd, &ws.workspace_id, m),
        "開啟記憶庫失敗",
    )?;
    Ok((dd, ws, st))
}

pub(crate) fn reg_touch(dd: &Path, ws: &WorkspaceInfo, now: i64) -> Result<(), String> {
    em(
        store::upsert_workspace(dd, &ws.workspace_id, &ws.main_root, now),
        "更新註冊表失敗",
    )
}

fn check_qc(name: &str, r: Result<Vec<String>, StoreError>) -> Result<(), String> {
    let v = em(r, &format!("{name} 檢查失敗"))?;
    println!("{name} quick_check: {}", v.join(", "));
    if v.as_slice() != ["ok"] {
        return Err(format!("{name} PRAGMA quick_check 未通過"));
    }
    Ok(())
}

pub(crate) fn cmd_doctor(verify: bool) -> Result<(), String> {
    let (dd, ws) = ws_data(false)?;
    let now = config::now_unix_secs();
    check_qc("registry.sqlite", store::quick_check_registry(&dd))?;
    let entries = em(store::list_workspaces(&dd), "讀取 workspaces 失敗")?;
    let age_s = entries
        .iter()
        .find(|e| e.workspace_id == ws.workspace_id)
        .map_or("尚未註冊".into(), |e| {
            format!(
                "last_seen_at 距今 {}",
                retrieve::format_age(now, e.last_seen_at)
            )
        });
    println!(
        "目前工作區 {} {age_s}（總數: {}）",
        ws.workspace_id,
        entries.len()
    );
    if config::workspace_dir(&dd, &ws.workspace_id)
        .join("memory.db")
        .exists()
    {
        let (st, _) = em(
            MemoryStore::open(&dd, &ws.workspace_id, OpenMode::Read),
            "開啟 memory.db 失敗",
        )?;
        check_qc("memory.db", st.quick_check())?;
        let _ = st.checkpoint_wal_truncate();
    } else {
        println!("memory.db: 尚未建立（目前工作區無記憶庫）");
    }
    let diag = dd.join("diag.jsonl");
    if diag.exists() {
        let raw = em(fs::read_to_string(&diag), "讀取 diag.jsonl 失敗")?;
        let is_err = |e: &DiagEvent| {
            e.error_code.is_some()
                || matches!(
                    e.outcome.as_str(),
                    "error" | "panic" | "busy" | "critical_corrupt_quarantined"
                )
        };
        let errs: Vec<DiagEvent> = raw
            .lines()
            .filter_map(|l| serde_json::from_str::<DiagEvent>(l).ok())
            .filter(is_err)
            .collect();
        println!("diag.jsonl 近期異常事件數: {}", errs.len());
        for e in errs.iter().rev().take(5) {
            println!(
                "  ts={} {}:{} outcome={} err={}",
                e.ts,
                e.harness,
                e.phase,
                e.outcome,
                e.error_code.as_deref().unwrap_or("-")
            );
        }
    } else {
        println!("diag.jsonl: 尚無診斷紀錄");
    }
    if verify {
        verify_host_configs()?;
    }
    Ok(())
}

fn verify_host_configs() -> Result<(), String> {
    let home = dirs::home_dir().ok_or_else(|| "無法解析家目錄".to_string())?;
    println!("宿主設定唯讀檢查 (--verify):");
    for (label, rel) in [
        ("Claude Hooks", ".claude/settings.json"),
        ("Claude MCP", ".claude.json"),
        ("Codex Hooks", ".codex/hooks.json"),
        ("Codex MCP", ".codex/config.toml"),
        ("Agy Hooks", ".gemini/config/hooks.json"),
        ("Agy MCP", ".gemini/config/mcp_config.json"),
    ] {
        let p = home.join(rel);
        let status = match fs::read_to_string(&p) {
            Ok(c) => format!(
                "存在 | 已設定={} | 格式有效={}",
                c.contains("session-memory"),
                !rel.ends_with(".json") || serde_json::from_str::<serde_json::Value>(&c).is_ok()
            ),
            Err(e) if e.kind() == io::ErrorKind::NotFound => "不存在".into(),
            Err(e) => format!("讀取失敗 ({e})"),
        };
        println!("  [{label}] {}: {status}", p.display());
    }
    Ok(())
}

pub(crate) fn cmd_gc(dry_run: bool, prune: bool) -> Result<(), String> {
    let m = if dry_run {
        OpenMode::Read
    } else {
        OpenMode::Write
    };
    let (dd, ws, mut st) = open_ws(m, false)?;
    let (cfg, now) = (Config::load_or_default(&dd), config::now_unix_secs());
    if !dry_run {
        reg_touch(&dd, &ws, now)?;
        let _ = crate::capture::catchup_recent_sessions(&mut st, &ws, None, now);
    }
    let br = ws
        .is_git
        .then(|| git::local_branches(&ws.canon_cwd).ok())
        .flatten();
    let g = cfg.gc_grace_days;
    let r = em(
        st.run_gc(ws.is_git, br.as_ref(), g, now, dry_run, prune),
        "執行 GC 失敗",
    )?;
    println!(
        "GC 完成 (dry_run={dry_run}, prune={prune}): demoted={}, wal={}, quota_del={}, vacuumed={}, inspected={}, missing={}, cleared={}, purged={}",
        r.demoted_branches, r.wal_checkpointed, r.quota.deleted_rows, r.quota.vacuumed, r.tombstone.inspected, r.tombstone.marked_missing, r.tombstone.cleared_missing, r.tombstone.purged
    );
    Ok(())
}

pub(crate) fn cmd_pause(off: bool) -> Result<(), String> {
    let dd = em(config::data_dir(), "無法解析資料目錄")?;
    let paused = dd.join("paused");
    if off {
        match fs::remove_file(&paused) {
            Ok(()) => println!("已恢復 session-memory（移除 {}）", paused.display()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => println!("目前未處於暫停狀態。"),
            Err(e) => return Err(format!("移除 paused 旗標失敗: {e}")),
        }
    } else {
        em(config::touch_file_0600(&paused), "建立 paused 旗標失敗")?;
        println!("已全域暫停 session-memory（建立 {}）", paused.display());
    }
    Ok(())
}

fn resolve_abs_bin() -> String {
    if let Ok(e) = env::current_exe() {
        return fs::canonicalize(&e).unwrap_or(e).to_string_lossy().into();
    }
    let fb = |h: PathBuf| h.join(".local/bin/session-memory").to_string_lossy().into();
    dirs::home_dir().map_or_else(|| "session-memory".into(), fb)
}

pub(crate) fn cmd_hooks_print(shadow: bool) -> Result<(), String> {
    print!(
        "{}",
        config::format_hooks_snippets(&resolve_abs_bin(), shadow)
    );
    Ok(())
}

pub(crate) fn cmd_reindex(cjk_bigram: bool, clear: bool) -> Result<(), String> {
    let (dd, ws, mut st) = open_ws(OpenMode::Write, false)?;
    let cfg = Config::load_or_default(&dd);
    let enable = if clear {
        false
    } else {
        cjk_bigram || cfg.cjk_bigram_fts
    };
    let indexed = em(st.rebuild_cjk_bigrams(enable), "重建 CJK bigram 索引失敗")?;
    reg_touch(&dd, &ws, config::now_unix_secs())?;
    if enable {
        println!("已完成 CJK bigram 索引重建：共索引 {indexed} 筆記憶（cjk_fts_ready=1）");
    } else {
        println!("已清除 CJK bigram 索引（cjk_fts_ready=0）");
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn cmd_handoff(
    goal: &str,
    merge: bool,
    branch_arg: Option<&str>,
    completed: Vec<String>,
    blockers: Vec<String>,
    next_steps: Vec<String>,
    files: &[String],
    drops: Vec<String>,
) -> Result<(), String> {
    let trimmed_goal = goal.trim();
    if trimmed_goal.is_empty() {
        return Err("goal 不可為空".into());
    }
    if files.len() > MAX_REFERENCED_FILES
        || files
            .iter()
            .any(|f| f.chars().count() > MAX_REFERENCED_FILE_CHARS)
    {
        return Err(format!(
            "--file 須 <= {MAX_REFERENCED_FILES} 筆且每筆 <= {MAX_REFERENCED_FILE_CHARS} 字元"
        ));
    }
    let extra_chars: usize = completed
        .iter()
        .chain(&blockers)
        .chain(&next_steps)
        .map(|s| s.trim().chars().count())
        .sum();
    let total_chars = trimmed_goal.chars().count() + extra_chars;
    if total_chars > MAX_HANDOFF_CHARS {
        return Err(format!(
            "交接卡長度超過 {MAX_HANDOFF_CHARS} 字元（目前 {total_chars}）"
        ));
    }
    let (dd, ws, mut st) = open_ws(OpenMode::Write, false)?;
    let canon = |p: &Path| fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let home = dirs::home_dir().map(|p| canon(&p));
    let (mr, cwd, root) = (canon(&ws.main_root), canon(&ws.canon_cwd), Path::new("/"));
    if mr == root || cwd == root || home.is_some_and(|h| mr == h || cwd == h) {
        return Err("拒絕在 $HOME 或 / 目錄寫入交接卡".into());
    }
    let branch = ws
        .handoff_branch(branch_arg)
        .ok_or("detached HEAD 狀態下請使用 --branch 指定目標分支")?;
    let mode = if merge {
        HandoffMode::Merge
    } else {
        HandoffMode::Replace
    };
    let card = HandoffCard {
        goal: trimmed_goal.to_string(),
        completed,
        blockers,
        next_steps,
    };
    let now = config::now_unix_secs();
    let out = em(
        st.save_handoff(
            &ReplaceHandoffInput {
                branch: branch.clone(),
                card,
                source_harness: "cli".into(),
                source_session: None,
                anchor_commit: ws.head_sha.clone(),
                referenced_files: hygiene::sanitize_referenced_files(files),
                now,
            },
            mode,
            &drops,
        ),
        "寫入交接卡失敗",
    )?;
    reg_touch(&dd, &ws, now)?;
    let action = if merge { "已合併" } else { "已儲存" };
    println!(
        "{action}交接卡 [mem:{}] branch={branch}（已遮罩 {} 處敏感內容）",
        out.id, out.redacted_count
    );
    if !out.unmatched_drops.is_empty() {
        println!(
            "未在交接卡上找到要拿掉的項目：{}",
            out.unmatched_drops.join("、")
        );
    }
    Ok(())
}
