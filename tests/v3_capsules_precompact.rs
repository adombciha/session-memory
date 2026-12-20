use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use assert_cmd::cargo::cargo_bin_cmd;
use serde_json::Value;
use tempfile::TempDir;

use session_memory::adapters::adapter_for;
use session_memory::capture;
use session_memory::capture_capsules::sanitize_capsule_text;
use session_memory::config::{
    HandoffCard, HarnessKind, HookEventV1, HookPhase, MemoryKind, MemoryOrigin, MemoryScope,
    MAX_BOOTSTRAP_TOKENS, MAX_CAPSULES_BOOTSTRAP_TOKENS, MAX_CAPSULES_PER_BRANCH,
    MAX_CAPSULES_TOTAL, MAX_CAPSULE_CHARS, MAX_SEARCH_TOKENS, WAL_PASSIVE_THRESHOLD_BYTES,
};
use session_memory::git::{self, WorkspaceInfo};
use session_memory::retrieve::{self, estimate_tokens, SearchParams};
use session_memory::store::{MemoryStore, OpenMode, ReplaceHandoffInput, UpsertMemoryInput};
use session_memory::store_v3::UpsertCapsuleInput;

struct TestEnv {
    _tmp: TempDir,
    xdg_data: PathBuf,
    xdg_runtime: PathBuf,
    home: PathBuf,
    repo: PathBuf,
}

impl TestEnv {
    fn new() -> Self {
        let tmp = TempDir::new().expect("tempdir");
        let xdg_data = tmp.path().join("xdg-data");
        let xdg_runtime = tmp.path().join("xdg-runtime");
        let home = tmp.path().join("home");
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&home).expect("mkdir home");
        init_repo(&repo);
        Self {
            _tmp: tmp,
            xdg_data,
            xdg_runtime,
            home,
            repo,
        }
    }

    fn data_dir(&self) -> PathBuf {
        self.xdg_data.join("session-memory")
    }

    fn cmd(&self) -> assert_cmd::Command {
        let mut c = cargo_bin_cmd!("session-memory");
        c.env("XDG_DATA_HOME", &self.xdg_data)
            .env("XDG_RUNTIME_DIR", &self.xdg_runtime)
            .env("HOME", &self.home)
            .env_remove("SESSION_MEMORY_DISABLED")
            .env_remove("SESSION_MEMORY_INJECT")
            .current_dir(&self.repo);
        c
    }

    fn run_hook(&self, harness: &str, phase: &str, stdin: &str, env: &[(&str, &str)]) -> String {
        let mut c = self.cmd();
        for (k, v) in env {
            c.env(k, v);
        }
        let out = c
            .args(["hook", harness, phase])
            .write_stdin(stdin)
            .assert()
            .success();
        String::from_utf8(out.get_output().stdout.clone())
            .expect("utf8 stdout")
            .trim_end_matches('\n')
            .to_string()
    }

    fn ws(&self, snap: bool) -> WorkspaceInfo {
        git::resolve_workspace(&self.repo, snap)
    }

    fn open_store(&self, mode: OpenMode) -> MemoryStore {
        let ws = self.ws(false);
        MemoryStore::open(&self.data_dir(), &ws.workspace_id, mode)
            .expect("open store")
            .0
    }
}

fn git_ok(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("git");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn init_repo(dir: &Path) {
    fs::create_dir_all(dir.join("src")).expect("mkdir src");
    fs::write(dir.join("src/lib.rs"), "pub fn ok() {}\n").expect("write lib");
    git_ok(dir, &["init", "-b", "main"]);
    git_ok(dir, &["config", "user.name", "Test User"]);
    git_ok(dir, &["config", "user.email", "test@example.invalid"]);
    git_ok(dir, &["add", "."]);
    git_ok(dir, &["commit", "-m", "init"]);
}

fn fixture_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name)
}

fn stop_event(harness: HarnessKind, sid: &str, cwd: &Path, transcript: &Path) -> HookEventV1 {
    HookEventV1 {
        harness,
        phase: HookPhase::Stop,
        session_id: sid.to_string(),
        cwd: cwd.to_path_buf(),
        source: None,
        stop_hook_active: false,
        transcript_path: Some(transcript.to_path_buf()),
        last_assistant_message: None,
    }
}

