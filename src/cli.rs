use std::any::Any;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::Instant;
use std::{env, fmt::Display, fs};

use clap::{Parser, Subcommand, ValueEnum};

use crate::adapters::{self, agy};
use crate::config::{
    self, Config, DiagEvent, HarnessKind, HookPhase, MemoryKind, MemoryOrigin, MemoryScope,
    MAX_PIN_CHARS, MAX_REFERENCED_FILES, MAX_REFERENCED_FILE_CHARS,
};
use crate::git::{self, WorkspaceInfo};
use crate::hygiene;
use crate::mcp;
use crate::retrieve::{self, SearchParams};
use crate::store::{self, MemoryStore, OpenMode, StoreError, UpsertMemoryInput};

#[derive(Debug, Parser)]
#[command(name = "session-memory", version)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

macro_rules! arg_enum {
    ($n:ident => $t:ty { $($v:ident => $tv:ident),+ $(,)? }) => {
        #[derive(Debug, Clone, Copy, ValueEnum)]
        pub enum $n { $($v),+ }
        impl From<$n> for $t {
            fn from(v: $n) -> Self { match v { $($n::$v => <$t>::$tv),+ } }
        }
    };
}
arg_enum!(HarnessArg => HarnessKind { Claude => Claude, Codex => Codex, Agy => Agy });
arg_enum!(PhaseArg => HookPhase { Start => Start, Stop => Stop });
arg_enum!(ScopeArg => MemoryScope { Repo => RepoDurable, Branch => BranchEphemeral });
arg_enum!(KindArg => MemoryKind { Habit => Habit, Gotcha => Gotcha, Note => Note });

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Harness hook dispatcher (always exits 0)
    Hook {
        harness: HarnessArg,
        phase: PhaseArg,
    },
    /// Run session-scoped stdio JSON-RPC 2.0 MCP server
    Mcp,
    /// Show live git state, active handoff, and stored memories
    Show {
        #[arg(long)]
        branch: Option<String>,
    },
    /// Inspect injection audit records
    Trace {
        #[arg(long, conflicts_with = "id")]
        last: bool,
        #[arg(long, conflicts_with = "last")]
        id: Option<i64>,
    },
    /// Search workspace memories
    Search {
        query: String,
        #[arg(long)]
        cold: bool,
        #[arg(long, default_value_t = 5)]
        limit: usize,
        #[arg(long)]
        explain: bool,
    },
    /// Save an operator habit, gotcha, or note
    Note {
        text: String,
        #[arg(long, value_enum, default_value_t = ScopeArg::Repo)]
        scope: ScopeArg,
        #[arg(long, value_enum, default_value_t = KindArg::Note)]
        kind: KindArg,
        #[arg(long)]
        pin: bool,
        #[arg(long = "file")]
        files: Vec<String>,
    },
    /// Pin or unpin a memory record by ID
    Pin {
        id: i64,
        #[arg(long)]
        unpin: bool,
    },
    /// Delete a memory record immediately by ID
    Forget { id: i64 },
    /// Run health checks on stores, logs, and host config
    Doctor {
        #[arg(long)]
        verify: bool,
    },
    /// Run branch demotion, WAL truncation, quota eviction, and tombstone GC
    Gc {
        #[arg(long, conflicts_with = "prune")]
        dry_run: bool,
        #[arg(long, conflicts_with = "dry_run")]
        prune: bool,
    },
    /// Pause or resume session-memory globally
    Pause {
        #[arg(long)]
        off: bool,
    },
    /// Print exact host harness hook and MCP config snippets
    Hooks {
        #[command(subcommand)]
        command: HooksSubcommand,
    },
}

#[derive(Debug, Subcommand)]
pub enum HooksSubcommand {
    /// Print the 6 host config snippets with resolved binary path
    Print {
        #[arg(long)]
        shadow: bool,
    },
}

#[derive(Default)]
struct HookCtx {
    ws_id: String,
    branch: String,
    session_id: String,
    est_tokens: usize,
}
enum HookFail {
    Busy(String),
    Err(String),
}

