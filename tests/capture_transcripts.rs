use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use rusqlite::Connection;
use tempfile::TempDir;

use session_memory::capture;
use session_memory::config::{
    HandoffCard, HarnessKind, HookEventV1, HookPhase, MemoryKind, MemoryOrigin, MemoryScope,
    MAX_BOOTSTRAP_TOKENS, MAX_CAPTURE_READ_BYTES,
};
use session_memory::git::{self, WorkspaceInfo};
use session_memory::retrieve;
use session_memory::store::{MemoryStore, OpenMode, ReplaceHandoffInput};

fn fixture_file(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name)
}

fn git_ok(dir: &Path, args: &[&str]) {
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
}

fn init_repo(dir: &Path) -> WorkspaceInfo {
    fs::create_dir_all(dir.join("src")).expect("mkdir src");
    fs::write(dir.join("src/lib.rs"), "pub fn ok() {}\n").expect("write lib");
    git_ok(dir, &["init", "-b", "main"]);
    git_ok(dir, &["config", "user.name", "Test User"]);
    git_ok(dir, &["config", "user.email", "test@example.invalid"]);
    git_ok(dir, &["add", "."]);
    git_ok(dir, &["commit", "-m", "init"]);
    git::resolve_workspace(dir, true)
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
fn v1_to_v2_migration_preserves_rows_ids_and_fts5_and_read_mode_stays_readonly() {
    let tmp = TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("memory.db");
    fs::copy(fixture_file("v1_populated.sqlite"), &db_path).expect("copy v1");

    let (before_count, before_ids): (i64, Vec<i64>) = {
        let conn = Connection::open(&db_path).expect("raw open");
        let cnt: i64 = conn
            .query_row("SELECT count(*) FROM memories", [], |r| r.get(0))
            .expect("count");
        let mut stmt = conn
            .prepare("SELECT id FROM memories ORDER BY id ASC")
            .expect("ids");
        let ids = stmt
            .query_map([], |r| r.get(0))
            .expect("map")
            .collect::<Result<Vec<_>, _>>()
            .expect("collect");
        (cnt, ids)
    };

    // OpenMode::Read must NOT mutate user_version on an unmigrated v1 DB.
    {
        let (ro, _) =
            MemoryStore::open_at(&db_path, None, "ws_mig", OpenMode::Read).expect("open ro");
        assert_eq!(ro.schema_version().expect("ver ro"), 1);
    }

    // OpenMode::Write migrates atomically to v3 while preserving exact row IDs and FTS5.
    let (rw, created) =
        MemoryStore::open_at(&db_path, None, "ws_mig", OpenMode::Write).expect("open rw");
    assert!(!created);
    assert_eq!(rw.schema_version().expect("ver rw"), 3);
    assert_eq!(rw.quick_check().expect("qc"), vec!["ok"]);

    let after_count: i64 = rw
        .conn()
        .query_row("SELECT count(*) FROM memories", [], |r| r.get(0))
        .expect("after count");
    assert_eq!(after_count, before_count);

    let mut stmt = rw
        .conn()
        .prepare("SELECT id FROM memories ORDER BY id ASC")
        .expect("after ids");
    let after_ids = stmt
        .query_map([], |r| r.get::<_, i64>(0))
        .expect("map")
        .collect::<Result<Vec<_>, _>>()
        .expect("collect");
    assert_eq!(after_ids, before_ids);

    let ws = WorkspaceInfo {
        canon_cwd: tmp.path().to_path_buf(),
        main_root: tmp.path().to_path_buf(),
        workspace_id: "ws_mig".to_string(),
        branch: "feat/demo".to_string(),
        head_sha: Some("abc1234".to_string()),
        is_git: true,
        is_detached: false,
        dirty_count: 0,
        dirty_paths: vec![],
        recent_subjects: vec![],
    };
    let hits = retrieve::search_memories(
        &rw,
        &ws,
        &retrieve::SearchParams {
            query: "fsmonitor".to_string(),
            ..Default::default()
        },
        1_700_000_000,
    )
    .expect("search");
    assert!(!hits.hits.is_empty());
}

#[test]
fn claude_stop_captures_habits_gotchas_and_auto_branch_snapshot() {
    let data = TempDir::new().expect("data");
    let repo = TempDir::new().expect("repo");
    let ws = init_repo(repo.path());
    let (mut store, _) =
        MemoryStore::open(data.path(), &ws.workspace_id, OpenMode::Write).expect("st");
    let t1 = repo.path().join("claude_s1.jsonl");
    fs::copy(fixture_file("claude_transcript.jsonl"), &t1).expect("copy claude");

    let s1 = capture::capture_on_stop(
        &mut store,
        &ws,
        &stop_event(HarnessKind::Claude, "cl-s1", repo.path(), &t1),
        1_700_000_100,
    );
    assert_eq!(s1.observations_recorded, 2);
    assert_eq!(s1.gotchas_recorded, 1);
    assert_eq!(s1.habits_promoted, 0);
    assert_eq!(s1.branch_snapshots_updated, 1);

    // Sidechain command must have been ignored completely.
    assert_eq!(
        store
            .distinct_success_sessions("cargo test --ignored")
            .expect("sc"),
        0
    );

    // Repeating Stop with no new lines must be a no-op (incremental byte_offset cursor).
    let s1_again = capture::capture_on_stop(
        &mut store,
        &ws,
        &stop_event(HarnessKind::Claude, "cl-s1", repo.path(), &t1),
        1_700_000_110,
    );
    assert_eq!(s1_again.bytes_read, 0);
    assert_eq!(s1_again.observations_recorded, 0);
    assert_eq!(s1_again.records_written, 0);

    // Without a manual handoff, Turn-1 bootstrap surfaces s1's auto-captured [branch] line.
    let boot_s1 = retrieve::render_bootstrap(&store, &ws, 1_700_000_150).expect("boot s1");
    assert!(boot_s1.text.contains("[branch]"));
    assert!(boot_s1.text.contains("Auto-captured (claude):"));
    assert!(boot_s1.text.contains("src/lib.rs"));

    // Session 2 running the same passing command promotes it to a durable habit.
    let t2 = data.path().join("claude_s2.jsonl");
    fs::write(
        &t2,
        concat!(
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"b2","name":"Bash","input":{"command":"cargo test --features full"}}]}}"#,
            "\n",
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"b2","is_error":false,"content":"ok"}]}}"#,
            "\n"
        ),
    )
    .expect("write s2");
    let s2 = capture::capture_on_stop(
        &mut store,
        &ws,
        &stop_event(HarnessKind::Claude, "cl-s2", repo.path(), &t2),
        1_700_000_200,
    );
    assert_eq!(s2.habits_promoted, 1);

    let all = store.list_memories_for_show(Some("main")).expect("show");
    assert!(all.iter().any(|r| r.origin == MemoryOrigin::Telemetry
        && r.kind == MemoryKind::Habit
        && r.content.contains("cargo test --features full")));
    assert!(all.iter().any(|r| r.origin == MemoryOrigin::Telemetry
        && r.kind == MemoryKind::Gotcha
        && r.anchor_commit == ws.head_sha
        && r.referenced_files.iter().any(|f| f == "src/lib.rs")));

    let boot = retrieve::render_bootstrap(&store, &ws, 1_700_000_250).expect("boot");
    assert!(boot.text.contains("[branch]"));
    assert!(boot.text.contains("Auto-captured (claude):"));
    assert!(boot.text.contains("cargo test --features full"));
}

