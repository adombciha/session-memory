use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Component, Path};
use std::time::Instant;

#[path = "capture_parsers.rs"]
mod parsers;
pub(crate) use parsers::RawPromptEvent;

use crate::config::{
    HarnessKind, HookEventV1, MemoryKind, MemoryOrigin, MemoryRecord, MemoryScope,
    MAX_BRANCH_ACTIVITY_TOKENS, MAX_CAPTURE_READ_BYTES, MAX_CATCHUP_SESSIONS,
    MAX_HANDOFF_BOOTSTRAP_TOKENS,
};
use crate::git::WorkspaceInfo;
use crate::hygiene;
use crate::store::{MemoryStore, StoreError, UpsertMemoryInput};
use crate::store_capture::{CommandObservationInput, StoredObservation};

const CATCHUP_LOOKBACK_SECS: i64 = 7 * 86_400;
const CATCHUP_TIME_BUDGET_MS: u128 = 100;
const MANUAL_HANDOFF_SUPPRESS_SECS: i64 = 300;
const MAX_CMD_CHARS: usize = 260;
const MAX_STDERR_SIG_CHARS: usize = 140;
const MAX_SNAPSHOT_FILES: usize = 5;
const ERROR_FIX_TURN_WINDOW: i64 = 5;
const RECENT_OBS_LIMIT: usize = 40;

const TRIVIAL_CMDS: &[&str] = &[
    "ls", "ll", "pwd", "cd", "cat", "head", "tail", "echo", "printf", "wc", "which", "type",
    "find", "fd", "rg", "grep", "tree", "stat", "file", "env", "printenv", "ps", "pgrep", "ss",
    "free", "df", "du", "date", "uname", "whoami", "true", "false",
];

const TRIVIAL_GIT_SUBCMDS: &[&str] = &[
    "status",
    "diff",
    "log",
    "show",
    "branch",
    "rev-parse",
    "remote",
    "config",
];

const MULTI_SUBCMD_TOOLS: &[&str] = &[
    "cargo", "npm", "pnpm", "yarn", "go", "git", "docker", "python", "python3", "uv", "pytest",
];

const NOTABLE_TOOLS: &[&str] = &[
    "cargo", "rustc", "pytest", "npm", "pnpm", "yarn", "npx", "make", "cmake", "ninja", "go",
    "ruff", "mypy", "eslint", "tsc", "vitest", "jest", "docker", "python", "python3", "uv", "pip",
    "pip3", "poetry", "dotnet", "gradle", "mvn", "bazel",
];

const TYPO_SIGNATURES: &[&str] = &[
    "command not found",
    "syntax error near unexpected token",
    "usage:",
];

/// Summary counts returned from incremental transcript capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CaptureSummary {
    pub observations_recorded: usize,
    pub records_written: usize,
    pub redacted_count: usize,
    pub habits_promoted: usize,
    pub gotchas_recorded: usize,
    pub branch_snapshots_updated: usize,
    pub bytes_read: u64,
}

impl CaptureSummary {
    fn merge(&mut self, other: Self) {
        self.observations_recorded += other.observations_recorded;
        self.records_written += other.records_written;
        self.redacted_count += other.redacted_count;
        self.habits_promoted += other.habits_promoted;
        self.gotchas_recorded += other.gotchas_recorded;
        self.branch_snapshots_updated += other.branch_snapshots_updated;
        self.bytes_read += other.bytes_read;
    }
}

/// Fail-open helper run during `Stop` hooks to capture transcripts and perform maintenance.
pub fn run_stop_capture_and_maintenance(
    store: &mut MemoryStore,
    ws: &WorkspaceInfo,
    ev: &HookEventV1,
    local_branches: Option<&HashSet<String>>,
    grace_days: u64,
    now: i64,
) -> Result<CaptureSummary, StoreError> {
    let summary = capture_on_stop(store, ws, ev, now);
    store.run_stop_maintenance(ws.is_git, local_branches, grace_days, now)?;
    Ok(summary)
}