fn env_get(k: &str) -> Option<String> {
    env::var(k).ok()
}
fn em<T, E: Display>(r: Result<T, E>, m: &str) -> Result<T, String> {
    r.map_err(|e| format!("{m}: {e}"))
}
fn map_store(e: StoreError) -> HookFail {
    if e.is_busy() {
        HookFail::Busy(e.to_string())
    } else {
        HookFail::Err(e.to_string())
    }
}

fn log_diag(
    dd: Option<&Path>,
    hp: (HarnessKind, HookPhase),
    c: &HookCtx,
    out: &str,
    ms: u64,
    err: Option<String>,
) {
    let Ok(dir) = dd.map_or_else(|| config::data_dir_with(&env_get), |d| Ok(d.to_path_buf()))
    else {
        return;
    };
    let ev = DiagEvent {
        ts: config::now_unix_secs(),
        harness: hp.0.as_str().into(),
        phase: hp.1.as_str().into(),
        workspace_id: c.ws_id.clone(),
        branch: c.branch.clone(),
        session_id: c.session_id.clone(),
        outcome: out.into(),
        latency_ms: ms,
        records_written: 0,
        est_tokens: c.est_tokens,
        redacted_count: 0,
        error_code: err,
    };
    let _ = config::append_diag_event(&dir, &ev);
}

fn hook_fail_exit(
    dd: Option<&Path>,
    hp: (HarnessKind, HookPhase),
    c: &HookCtx,
    out: &str,
    ms: u64,
    msg: String,
) {
    if env_get("SESSION_MEMORY_DISABLED").as_deref() != Some("1") {
        log_diag(dd, hp, c, out, ms, Some(msg));
    }
    if hp.0 == HarnessKind::Agy || hp.1 == HookPhase::Stop {
        println!("{{}}");
    }
}

/// Handle a panicked hook invocation fail-open: log redacted `DiagEvent` and emit safe stdout.
pub fn handle_hook_panic(h: HarnessArg, p: PhaseArg, payload: Box<dyn Any + Send>) {
    let hp = (h.into(), p.into());
    let msg = payload
        .downcast_ref::<&str>()
        .map(|s| (*s).to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "hook panic".into());
    hook_fail_exit(
        None,
        hp,
        &HookCtx::default(),
        "panic",
        0,
        format!("PANIC:{msg}"),
    );
}

/// Dispatch `session-memory hook <harness> <phase>` fail-open (caller always exits `0`).
pub fn run_hook(h: HarnessArg, p: PhaseArg) {
    let (started, hp) = (Instant::now(), (h.into(), p.into()));
    let (mut ctx, mut dd) = (HookCtx::default(), None);
    let ms = || started.elapsed().as_millis() as u64;
    match try_run_hook(started, hp, &mut ctx, &mut dd) {
        Ok((out, diag_opt)) => {
            if !out.is_empty() {
                println!("{out}");
            }
            if let Some(o) = diag_opt {
                log_diag(dd.as_deref(), hp, &ctx, o, ms(), None);
            }
        }
        Err(e) => {
            let (o, m) = match e {
                HookFail::Busy(m) => ("busy", m),
                HookFail::Err(m) => ("error", m),
            };
            hook_fail_exit(dd.as_deref(), hp, &ctx, o, ms(), m);
        }
    }
}