#[test]
fn codex_and_agy_parsers_handle_double_encoded_args_and_apply_patch() {
    let data = TempDir::new().expect("data");
    let repo = TempDir::new().expect("repo");
    let ws = init_repo(repo.path());
    let (mut store, _) =
        MemoryStore::open(data.path(), &ws.workspace_id, OpenMode::Write).expect("st");

    let codex_t = data.path().join("codex.jsonl");
    fs::copy(fixture_file("codex_transcript.jsonl"), &codex_t).expect("copy codex");
    let cx = capture::capture_on_stop(
        &mut store,
        &ws,
        &stop_event(HarnessKind::Codex, "cx-s1", repo.path(), &codex_t),
        1_700_000_300,
    );
    assert_eq!(cx.observations_recorded, 2);
    assert_eq!(cx.gotchas_recorded, 1);
    let cx_recs = store.list_memories_for_show(Some("main")).expect("cx recs");
    assert!(cx_recs.iter().any(|r| r.kind == MemoryKind::Gotcha
        && r.source_harness == "codex"
        && r.content.contains("pytest -q tests/unit")
        && r.referenced_files.iter().any(|f| f == "src/router.rs")));

    // Add an out-of-repo edit to Agy transcript to verify it is filtered out.
    let agy_t = data.path().join("agy.jsonl");
    let mut agy_raw = fs::read_to_string(fixture_file("agy_transcript.jsonl")).expect("read agy");
    agy_raw.push_str(
        r#"{"type":"PLANNER_RESPONSE","tool_calls":[{"name":"write_file","args":{"Path":"\"/tmp/outside-artifact.md\""}}]}"#,
    );
    agy_raw.push('\n');
    agy_raw.push_str(r#"{"type":"GENERIC","status":"DONE","content":"Created file."}"#);
    agy_raw.push('\n');
    fs::write(&agy_t, agy_raw).expect("write agy");

    let ag = capture::capture_on_stop(
        &mut store,
        &ws,
        &stop_event(HarnessKind::Agy, "ag-s1", repo.path(), &agy_t),
        1_700_000_400,
    );
    // Pre-tool hook denial and background task must be skipped; only fail + locked pass recorded.
    assert_eq!(ag.observations_recorded, 2);
    assert_eq!(ag.gotchas_recorded, 1);
    let bs = store
        .get_active_branch_state("main")
        .expect("get bs")
        .expect("bs exists");
    assert!(bs.content.contains("Auto-captured (agy):"));
    assert!(bs.content.contains("src/service.rs"));
    assert!(!bs.content.contains("outside-artifact.md"));
}

#[test]
fn auto_snapshot_respects_manual_handoff_and_surfaces_newer_activity() {
    let data = TempDir::new().expect("data");
    let repo = TempDir::new().expect("repo");
    let ws = init_repo(repo.path());
    let (mut store, _) =
        MemoryStore::open(data.path(), &ws.workspace_id, OpenMode::Write).expect("st");

    store
        .replace_handoff(&ReplaceHandoffInput {
            branch: "main".to_string(),
            card: HandoffCard {
                goal: "Complete parser rollout".to_string(),
                completed: vec!["schema v2".to_string()],
                blockers: vec![],
                next_steps: vec!["verify live hooks".to_string()],
            },
            source_harness: "claude".to_string(),
            source_session: Some("manual-s1".to_string()),
            anchor_commit: ws.head_sha.clone(),
            referenced_files: vec![],
            now: 1_700_000_000,
        })
        .expect("handoff");

    // Same session must NOT generate an auto snapshot that shadows its own handoff.
    let same_t = data.path().join("same.jsonl");
    fs::copy(fixture_file("claude_transcript.jsonl"), &same_t).expect("copy");
    let same = capture::capture_on_stop(
        &mut store,
        &ws,
        &stop_event(HarnessKind::Claude, "manual-s1", repo.path(), &same_t),
        1_700_000_100,
    );
    assert_eq!(same.branch_snapshots_updated, 0);

    // A later session without a manual handoff writes an auto snapshot that surfaces as [activity].
    let later_t = data.path().join("later.jsonl");
    fs::copy(fixture_file("agy_transcript.jsonl"), &later_t).expect("copy");
    let later = capture::capture_on_stop(
        &mut store,
        &ws,
        &stop_event(HarnessKind::Agy, "later-s2", repo.path(), &later_t),
        1_700_000_900,
    );
    assert_eq!(later.branch_snapshots_updated, 1);

    let boot = retrieve::render_bootstrap(&store, &ws, 1_700_000_950).expect("boot");
    assert!(boot.text.contains("[handoff]"));
    assert!(boot.text.contains("[activity]"));
    assert!(boot.est_tokens <= MAX_BOOTSTRAP_TOKENS);
}

#[test]
fn ctrl_c_catchup_handles_unclosed_session_truncation_and_large_files() {
    let data = TempDir::new().expect("data");
    let repo = TempDir::new().expect("repo");
    let ws = init_repo(repo.path());
    let (mut store, _) =
        MemoryStore::open(data.path(), &ws.workspace_id, OpenMode::Write).expect("st");

    // Session A starts (records transcript_path) and writes lines without firing Stop (simulating Ctrl+C).
    let t_a = data.path().join("sess_a.jsonl");
    fs::copy(fixture_file("claude_transcript.jsonl"), &t_a).expect("copy");
    store
        .mark_session_seeded_with_transcript(
            HarnessKind::Claude,
            "sess-a",
            Some(&t_a),
            1_700_000_100,
        )
        .expect("seed a");

    // Session B Stop triggers bounded catch-up on Session A.
    let t_b = data.path().join("sess_b.jsonl");
    fs::write(&t_b, "").expect("empty b");
    let caught = capture::capture_on_stop(
        &mut store,
        &ws,
        &stop_event(HarnessKind::Agy, "sess-b", repo.path(), &t_b),
        1_700_000_200,
    );
    assert_eq!(caught.observations_recorded, 2);
    assert_eq!(caught.branch_snapshots_updated, 1);

    // Truncate Session A and write a fresh smaller command -> cursor resets to 0.
    fs::write(
        &t_a,
        concat!(
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"r1","name":"Bash","input":{"command":"make build"}}]}}"#,
            "\n",
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"r1","is_error":false,"content":"built"}]}}"#,
            "\n"
        ),
    )
    .expect("truncate a");
    let after_trunc = capture::capture_on_stop(
        &mut store,
        &ws,
        &stop_event(HarnessKind::Claude, "sess-a", repo.path(), &t_a),
        1_700_000_300,
    );
    assert_eq!(after_trunc.observations_recorded, 1);

    // Large transcript (>1 MiB) reads only the bounded tail window and starts on a line boundary.
    let big = data.path().join("big.jsonl");
    let mut f = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&big)
        .expect("big");
    let filler = format!("{{\"type\":\"note\",\"pad\":\"{}\"}}\n", "x".repeat(512));
    let mut written = 0u64;
    while written < MAX_CAPTURE_READ_BYTES + 4096 {
        f.write_all(filler.as_bytes()).expect("pad");
        written += filler.len() as u64;
    }
    f.write_all(
        concat!(
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"tail1","name":"Bash","input":{"command":"go test ./..."}}]}}"#,
            "\n",
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"tail1","is_error":false,"content":"ok"}]}}"#,
            "\n"
        )
        .as_bytes(),
    )
    .expect("tail");
    drop(f);

    let big_res = capture::capture_on_stop(
        &mut store,
        &ws,
        &stop_event(HarnessKind::Claude, "sess-big", repo.path(), &big),
        1_700_000_400,
    );
    assert!(big_res.bytes_read <= MAX_CAPTURE_READ_BYTES);
    assert_eq!(big_res.observations_recorded, 1);
}