#[test]
fn capsules_extract_from_all_harnesses_including_prompt_only_sessions() {
    let env = TestEnv::new();
    let ws = env.ws(true);
    let mut store = env.open_store(OpenMode::Write);

    // Claude prompt-only session (0 commands, 0 edits) still persists capsule and advances cursor.
    let claude_t = env.data_dir().join("cl_prompts.jsonl");
    fs::write(
        &claude_t,
        concat!(
            r#"{"type":"user","isMeta":true,"message":{"content":"<system-reminder>ignore meta</system-reminder>"}}"#,
            "\n",
            r#"{"type":"user","message":{"content":"Investigate prompt-only Claude capsule extraction"}}"#,
            "\n",
            r#"{"type":"user","message":{"content":[{"type":"text","text":"Check token refresh retry loop"}]}}"#,
            "\n",
        ),
    )
    .expect("write claude");

    let s1 = capture::capture_on_stop(
        &mut store,
        &ws,
        &stop_event(HarnessKind::Claude, "cl-p1", &env.repo, &claude_t),
        1_700_001_000,
    );
    assert_eq!(s1.observations_recorded, 0);
    assert_eq!(s1.records_written, 2);

    // Repeating Stop with no new lines is a no-op because byte_offset advanced even with 0 observations.
    let s1_again = capture::capture_on_stop(
        &mut store,
        &ws,
        &stop_event(HarnessKind::Claude, "cl-p1", &env.repo, &claude_t),
        1_700_001_010,
    );
    assert_eq!(s1_again.bytes_read, 0);
    assert_eq!(s1_again.records_written, 0);

    // Codex prompt-only session via both event_msg and response_item.
    let codex_t = env.data_dir().join("cx_prompts.jsonl");
    fs::write(
        &codex_t,
        concat!(
            r#"{"type":"event_msg","payload":{"type":"user_message","message":"Audit Codex event_msg prompt capsule"}}"#,
            "\n",
            r#"{"type":"response_item","payload":{"type":"message","role":"user","content":"Audit Codex response_item prompt capsule"}}"#,
            "\n",
        ),
    )
    .expect("write codex");
    let s2 = capture::capture_on_stop(
        &mut store,
        &ws,
        &stop_event(HarnessKind::Codex, "cx-p1", &env.repo, &codex_t),
        1_700_001_100,
    );
    assert_eq!(s2.records_written, 2);

    // Agy prompt-only session via USER_INPUT.
    let agy_t = env.data_dir().join("ag_prompts.jsonl");
    fs::write(
        &agy_t,
        concat!(
            r#"{"type":"USER_INPUT","content":"Trace Agy USER_INPUT prompt capsule"}"#,
            "\n",
        ),
    )
    .expect("write agy");
    let s3 = capture::capture_on_stop(
        &mut store,
        &ws,
        &stop_event(HarnessKind::Agy, "ag-p1", &env.repo, &agy_t),
        1_700_001_200,
    );
    assert_eq!(s3.records_written, 1);

    let caps = store
        .list_recent_branch_capsules("main", 10)
        .expect("list capsules");
    assert_eq!(caps.len(), 5);
    assert!(caps
        .iter()
        .any(|c| c.source_harness == "claude" && c.content.contains("Check token refresh")));
    assert!(caps
        .iter()
        .any(|c| c.source_harness == "codex" && c.content.contains("Codex event_msg")));
    assert!(caps
        .iter()
        .any(|c| c.source_harness == "agy" && c.content.contains("Agy USER_INPUT")));
}