fn try_run_hook(
    started: Instant,
    hp: (HarnessKind, HookPhase),
    ctx: &mut HookCtx,
    dd_out: &mut Option<PathBuf>,
) -> Result<(String, Option<&'static str>), HookFail> {
    let (h, p) = hp;
    let mut raw = String::new();
    io::stdin()
        .read_to_string(&mut raw)
        .map_err(|e| HookFail::Err(format!("stdin: {e}")))?;
    let adapter = adapters::adapter_for(h);
    let ev = adapter
        .parse_hook_stdin(p, &raw)
        .map_err(|e| HookFail::Err(e.to_string()))?;
    ctx.session_id = ev.session_id.clone();

    if h == HarnessKind::Agy && p == HookPhase::Start {
        let _ = agy::sanitize_conversation_id(&ev.session_id)
            .map_err(|e| HookFail::Err(e.to_string()))?;
        if config::runtime_seeded_dir_with(&env_get)
            .is_ok_and(|sd| agy::agy_marker_exists(&sd, &ev.session_id).unwrap_or(false))
        {
            return Ok(("{}".into(), None));
        }
    }
    if p == HookPhase::Stop && ev.stop_hook_active {
        return Ok((adapter.render_stop_response(), None));
    }

    let dd = config::data_dir_with(&env_get).map_err(|e| HookFail::Err(e.to_string()))?;
    *dd_out = Some(dd.clone());
    let cfg = Config::load_or_default(&dd);
    if config::is_exempt(&ev.cwd, &env_get, &cfg, &dd) {
        return Ok((
            if p == HookPhase::Start {
                adapter.render_start_response(None)
            } else {
                adapter.render_stop_response()
            },
            None,
        ));
    }

    if p == HookPhase::Start {
        if adapter.should_skip_start(&ev) {
            return Ok((adapter.render_start_response(None), Some("skipped_source")));
        }
        if !config::should_inject_turn1(&ev.cwd, &env_get, &cfg) {
            return Ok((adapter.render_start_response(None), Some("shadow")));
        }
        let ws = git::resolve_workspace(&ev.cwd, true);
        (ctx.ws_id, ctx.branch) = (ws.workspace_id.clone(), ws.branch.clone());
        let (mut st, created) =
            MemoryStore::open(&dd, &ws.workspace_id, OpenMode::Read).map_err(map_store)?;
        let now = config::now_unix_secs();
        if created {
            let _ = store::upsert_workspace(&dd, &ws.workspace_id, &ws.main_root, now);
        }
        let mut resp = (adapter.render_start_response(None), Some("already_seeded"));
        if !st
            .get_session_seeded(h, &ev.session_id)
            .map_err(map_store)?
        {
            let b = retrieve::render_bootstrap(&st, &ws, now).map_err(map_store)?;
            let (ms, sid, br) = (
                started.elapsed().as_millis() as u64,
                &ev.session_id,
                &ws.branch,
            );
            let r = st.record_injection(
                now,
                h.as_str(),
                sid,
                br,
                "bootstrap",
                &b.record_ids,
                &b.scores,
                b.est_tokens,
                ms,
            );
            r.map_err(map_store)?;
            st.mark_session_seeded(h, sid, now).map_err(map_store)?;
            ctx.est_tokens = b.est_tokens;
            resp = (adapter.render_start_response(Some(&b.text)), Some("ok"));
        }
        if h == HarnessKind::Agy {
            if let Ok(sd) = config::runtime_seeded_dir_with(&env_get) {
                let _ = agy::write_agy_marker(&sd, &ev.session_id);
            }
        }
        return Ok(resp);
    }

    // Stop maintenance runs regardless of SESSION_MEMORY_INJECT=0 or pilot_paths.
    let ws = git::resolve_workspace(&ev.cwd, false);
    (ctx.ws_id, ctx.branch) = (ws.workspace_id.clone(), ws.branch.clone());
    let (mut st, _) =
        MemoryStore::open(&dd, &ws.workspace_id, OpenMode::Write).map_err(map_store)?;
    let now = config::now_unix_secs();
    store::upsert_workspace(&dd, &ws.workspace_id, &ws.main_root, now).map_err(map_store)?;
    let br = ws
        .is_git
        .then(|| git::local_branches(&ws.canon_cwd).ok())
        .flatten();
    st.run_stop_maintenance(ws.is_git, br.as_ref(), cfg.gc_grace_days, now)
        .map_err(map_store)?;
    Ok((adapter.render_stop_response(), Some("ok")))
}