/// Fail-open helper run during Claude `PreCompact` hooks to flush transcripts, persist any
/// explicit compaction instructions as a capsule, and run a passive WAL checkpoint.
pub fn run_precompact_capture_and_maintenance(
    store: &mut MemoryStore,
    ws: &WorkspaceInfo,
    ev: &HookEventV1,
    now: i64,
) -> Result<CaptureSummary, StoreError> {
    let mut summary = capture_on_stop(store, ws, ev, now);
    if !ws.is_detached && !is_forbidden_root(ws) {
        if let Some(instructions) = ev.last_assistant_message.as_deref() {
            if let Some((clean, red_count)) =
                crate::capture_capsules::sanitize_capsule_with_count(instructions)
            {
                let out = store.upsert_capsule(&crate::store_v3::UpsertCapsuleInput {
                    branch: ws.branch.clone(),
                    content: clean,
                    source_harness: ev.harness.as_str().to_string(),
                    source_session: Some(ev.session_id.clone()),
                    now,
                })?;
                summary.records_written += 1;
                summary.redacted_count += red_count.max(out.redacted_count);
            }
        }
    }
    store.checkpoint_wal_passive_if_needed()?;
    Ok(summary)
}

/// Select, format, and append `[branch]` or `[activity]` to bootstrap buffers if within budget.
#[allow(clippy::too_many_arguments)]
pub(crate) fn push_branch_activity_line(
    store: &MemoryStore,
    branch: &str,
    handoff: Option<&MemoryRecord>,
    now: i64,
    close: &str,
    lines: &mut Vec<String>,
    record_ids: &mut Vec<i64>,
    scores: &mut Vec<f64>,
    truncate: impl Fn(&str, &str, usize) -> Option<String>,
    estimate: impl Fn(&str) -> usize,
) -> Result<(), StoreError> {
    let Some(bs) = store.get_active_branch_state(branch)? else {
        return Ok(());
    };
    let Some((tag, budget)) = branch_activity_slot(handoff, &bs) else {
        return Ok(());
    };
    let age = crate::config::format_age(now, bs.updated_at);
    let src = hygiene::escape_delimiters(&bs.source_harness);
    let pfx = format!("{tag} [mem:{} scope:branch age:{age} src:{src}] ", bs.id);
    let body = hygiene::escape_delimiters(bs.content.trim());
    if let Some(bl) = truncate(&pfx, &body, budget) {
        if estimate(&format!("{}\n{bl}\n{close}", lines.join("\n")))
            <= crate::config::MAX_BOOTSTRAP_TOKENS
        {
            lines.push(bl);
            record_ids.push(bs.id);
            scores.push(1.0);
        }
    }
    Ok(())
}

/// Select the `[branch]` or `[activity]` tag and token budget for Turn-1 bootstrap.
pub fn branch_activity_slot(
    handoff: Option<&MemoryRecord>,
    branch_state: &MemoryRecord,
) -> Option<(&'static str, usize)> {
    match handoff {
        None => Some(("[branch]", MAX_HANDOFF_BOOTSTRAP_TOKENS)),
        Some(h)
            if branch_state.origin == MemoryOrigin::Telemetry
                && branch_state.updated_at > h.updated_at
                && branch_state.source_session != h.source_session =>
        {
            Some(("[activity]", MAX_BRANCH_ACTIVITY_TOKENS))
        }
        Some(_) => None,
    }
}

/// Fail-open incremental transcript capture executed during `Stop` hooks.
pub fn capture_on_stop(
    store: &mut MemoryStore,
    ws: &WorkspaceInfo,
    ev: &HookEventV1,
    now: i64,
) -> CaptureSummary {
    if is_forbidden_root(ws) {
        return CaptureSummary::default();
    }
    let started = Instant::now();
    let mut total = CaptureSummary::default();

    if let Some(tp) = ev.transcript_path.as_deref() {
        if let Ok(s) = process_session(store, ws, ev.harness, &ev.session_id, tp, now) {
            total.merge(s);
        }
    }

    if started.elapsed().as_millis() < CATCHUP_TIME_BUDGET_MS {
        let catchup = catchup_recent_sessions_with_budget(
            store,
            ws,
            Some((ev.harness, ev.session_id.as_str())),
            now,
            started,
        );
        total.merge(catchup);
    }
    total
}