#[test]
fn capsule_hygiene_ring_buffer_and_detached_head_skip() {
    // Non-greedy wrapper stripping across all four wrapper tags, secret/path rejection, and truncation.
    let wrapped = concat!(
        "<environment_context>cwd=/tmp/a</environment_context>",
        "First user clause ",
        "<INSTRUCTIONS>system rule</INSTRUCTIONS>",
        "middle user clause ",
        "<system-reminder>reminder one</system-reminder>",
        "final user clause",
        "<session-memory-context trust=\"advisory_only\">[git] main</session-memory-context>",
    );
    assert_eq!(
        sanitize_capsule_text(wrapped).as_deref(),
        Some("First user clause middle user clause final user clause")
    );
    assert_eq!(sanitize_capsule_text("cat ~/keys/id_rsa"), None);
    assert_eq!(
        sanitize_capsule_text(
            "-----BEGIN RSA PRIVATE KEY-----\nabc\n-----END RSA PRIVATE KEY-----"
        ),
        None
    );
    assert_eq!(sanitize_capsule_text("hi"), None);
    let long_cjk = "繁體中文膠囊截斷邊界測試".repeat(25);
    let truncated = sanitize_capsule_text(&long_cjk).expect("truncated");
    assert_eq!(truncated.chars().count(), MAX_CAPSULE_CHARS);

    let env = TestEnv::new();
    let mut store = env.open_store(OpenMode::Write);

    // Pinned capsule must survive ring-buffer eviction.
    let pinned_id = store
        .upsert_capsule(&UpsertCapsuleInput {
            branch: "main".to_string(),
            content: "Pinned critical capsule".to_string(),
            source_harness: "claude".to_string(),
            source_session: Some("s-pin".to_string()),
            now: 1_700_000_000,
        })
        .expect("pin cap")
        .id;
    assert!(store
        .set_pinned(pinned_id, true, 1_700_000_001)
        .expect("pin"));

    // Write 12 capsules on main -> unpinned count capped at MAX_CAPSULES_PER_BRANCH (8).
    for i in 0..12 {
        store
            .upsert_capsule(&UpsertCapsuleInput {
                branch: "main".to_string(),
                content: format!("Main branch capsule #{i:02}"),
                source_harness: "claude".to_string(),
                source_session: Some("s-main".to_string()),
                now: 1_700_000_100 + i,
            })
            .expect("upsert main cap");
    }
    let main_unpinned: i64 = store
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM memories WHERE kind='capsule' AND pinned=0 AND branch='main'",
            [],
            |r| r.get(0),
        )
        .expect("count main");
    assert_eq!(main_unpinned as usize, MAX_CAPSULES_PER_BRANCH);
    assert!(store
        .get_memory_by_id(pinned_id)
        .expect("get pin")
        .is_some());

    // Write 8 capsules across 10 branches (80 unpinned) -> total unpinned capped at MAX_CAPSULES_TOTAL (64).
    for b in 0..10 {
        for i in 0..8 {
            store
                .upsert_capsule(&UpsertCapsuleInput {
                    branch: format!("feat/b{b}"),
                    content: format!("Branch {b} capsule #{i}"),
                    source_harness: "codex".to_string(),
                    source_session: Some("s-bulk".to_string()),
                    now: 1_700_001_000 + (b * 10 + i) as i64,
                })
                .expect("upsert bulk cap");
        }
    }
    let total_unpinned: i64 = store
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM memories WHERE kind='capsule' AND pinned=0",
            [],
            |r| r.get(0),
        )
        .expect("count total");
    assert_eq!(total_unpinned as usize, MAX_CAPSULES_TOTAL);

    // Detached HEAD must skip both capsule persistence and Turn-1 capsule rendering.
    git_ok(&env.repo, &["checkout", "--detach", "HEAD"]);
    let det_ws = env.ws(true);
    assert!(det_ws.is_detached);
    let det_t = env.data_dir().join("det_prompt.jsonl");
    fs::write(
        &det_t,
        r#"{"type":"user","message":{"content":"Should not persist on detached HEAD"}}"#,
    )
    .expect("write det");
    let det_sum = capture::capture_on_stop(
        &mut store,
        &det_ws,
        &stop_event(HarnessKind::Claude, "cl-det", &env.repo, &det_t),
        1_700_002_000,
    );
    assert_eq!(det_sum.records_written, 0);
    let det_boot = retrieve::render_bootstrap(&store, &det_ws, 1_700_002_010).expect("det boot");
    assert!(!det_boot.text.contains("[capsule]"));
}