/// Dispatch all non-hook CLI commands, returning `Err` for exit code `1`.
pub fn run_command(cmd: Commands) -> Result<(), String> {
    match cmd {
        Commands::Hook { .. } => unreachable!("hook is dispatched directly in main"),
        Commands::Mcp => em(mcp::serve_stdio(), "MCP 伺服器錯誤"),
        Commands::Show { branch } => cmd_show(branch.as_deref()),
        Commands::Trace { last: _, id } => cmd_trace(id),
        Commands::Search {
            query,
            cold,
            limit,
            explain,
        } => cmd_search(&query, cold, limit, explain),
        Commands::Note {
            text,
            scope,
            kind,
            pin,
            files,
        } => cmd_note(&text, scope.into(), kind.into(), pin, &files),
        Commands::Pin { id, unpin } => cmd_pin(id, unpin),
        Commands::Forget { id } => cmd_forget(id),
        Commands::Doctor { verify } => cmd_doctor(verify),
        Commands::Gc { dry_run, prune } => cmd_gc(dry_run, prune),
        Commands::Pause { off } => cmd_pause(off),
        Commands::Hooks { command } => match command {
            HooksSubcommand::Print { shadow } => cmd_hooks_print(shadow),
        },
    }
}

fn ws_data(snap: bool) -> Result<(PathBuf, WorkspaceInfo), String> {
    Ok((
        em(config::data_dir(), "無法解析資料目錄")?,
        git::resolve_workspace(&em(env::current_dir(), "無法取得工作目錄")?, snap),
    ))
}
fn open_ws(m: OpenMode, snap: bool) -> Result<(PathBuf, WorkspaceInfo, MemoryStore), String> {
    let (dd, ws) = ws_data(snap)?;
    let (st, _) = em(
        MemoryStore::open(&dd, &ws.workspace_id, m),
        "開啟記憶庫失敗",
    )?;
    Ok((dd, ws, st))
}
fn reg_touch(dd: &Path, ws: &WorkspaceInfo, now: i64) -> Result<(), String> {
    em(
        store::upsert_workspace(dd, &ws.workspace_id, &ws.main_root, now),
        "更新註冊表失敗",
    )
}
fn is_forbidden_root(ws: &WorkspaceInfo) -> bool {
    let c = |p: &Path| fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let (mr, cwd, root, h) = (
        c(&ws.main_root),
        c(&ws.canon_cwd),
        Path::new("/"),
        dirs::home_dir().map(|p| c(&p)),
    );
    mr == root || cwd == root || h.is_some_and(|x| mr == x || cwd == x)
}

fn cmd_show(branch_arg: Option<&str>) -> Result<(), String> {
    let (_, ws, st) = open_ws(OpenMode::Read, true)?;
    let (now, head) = (
        config::now_unix_secs(),
        ws.head_sha.as_deref().unwrap_or("none"),
    );
    let dirty = if ws.dirty_paths.is_empty() {
        String::new()
    } else {
        format!(" ({})", ws.dirty_paths.join(", "))
    };
    println!(
        "工作區 ID: {} | 根目錄: {}",
        ws.workspace_id,
        ws.main_root.display()
    );
    println!(
        "[git] branch={} head={head} dirty={}{dirty}",
        ws.branch, ws.dirty_count
    );
    if !ws.recent_subjects.is_empty() {
        println!("近期提交: {}", ws.recent_subjects.join("; "));
    }
    let filter = match branch_arg {
        Some("all") => None,
        Some(b) => Some(b),
        None => Some(ws.branch.as_str()),
    };
    let recs = em(st.list_memories_for_show(filter), "讀取記憶失敗")?;
    if recs.is_empty() {
        println!("目前無記憶項目。");
        return Ok(());
    }
    for r in recs {
        let age = retrieve::format_age(now, r.updated_at);
        let wt = if r.kind == MemoryKind::Gotcha {
            let (c, a, f) = (
                &ws.canon_cwd,
                r.anchor_commit.as_deref(),
                &r.referenced_files,
            );
            git::check_file_witness(c, a, f).tag().unwrap_or("")
        } else {
            ""
        };
        let body = if r.scope == MemoryScope::HandoffCheckpoint {
            retrieve::render_handoff_summary(&r.content)
        } else {
            r.content
        };
        let (pin, br, sep) = (
            if r.pinned { " pinned:1" } else { "" },
            if r.branch.is_empty() { "-" } else { &r.branch },
            if wt.is_empty() { "" } else { " " },
        );
        let (sc, kn, st_s, src) = (
            r.scope.as_str(),
            r.kind.as_str(),
            r.status.as_str(),
            &r.source_harness,
        );
        println!("[mem:{}] scope:{sc} kind:{kn} status:{st_s} branch:{br}{pin} age:{age} src:{src} {wt}{sep}{body}", r.id);
    }
    Ok(())
}