/// Catch up recent sessions whose transcripts grew without a trailing `Stop` hook.
pub fn catchup_recent_sessions(
    store: &mut MemoryStore,
    ws: &WorkspaceInfo,
    exclude: Option<(HarnessKind, &str)>,
    now: i64,
) -> CaptureSummary {
    if is_forbidden_root(ws) {
        return CaptureSummary::default();
    }
    catchup_recent_sessions_with_budget(store, ws, exclude, now, Instant::now())
}

fn catchup_recent_sessions_with_budget(
    store: &mut MemoryStore,
    ws: &WorkspaceInfo,
    exclude: Option<(HarnessKind, &str)>,
    now: i64,
    started: Instant,
) -> CaptureSummary {
    let mut total = CaptureSummary::default();
    let min_seen = now.saturating_sub(CATCHUP_LOOKBACK_SECS);
    let Ok(cursors) =
        store.list_recent_cursors_with_transcript(exclude, min_seen, MAX_CATCHUP_SESSIONS)
    else {
        return total;
    };

    for cursor in cursors {
        if started.elapsed().as_millis() >= CATCHUP_TIME_BUDGET_MS {
            break;
        }
        let Some(tp) = cursor.transcript_path.as_deref() else {
            continue;
        };
        let file_len = match fs::metadata(tp) {
            Ok(m) if m.is_file() => m.len(),
            _ => continue,
        };
        if file_len == cursor.byte_offset {
            continue;
        }
        if let Ok(s) = process_session(store, ws, cursor.harness, &cursor.session_id, tp, now) {
            total.merge(s);
        }
    }
    total
}