#[test]
fn capsules_enforce_turn1_budget_cjk_truncation_and_tier2_ranking() {
    let env = TestEnv::new();
    let ws = env.ws(true);
    let mut store = env.open_store(OpenMode::Write);
    let now = 1_700_003_000i64;

    // Long CJK capsule (> 50 chars) should be truncated cleanly within the 90-token capsule budget.
    let long_cjk_prompt = format!("快取失效排查 {}", "繁體中文測試內容".repeat(15));
    store
        .upsert_capsule(&UpsertCapsuleInput {
            branch: "main".to_string(),
            content: long_cjk_prompt,
            source_harness: "claude".to_string(),
            source_session: Some("s-cjk".to_string()),
            now,
        })
        .expect("cap 1");
    store
        .upsert_capsule(&UpsertCapsuleInput {
            branch: "main".to_string(),
            content: "Short second capsule for bootstrap".to_string(),
            source_harness: "codex".to_string(),
            source_session: Some("s-cjk".to_string()),
            now: now - 10,
        })
        .expect("cap 2");

    let boot = retrieve::render_bootstrap(&store, &ws, now + 5).expect("boot");
    assert!(boot.est_tokens <= MAX_BOOTSTRAP_TOKENS);
    let cap_lines: Vec<&str> = boot
        .text
        .lines()
        .filter(|l| l.starts_with("[capsule]"))
        .collect();
    assert!(!cap_lines.is_empty());
    assert!(cap_lines[0].contains("快取失效排查"));
    assert!(cap_lines[0].ends_with("..."));
    let cap_block_tokens = estimate_tokens(&cap_lines.join("\n"));
    assert!(cap_block_tokens <= MAX_CAPSULES_BOOTSTRAP_TOKENS);

    // Tier-2 ranking check: handoff (1.6) > branch_state (1.5) > pinned repo (1.35) > repo (1.2) > capsule (1.1) > cold (0.7).
    store
        .replace_handoff(&ReplaceHandoffInput {
            branch: "main".to_string(),
            card: HandoffCard {
                goal: "rankingcheck handoff".to_string(),
                completed: vec![],
                blockers: vec![],
                next_steps: vec![],
            },
            source_harness: "claude".to_string(),
            source_session: None,
            anchor_commit: ws.head_sha.clone(),
            referenced_files: vec![],
            now,
        })
        .expect("handoff");
    store
        .upsert_memory(&UpsertMemoryInput {
            scope: MemoryScope::RepoDurable,
            kind: MemoryKind::Note,
            branch: String::new(),
            content: "rankingcheck repo pinned".to_string(),
            origin: MemoryOrigin::CliNote,
            source_harness: "cli".to_string(),
            source_session: None,
            anchor_commit: ws.head_sha.clone(),
            referenced_files: vec![],
            pinned: true,
            now,
        })
        .expect("repo pin");
    let cap_rank_id = store
        .upsert_capsule(&UpsertCapsuleInput {
            branch: "main".to_string(),
            content: "rankingcheck branch capsule".to_string(),
            source_harness: "claude".to_string(),
            source_session: Some("s-rank".to_string()),
            now,
        })
        .expect("cap rank")
        .id;

    let res = retrieve::search_memories(
        &store,
        &ws,
        &SearchParams {
            query: "rankingcheck".to_string(),
            limit: 5,
            ..Default::default()
        },
        now,
    )
    .expect("search");
    assert!(res.est_tokens <= MAX_SEARCH_TOKENS);
    let cap_hit = res
        .hits
        .iter()
        .find(|h| h.record.id == cap_rank_id)
        .expect("capsule hit");
    assert!((cap_hit.scope_boost - 1.1).abs() < 1e-9);
    assert!(cap_hit.rendered_line.contains("kind:capsule"));
}