fn cmd_trace(id: Option<i64>) -> Result<(), String> {
    let (_, _, st) = open_ws(OpenMode::Read, false)?;
    let opt = em(
        id.map_or_else(|| st.get_last_injection(), |t| st.get_injection_by_id(t)),
        "查詢失敗",
    )?;
    let Some(inj) = opt else {
        if let Some(t) = id {
            return Err(format!("找不到 injection_id={t} 的注入紀錄"));
        }
        println!("尚無注入紀錄。");
        return Ok(());
    };
    let br = if inj.branch.is_empty() {
        "-"
    } else {
        &inj.branch
    };
    println!("id={} ts={} harness={} session_id={} branch={br} trigger={} record_ids={:?} scores={:?} est_tokens={} latency_ms={}", inj.id, inj.ts, inj.harness, inj.session_id, inj.trigger, inj.record_ids, inj.scores, inj.est_tokens, inj.latency_ms);
    Ok(())
}

fn cmd_search(query: &str, cold: bool, limit: usize, explain: bool) -> Result<(), String> {
    if !(1..=5).contains(&limit) {
        return Err(format!("--limit 必須介於 1..=5（收到 {limit}）"));
    }
    let (_, ws, st) = open_ws(OpenMode::Read, false)?;
    let p = SearchParams {
        query: query.into(),
        include_cold: cold,
        limit,
        ..Default::default()
    };
    let res = em(
        retrieve::search_memories(&st, &ws, &p, config::now_unix_secs()),
        "搜尋失敗",
    )?;
    if res.hits.is_empty() {
        println!("找不到符合的記憶項目。");
        return Ok(());
    }
    for h in &res.hits {
        println!("{}", h.rendered_line);
        if explain {
            println!("  explain [mem:{}] base={:.4} scope_boost={:.2} recency_decay={:.4} witness_penalty={:.2} score={:.4}", h.record.id, h.base, h.scope_boost, h.recency_decay, h.witness_penalty, h.score);
        }
    }
    Ok(())
}