fn process_session(
    store: &mut MemoryStore,
    ws: &WorkspaceInfo,
    harness: HarnessKind,
    session_id: &str,
    transcript_path: &Path,
    now: i64,
) -> Result<CaptureSummary, StoreError> {
    if store.schema_version()? < 2 {
        return Ok(CaptureSummary::default());
    }
    let prev_offset = store
        .get_session_cursor(harness, session_id)?
        .map_or(0, |c| c.byte_offset);
    let Some((chunk, next_offset)) = read_jsonl_delta(transcript_path, prev_offset) else {
        return Ok(CaptureSummary::default());
    };
    let mut summary = CaptureSummary {
        bytes_read: chunk.len() as u64,
        ..Default::default()
    };

    let parsed = match harness {
        HarnessKind::Claude => parsers::parse_claude_lines(&chunk),
        HarnessKind::Codex => parsers::parse_codex_lines(&chunk),
        HarnessKind::Agy => parsers::parse_agy_lines(&chunk),
    };

    let mut clean_edited = Vec::new();
    let mut seen_files = HashSet::new();
    for raw_file in &parsed.edited_files {
        if let Some(norm) = normalize_workspace_file(ws, raw_file) {
            if seen_files.insert(norm.clone()) {
                clean_edited.push(norm);
            }
        }
    }

    let mut new_obs = Vec::new();
    let mut last_passing_notable: Option<String> = None;
    for raw_ev in &parsed.events {
        let Some((cmd_norm, base_cmd, red_cmd)) = sanitize_command(ws, &raw_ev.command) else {
            continue;
        };
        summary.redacted_count += red_cmd;
        if is_trivial_command(&cmd_norm, &base_cmd) {
            continue;
        }
        let stderr_sig = if raw_ev.exit_code != 0 {
            let (sig, red_err) = normalize_stderr_sig(ws, &raw_ev.output);
            summary.redacted_count += red_err;
            sig
        } else {
            None
        };
        let mut ev_files = Vec::new();
        let mut seen_ev = HashSet::new();
        for f in &raw_ev.edited_files {
            if let Some(norm) = normalize_workspace_file(ws, f) {
                if seen_ev.insert(norm.clone()) {
                    ev_files.push(norm);
                }
            }
        }
        if raw_ev.exit_code == 0 && is_notable_tool(&base_cmd) {
            last_passing_notable = Some(cmd_norm.clone());
        }
        new_obs.push(CommandObservationInput {
            cmd_norm,
            base_cmd,
            exit_code: raw_ev.exit_code,
            stderr_sig,
            edited_files: ev_files,
            branch: ws.branch.clone(),
            harness: harness.as_str().to_string(),
            session_id: session_id.to_string(),
            turn_seq: raw_ev.turn_seq,
            ts: now,
        });
    }

    let Some((obs_count, prior_obs)) = store.claim_cursor_and_record_observations(
        harness,
        session_id,
        Some(transcript_path),
        prev_offset,
        next_offset,
        &new_obs,
        RECENT_OBS_LIMIT,
        now,
    )?
    else {
        return Ok(CaptureSummary::default());
    };
    summary.observations_recorded = obs_count;

    if !new_obs.is_empty() {
        let mut all_obs = prior_obs;
        let start_idx = all_obs.len();
        for o in &new_obs {
            all_obs.push(StoredObservation {
                id: 0,
                cmd_norm: o.cmd_norm.clone(),
                base_cmd: o.base_cmd.clone(),
                exit_code: o.exit_code,
                stderr_sig: o.stderr_sig.clone(),
                edited_files: o.edited_files.clone(),
                branch: o.branch.clone(),
                harness: o.harness.clone(),
                session_id: o.session_id.clone(),
                turn_seq: o.turn_seq,
                ts: o.ts,
            });
        }

        let mut promoted_cmds = HashSet::new();
        let mut gotcha_keys = HashSet::new();
        for idx in start_idx..all_obs.len() {
            let cur = &all_obs[idx];
            if cur.exit_code != 0 {
                continue;
            }
            if is_notable_tool(&cur.base_cmd)
                && promoted_cmds.insert(cur.cmd_norm.clone())
                && store.distinct_success_sessions(&cur.cmd_norm)? >= 2
            {
                let text = format!("Verified command: `{}`", cur.cmd_norm);
                let out = store.upsert_memory(&UpsertMemoryInput {
                    scope: MemoryScope::RepoDurable,
                    kind: MemoryKind::Habit,
                    branch: String::new(),
                    content: text,
                    origin: MemoryOrigin::Telemetry,
                    source_harness: harness.as_str().to_string(),
                    source_session: Some(session_id.to_string()),
                    anchor_commit: None,
                    referenced_files: Vec::new(),
                    pinned: false,
                    now,
                })?;
                summary.records_written += 1;
                summary.habits_promoted += 1;
                summary.redacted_count += out.redacted_count;
            }

            if let Some((fail, files_between)) = find_matching_failure(&all_obs[..idx], cur) {
                let sig = fail.stderr_sig.as_deref().unwrap_or("error");
                let key = (cur.base_cmd.clone(), sig.to_string(), cur.cmd_norm.clone());
                if gotcha_keys.insert(key) {
                    let content = format!(
                        "Fix for `{}` error ({sig}): use `{}`",
                        cur.base_cmd, cur.cmd_norm
                    );
                    let out = store.upsert_memory(&UpsertMemoryInput {
                        scope: MemoryScope::RepoDurable,
                        kind: MemoryKind::Gotcha,
                        branch: String::new(),
                        content,
                        origin: MemoryOrigin::Telemetry,
                        source_harness: harness.as_str().to_string(),
                        source_session: Some(session_id.to_string()),
                        anchor_commit: ws.head_sha.clone(),
                        referenced_files: files_between,
                        pinned: false,
                        now,
                    })?;
                    summary.records_written += 1;
                    summary.gotchas_recorded += 1;
                    summary.redacted_count += out.redacted_count;
                }
            }
        }
    }

    if !ws.is_detached && (!clean_edited.is_empty() || last_passing_notable.is_some()) {
        let suppress = store.has_fresher_manual_handoff(
            &ws.branch,
            session_id,
            now.saturating_sub(MANUAL_HANDOFF_SUPPRESS_SECS),
        )?;
        if !suppress {
            let text =
                format_branch_snapshot(harness, &clean_edited, last_passing_notable.as_deref());
            let files: Vec<String> = clean_edited
                .iter()
                .take(MAX_SNAPSHOT_FILES)
                .cloned()
                .collect();
            let out = store.replace_auto_branch_snapshot(
                &ws.branch,
                &text,
                harness.as_str(),
                session_id,
                ws.head_sha.as_deref(),
                &files,
                now,
            )?;
            summary.records_written += 1;
            summary.branch_snapshots_updated += 1;
            summary.redacted_count += out.redacted_count;
        }
    }

    let (cap_written, cap_redacted) = crate::capture_capsules::persist_session_capsules(
        store,
        ws,
        harness,
        session_id,
        &parsed.prompts,
        now,
    )?;
    summary.records_written += cap_written;
    summary.redacted_count += cap_redacted;

    Ok(summary)
}