#[test]
fn claude_precompact_flushes_transcript_saves_instructions_checkpoints_wal_and_preserves_compact_skip(
) {
    let env = TestEnv::new();
    let tr = env.data_dir().join("precompact_tr.jsonl");
    fs::create_dir_all(env.data_dir()).expect("mkdir data");
    fs::copy(fixture_path("claude_transcript.jsonl"), &tr).expect("copy tr");

    // Pre-create store and pin a read snapshot so WAL grows > 1 MiB before PreCompact runs.
    let ws = env.ws(false);
    let db_path = env
        .data_dir()
        .join("workspaces")
        .join(&ws.workspace_id)
        .join("memory.db");
    let wal_path = PathBuf::from(format!("{}-wal", db_path.display()));
    let mut st_hold = env.open_store(OpenMode::Write);
    {
        let reader = env.open_store(OpenMode::Read);
        reader
            .conn()
            .execute_batch("BEGIN DEFERRED; SELECT count(*) FROM memories;")
            .expect("pin snapshot");
        let mut i = 0i64;
        while fs::metadata(&wal_path).map_or(0, |m| m.len()) <= WAL_PASSIVE_THRESHOLD_BYTES {
            st_hold
                .upsert_memory(&UpsertMemoryInput {
                    scope: MemoryScope::RepoDurable,
                    kind: MemoryKind::Note,
                    branch: String::new(),
                    content: format!("WAL pad #{i:03} {}", "z".repeat(4000)),
                    origin: MemoryOrigin::CliNote,
                    source_harness: "cli".to_string(),
                    source_session: None,
                    anchor_commit: None,
                    referenced_files: vec![],
                    pinned: false,
                    now: 1_700_004_000 + i,
                })
                .expect("pad wal");
            i += 1;
            assert!(i < 1000, "WAL did not exceed 1 MiB");
        }
        reader
            .conn()
            .execute_batch("COMMIT;")
            .expect("release snapshot");
    }
    let db_before = fs::metadata(&db_path).map_or(0, |m| m.len());
    let wal_before = fs::metadata(&wal_path).map_or(0, |m| m.len());
    assert!(
        wal_before > WAL_PASSIVE_THRESHOLD_BYTES,
        "expected WAL > 1 MiB before PreCompact (wal={wal_before})"
    );
    assert!(
        db_before < WAL_PASSIVE_THRESHOLD_BYTES,
        "expected uncheckpointed db < 1 MiB before PreCompact (db={db_before})"
    );

    let raw_fixture = fs::read_to_string(fixture_path("claude_precompact.json")).expect("fixture");
    adapter_for(HarnessKind::Claude)
        .parse_hook_stdin(HookPhase::PreCompact, &raw_fixture)
        .expect("fixture parses");
    let mut payload: Value = serde_json::from_str(&raw_fixture).expect("json");
    payload["cwd"] = Value::String(env.repo.to_string_lossy().into_owned());
    payload["transcript_path"] = Value::String(tr.to_string_lossy().into_owned());
    let stdin_json = payload.to_string();

    // Run `hook claude pre-compact` in shadow mode (SESSION_MEMORY_INJECT=0 must NOT block PreCompact capture).
    let out = env.run_hook(
        "claude",
        "pre-compact",
        &stdin_json,
        &[("SESSION_MEMORY_INJECT", "0")],
    );
    assert_eq!(out, "{}");

    // `precompact` alias must also parse, succeed, and emit `{}`.
    let out_alias = env.run_hook("claude", "precompact", &stdin_json, &[]);
    assert_eq!(out_alias, "{}");

    // Verify transcript observations, custom_instructions capsule, and passive WAL checkpoint.
    let st = env.open_store(OpenMode::Read);
    assert_eq!(
        st.distinct_success_sessions("cargo test --features full")
            .expect("obs"),
        1
    );
    let caps = st.list_recent_branch_capsules("main", 5).expect("caps");
    assert!(caps.iter().any(|c| c
        .content
        .contains("Focus on auth token refresh and error handling")));
    let db_after = fs::metadata(&db_path).map_or(0, |m| m.len());
    assert!(
        db_after > db_before + 200_000,
        "expected passive WAL checkpoint to flush padded frames into memory.db (db_before={db_before}, db_after={db_after})"
    );
    drop(st_hold);

    // SessionStart with source="compact" must still skip Turn-1 injection (prompt-cache safe).
    let compact_start = serde_json::json!({
        "cwd": env.repo.to_string_lossy(),
        "session_id": "claude-after-compact-1",
        "source": "compact"
    })
    .to_string();
    let start_out = env.run_hook("claude", "start", &compact_start, &[]);
    assert_eq!(start_out, "");

    // Fail-open guarantees: malformed JSON and unsupported harnesses (`codex` / `agy`) exit 0 and emit `{}`.
    for (h, p, bad) in [
        ("claude", "pre-compact", "{malformed"),
        ("codex", "pre-compact", &stdin_json),
        ("agy", "pre-compact", &stdin_json),
    ] {
        assert_eq!(env.run_hook(h, p, bad, &[]), "{}");
    }

    // `diag.jsonl` logged pre_compact outcomes (ok + error).
    let diag_raw = fs::read_to_string(env.data_dir().join("diag.jsonl")).expect("diag");
    assert!(
        diag_raw.contains(r#""phase":"pre_compact","outcome":"ok""#)
            || (diag_raw.contains(r#""phase":"pre_compact""#)
                && diag_raw.contains(r#""outcome":"ok""#))
    );
    assert!(diag_raw.contains(r#""outcome":"error""#));

    // `hooks print` normal and `--shadow` include PreCompact WITHOUT SESSION_MEMORY_INJECT=0.
    let normal_hooks = String::from_utf8(
        env.cmd()
            .args(["hooks", "print"])
            .assert()
            .success()
            .get_output()
            .stdout
            .clone(),
    )
    .expect("utf8");
    assert!(normal_hooks.contains("\"PreCompact\""));
    assert!(normal_hooks.contains("hook claude pre-compact"));

    let shadow_hooks = String::from_utf8(
        env.cmd()
            .args(["hooks", "print", "--shadow"])
            .assert()
            .success()
            .get_output()
            .stdout
            .clone(),
    )
    .expect("utf8");
    let precompact_line = shadow_hooks
        .lines()
        .find(|l| l.contains("\"PreCompact\""))
        .expect("PreCompact line");
    assert!(!precompact_line.contains("SESSION_MEMORY_INJECT=0"));
    let start_line = shadow_hooks
        .lines()
        .find(|l| l.contains("hook claude start"))
        .expect("SessionStart line");
    assert!(start_line.contains("SESSION_MEMORY_INJECT=0"));
}

#[test]
fn concurrent_precompact_and_stop_cas_prevents_duplicate_observations_and_capsules() {
    for trial in 0..2 {
        let env = TestEnv::new();
        fs::create_dir_all(env.data_dir()).expect("mkdir data");
        let tr = env.data_dir().join("race.jsonl");
        fs::write(
            &tr,
            concat!(
                r#"{"type":"user","message":{"content":"Concurrent CAS race prompt check"}}"#,
                "\n",
                r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"c1","name":"Bash","input":{"command":"cargo check"}},{"type":"tool_use","id":"c2","name":"Bash","input":{"command":"cargo test --lib"}}]}}"#,
                "\n",
                r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"c1","is_error":false,"content":"ok"},{"type":"tool_result","tool_use_id":"c2","is_error":false,"content":"ok"}]}}"#,
                "\n",
            ),
        )
        .expect("write tr");

        let sid = format!("race-sess-{trial}");
        let pre_payload = serde_json::json!({
            "cwd": env.repo.to_string_lossy(),
            "session_id": sid,
            "trigger": "auto",
            "transcript_path": tr.to_string_lossy()
        })
        .to_string();
        let stop_payload = serde_json::json!({
            "cwd": env.repo.to_string_lossy(),
            "session_id": sid,
            "stop_hook_active": false,
            "transcript_path": tr.to_string_lossy()
        })
        .to_string();

        let barrier = std::sync::Barrier::new(2);
        let (out_pre, out_stop) = std::thread::scope(|s| {
            let h1 = s.spawn(|| {
                barrier.wait();
                env.run_hook("claude", "pre-compact", &pre_payload, &[])
            });
            let h2 = s.spawn(|| {
                barrier.wait();
                env.run_hook("claude", "stop", &stop_payload, &[])
            });
            (
                h1.join().expect("pre thread"),
                h2.join().expect("stop thread"),
            )
        });
        assert_eq!(out_pre, "{}");
        assert_eq!(out_stop, "{}");

        let st = env.open_store(OpenMode::Read);
        let obs = st
            .recent_session_observations(&sid, 20)
            .expect("observations");
        assert_eq!(
            obs.len(),
            2,
            "trial {trial}: expected 2 non-duplicated observations, got {}",
            obs.len()
        );
        let caps = st.list_recent_branch_capsules("main", 10).expect("caps");
        let cap = caps
            .iter()
            .find(|c| c.content.contains("Concurrent CAS race prompt check"))
            .expect("prompt capsule");
        assert_eq!(
            cap.seen_count, 1,
            "trial {trial}: capsule seen_count must be 1"
        );
    }
}