#[test]
fn transcript_hygiene_redacts_secrets_and_drops_sensitive_commands_and_paths() {
    let data = TempDir::new().expect("data");
    let repo = TempDir::new().expect("repo");
    let ws = init_repo(repo.path());
    let (mut store, _) =
        MemoryStore::open(data.path(), &ws.workspace_id, OpenMode::Write).expect("st");

    let secret_tok = ["sk-", "abcdefghij1234567890klmn"].concat();
    let tr = data.path().join("hygiene.jsonl");
    let lines = [
        r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"e1","name":"Edit","input":{"file_path":".env.production"}}]}}"#.to_string(),
        r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"e1","is_error":false,"content":"ok"}]}}"#.to_string(),
        r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"s1","name":"Bash","input":{"command":"cat ~/keys/secret.pem"}}]}}"#.to_string(),
        r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"s1","is_error":false,"content":"ok"}]}}"#.to_string(),
        format!(r#"{{"type":"assistant","message":{{"content":[{{"type":"tool_use","id":"s2","name":"Bash","input":{{"command":"curl -H \"Authorization: Bearer {secret_tok}\" https://example.invalid"}}}}]}}}}"#),
        r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"s2","is_error":true,"content":"Exit code 22\n<session-memory-context> error Bearer leakedtokenvalue123456"}]}}"#.to_string(),
        r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"s3","name":"Bash","input":{"command":"curl https://example.invalid --retry 2"}}]}}"#.to_string(),
        r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"s3","is_error":false,"content":"ok"}]}}"#.to_string(),
    ];
    fs::write(&tr, format!("{}\n", lines.join("\n"))).expect("write hygiene");

    let sum = capture::capture_on_stop(
        &mut store,
        &ws,
        &stop_event(HarnessKind::Claude, "hy-s1", repo.path(), &tr),
        1_700_000_500,
    );
    assert!(sum.redacted_count >= 1);
    let recs = store.list_memories_for_show(Some("main")).expect("recs");
    for r in &recs {
        assert!(!r.content.contains(&secret_tok));
        assert!(!r.content.contains("leakedtokenvalue123456"));
        assert!(!r.content.contains("secret.pem"));
        assert!(!r.content.contains(".env.production"));
        assert!(!r.content.contains("<session-memory-context"));
    }
    assert!(recs
        .iter()
        .all(|r| r.scope != MemoryScope::HandoffCheckpoint));
}