fn find_matching_failure<'a>(
    prior: &'a [StoredObservation],
    fix: &StoredObservation,
) -> Option<(&'a StoredObservation, Vec<String>)> {
    let mut edited_between = Vec::new();
    let mut seen = HashSet::new();
    for f in &fix.edited_files {
        if seen.insert(f.clone()) {
            edited_between.push(f.clone());
        }
    }
    for prev in prior.iter().rev() {
        if fix.turn_seq.saturating_sub(prev.turn_seq) > ERROR_FIX_TURN_WINDOW {
            break;
        }
        for f in &prev.edited_files {
            if seen.insert(f.clone()) {
                edited_between.push(f.clone());
            }
        }
        if prev.exit_code != 0 && prev.base_cmd == fix.base_cmd && prev.stderr_sig.is_some() {
            let cmd_changed = prev.cmd_norm != fix.cmd_norm;
            if cmd_changed || !edited_between.is_empty() {
                edited_between.truncate(MAX_SNAPSHOT_FILES);
                return Some((prev, edited_between));
            }
        }
    }
    None
}

fn format_branch_snapshot(
    harness: HarnessKind,
    edited: &[String],
    last_passing_cmd: Option<&str>,
) -> String {
    let mut parts = Vec::new();
    if !edited.is_empty() {
        let shown: Vec<&str> = edited
            .iter()
            .take(MAX_SNAPSHOT_FILES)
            .map(String::as_str)
            .collect();
        parts.push(format!("edited {}", shown.join(", ")));
    }
    if let Some(cmd) = last_passing_cmd {
        parts.push(format!("verified `{cmd}`"));
    }
    format!("Auto-captured ({}): {}", harness.as_str(), parts.join("; "))
}

/// Read newly appended complete JSONL lines bounded to `MAX_CAPTURE_READ_BYTES`.
fn read_jsonl_delta(path: &Path, prev_offset: u64) -> Option<(Vec<u8>, u64)> {
    let mut file = File::open(path).ok()?;
    let file_len = file.metadata().ok()?.len();
    let mut start = if file_len < prev_offset {
        0
    } else {
        prev_offset
    };
    if file_len == start {
        return None;
    }

    let mut dropped_partial_head = false;
    if file_len - start > MAX_CAPTURE_READ_BYTES {
        start = file_len - MAX_CAPTURE_READ_BYTES;
        dropped_partial_head = start > 0;
    }
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::with_capacity((file_len - start) as usize);
    file.read_to_end(&mut buf).ok()?;

    let last_nl = buf.iter().rposition(|&b| b == b'\n')?;
    let next_offset = start + (last_nl as u64) + 1;
    let slice_start = if dropped_partial_head {
        buf.iter()
            .position(|&b| b == b'\n')
            .map_or(buf.len(), |p| p + 1)
    } else {
        0
    };
    if slice_start > last_nl + 1 {
        return None;
    }
    Some((buf[slice_start..=last_nl].to_vec(), next_offset))
}

fn normalize_workspace_file(ws: &WorkspaceInfo, raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || hygiene::is_sensitive_path(trimmed) {
        return None;
    }
    let path = Path::new(trimmed);
    let rel = if path.is_absolute() {
        path.strip_prefix(&ws.canon_cwd)
            .or_else(|_| path.strip_prefix(&ws.main_root))
            .ok()?
    } else {
        path
    };
    if rel
        .components()
        .any(|c| matches!(c, Component::ParentDir | Component::RootDir))
    {
        return None;
    }
    let norm = rel.to_string_lossy().replace('\\', "/");
    if norm.is_empty() || norm == "." || hygiene::is_sensitive_path(&norm) {
        return None;
    }
    Some(norm)
}