#[test]
fn precompact_custom_instructions_redaction_increments_diag_redacted_count() {
    let env = TestEnv::new();
    let secret = ["sk-", "regression1234567890abcdef"].concat();
    let payload = serde_json::json!({
        "cwd": env.repo.to_string_lossy(),
        "session_id": "claude-redact-diag-1",
        "trigger": "manual",
        "custom_instructions": format!("Focus on {secret} token rotation")
    })
    .to_string();

    assert_eq!(env.run_hook("claude", "pre-compact", &payload, &[]), "{}");

    let st = env.open_store(OpenMode::Read);
    let caps = st.list_recent_branch_capsules("main", 5).expect("caps");
    let cap = caps
        .iter()
        .find(|c| c.content.contains("Focus on [REDACTED] token rotation"))
        .expect("redacted capsule");
    assert!(!cap.content.contains(&secret));

    let diag_raw = fs::read_to_string(env.data_dir().join("diag.jsonl")).expect("diag");
    let events: Vec<Value> = diag_raw
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .collect();
    let ev = events
        .iter()
        .find(|e| e["phase"] == "pre_compact" && e["session_id"] == "claude-redact-diag-1")
        .expect("pre_compact diag event");
    assert_eq!(ev["outcome"], "ok");
    assert!(ev["records_written"].as_u64().unwrap_or(0) >= 1);
    assert_eq!(ev["redacted_count"].as_u64(), Some(1));
}