fn cmd_note(
    text: &str,
    scope: MemoryScope,
    kind: MemoryKind,
    pin: bool,
    files: &[String],
) -> Result<(), String> {
    let (trimmed, chars) = (text.trim(), text.trim().chars().count());
    if chars == 0 || chars > MAX_PIN_CHARS {
        return Err(format!(
            "筆記長度需為 1..={MAX_PIN_CHARS} 字元（目前 {chars}）"
        ));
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
    let (dd, ws, mut st) = open_ws(OpenMode::Write, false)?;
    if is_forbidden_root(&ws) {
        return Err("拒絕在 $HOME 或 / 目錄寫入記憶".into());
    }
    let (now, branch) = (
        config::now_unix_secs(),
        if scope == MemoryScope::RepoDurable {
            ""
        } else {
            &ws.branch
        }
        .to_string(),
    );
    let input = UpsertMemoryInput {
        scope,
        kind,
        branch,
        content: trimmed.into(),
        origin: MemoryOrigin::CliNote,
        source_harness: "cli".into(),
        source_session: None,
        anchor_commit: ws.head_sha.clone(),
        referenced_files: hygiene::sanitize_referenced_files(files),
        pinned: pin,
        now,
    };
    let out = em(st.upsert_memory(&input), "寫入記憶失敗")?;
    reg_touch(&dd, &ws, now)?;
    let (sc, kn) = (scope.as_str(), kind.as_str());
    println!(
        "已儲存 [mem:{}] scope={sc} kind={kn} pinned={pin}（已遮罩 {} 處敏感內容）",
        out.id, out.redacted_count
    );
    Ok(())
}

fn cmd_pin(id: i64, unpin: bool) -> Result<(), String> {
    let (dd, ws, mut st) = open_ws(OpenMode::Write, false)?;
    let now = config::now_unix_secs();
    if !em(st.set_pinned(id, !unpin, now), "更新釘選失敗")? {
        return Err(format!("找不到記憶 [mem:{id}]"));
    }
    reg_touch(&dd, &ws, now)?;
    let msg = if unpin {
        "已取消釘選"
    } else {
        "已釘選"
    };
    println!("{msg} [mem:{id}]");
    Ok(())
}

fn cmd_forget(id: i64) -> Result<(), String> {
    let (_, _, mut st) = open_ws(OpenMode::Write, false)?;
    if !em(st.forget_memory(id), "刪除記憶失敗")? {
        return Err(format!("找不到記憶 [mem:{id}]"));
    }
    println!("已刪除記憶 [mem:{id}]");
    Ok(())
}

fn check_qc(name: &str, r: Result<Vec<String>, StoreError>) -> Result<(), String> {
    let v = em(r, &format!("{name} 檢查失敗"))?;
    println!("{name} quick_check: {}", v.join(", "));
    if v.as_slice() != ["ok"] {
        return Err(format!("{name} PRAGMA quick_check 未通過"));
    }
    Ok(())
}

fn cmd_doctor(verify: bool) -> Result<(), String> {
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

fn cmd_gc(dry_run: bool, prune: bool) -> Result<(), String> {
    let m = if dry_run {
        OpenMode::Read
    } else {
        OpenMode::Write
    };
    let (dd, ws, mut st) = open_ws(m, false)?;
    let (cfg, now) = (Config::load_or_default(&dd), config::now_unix_secs());
    if !dry_run {
        reg_touch(&dd, &ws, now)?;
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

fn cmd_pause(off: bool) -> Result<(), String> {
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

fn cmd_hooks_print(shadow: bool) -> Result<(), String> {
    let esc = resolve_abs_bin().replace('\\', "\\\\").replace('"', "\\\"");
    let pfx = if shadow {
        "SESSION_MEMORY_INJECT=0 "
    } else {
        ""
    };
    print!(
        "\
# Claude Code (~/.claude/settings.json)
\"SessionStart\": [{{ \"matcher\": \"startup\", \"hooks\": [{{ \"type\": \"command\", \"command\": \"{pfx}{esc} hook claude start\", \"timeout\": 5 }}] }}],
\"Stop\": [{{ \"hooks\": [{{ \"type\": \"command\", \"command\": \"{esc} hook claude stop\", \"timeout\": 5 }}] }}]

# Claude Code MCP (~/.claude.json)
\"session-memory\": {{ \"command\": \"{esc}\", \"args\": [\"mcp\"] }}

# Codex CLI (~/.codex/hooks.json)
\"SessionStart\": [{{ \"hooks\": [{{ \"type\": \"command\", \"command\": \"{pfx}{esc} hook codex start\", \"timeout\": 5 }}] }}],
\"Stop\": [{{ \"hooks\": [{{ \"type\": \"command\", \"command\": \"{esc} hook codex stop\", \"timeout\": 5 }}] }}]

# Codex CLI MCP (~/.codex/config.toml)
[mcp_servers.session-memory]
command = \"{esc}\"
args = [\"mcp\"]

# Antigravity CLI (~/.gemini/config/hooks.json)
\"session-memory\": {{
  \"PreInvocation\": [{{ \"command\": \"{pfx}{esc} hook agy start\", \"timeout\": 5 }}],
  \"Stop\": [{{ \"command\": \"{esc} hook agy stop\", \"timeout\": 5 }}]
}}

# Antigravity CLI MCP (~/.gemini/config/mcp_config.json)
\"session-memory\": {{ \"command\": \"{esc}\", \"args\": [\"mcp\"] }}
"
    );
    Ok(())
}