fn sanitize_command(ws: &WorkspaceInfo, raw: &str) -> Option<(String, String, usize)> {
    let mut cmd = raw.trim().replace(['\r', '\n'], " ");
    if cmd.is_empty() || cmd.contains("<<") || cmd.chars().count() > MAX_CMD_CHARS {
        return None;
    }
    // Strip chained leading `cd <dir> && ` prefixes so commands normalize consistently across shells.
    while let Some(rest) = cmd.strip_prefix("cd ") {
        let Some((_, after)) = rest.split_once("&&") else {
            break;
        };
        cmd = after.trim().to_string();
    }
    for root in [
        ws.canon_cwd.to_string_lossy(),
        ws.main_root.to_string_lossy(),
    ] {
        if !root.is_empty() && root != "/" {
            cmd = cmd.replace(root.as_ref(), ".");
        }
    }
    let (clean, redacted) = hygiene::sanitize_content(&cmd);
    if clean.contains("[REDACTED_PATH]") || clean.contains("[REDACTED PRIVATE KEY]") {
        return None;
    }
    let norm: String = clean.split_whitespace().collect::<Vec<_>>().join(" ");
    if norm.is_empty() {
        return None;
    }
    let base = extract_base_cmd(&norm)?;
    Some((norm, base, redacted))
}

fn extract_base_cmd(cmd_norm: &str) -> Option<String> {
    let mut tokens = cmd_norm.split_whitespace();
    let mut exe_tok = None;
    for tok in tokens.by_ref() {
        if tok == "env" || (tok.contains('=') && !tok.starts_with('-')) {
            continue;
        }
        exe_tok = Some(tok);
        break;
    }
    let exe_raw = exe_tok?;
    let exe = exe_raw
        .rsplit('/')
        .next()
        .unwrap_or(exe_raw)
        .to_ascii_lowercase();
    if MULTI_SUBCMD_TOOLS.contains(&exe.as_str()) {
        if let Some(sub) = tokens.find(|t| !t.starts_with('-')) {
            return Some(format!("{exe} {}", sub.to_ascii_lowercase()));
        }
    }
    Some(exe)
}

fn is_trivial_command(cmd_norm: &str, base_cmd: &str) -> bool {
    let first = base_cmd.split_whitespace().next().unwrap_or("");
    if TRIVIAL_CMDS.contains(&first) {
        return true;
    }
    if first == "git" {
        if let Some(sub) = base_cmd.split_whitespace().nth(1) {
            if TRIVIAL_GIT_SUBCMDS.contains(&sub) {
                return true;
            }
        }
    }
    cmd_norm.starts_with("session-memory ")
}

fn is_notable_tool(base_cmd: &str) -> bool {
    let first = base_cmd.split_whitespace().next().unwrap_or("");
    NOTABLE_TOOLS.contains(&first)
}

fn normalize_stderr_sig(ws: &WorkspaceInfo, output: &str) -> (Option<String>, usize) {
    let lower_all = output.to_ascii_lowercase();
    if TYPO_SIGNATURES.iter().any(|p| lower_all.contains(p)) {
        return (None, 0);
    }
    let stripped = strip_ansi(output);
    let picked = stripped
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .find(|l| {
            let ll = l.to_ascii_lowercase();
            ll.contains("error")
                || ll.contains("failed")
                || ll.contains("panic")
                || ll.contains("exception")
                || ll.contains("cannot ")
        })
        .or_else(|| stripped.lines().map(str::trim).find(|l| !l.is_empty()));
    let Some(line) = picked else {
        return (None, 0);
    };
    let mut cleaned = line.to_string();
    for root in [
        ws.canon_cwd.to_string_lossy(),
        ws.main_root.to_string_lossy(),
    ] {
        if !root.is_empty() && root != "/" {
            cleaned = cleaned.replace(root.as_ref(), ".");
        }
    }
    let (sanitized, redacted) = hygiene::sanitize_content(&cleaned);
    let sig = hygiene::truncate_utf8_chars(sanitized.trim(), MAX_STDERR_SIG_CHARS);
    if sig.is_empty() {
        (None, redacted)
    } else {
        (Some(sig), redacted)
    }
}

fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' && chars.peek() == Some(&'[') {
            let _ = chars.next();
            for next in chars.by_ref() {
                if next.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(ch);
        }
    }
    out
}

pub(crate) fn is_forbidden_root(ws: &WorkspaceInfo) -> bool {
    let canon = |p: &Path| fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let (mr, cwd, root) = (canon(&ws.main_root), canon(&ws.canon_cwd), Path::new("/"));
    let home = dirs::home_dir().map(|p| canon(&p));
    mr == root || cwd == root || home.is_some_and(|h| mr == h || cwd == h)
}
