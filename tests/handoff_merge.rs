use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Barrier};
use std::thread;

use assert_cmd::cargo::cargo_bin_cmd;
use serde_json::{json, Value};
use tempfile::TempDir;

use session_memory::config::{HandoffCard, MemoryStatus, MAX_HANDOFF_CHARS};
use session_memory::git;
use session_memory::store::{MemoryStore, OpenMode, ReplaceHandoffInput, StoreError};
use session_memory::store_v3::HandoffMode;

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

fn init_repo(dir: &Path) {
    fs::create_dir_all(dir).expect("mkdir");
    fs::write(dir.join("lib.rs"), "pub fn ok() {}\n").expect("write");
    git_ok(dir, &["init", "-b", "main"]);
    git_ok(dir, &["config", "user.name", "Test User"]);
    git_ok(dir, &["config", "user.email", "test@example.invalid"]);
    git_ok(dir, &["add", "."]);
    git_ok(dir, &["commit", "-m", "init"]);
}

fn make_input(
    branch: &str,
    goal: &str,
    completed: &[&str],
    blockers: &[&str],
    next_steps: &[&str],
    files: &[&str],
    now: i64,
) -> ReplaceHandoffInput {
    ReplaceHandoffInput {
        branch: branch.to_string(),
        card: HandoffCard {
            goal: goal.to_string(),
            completed: completed.iter().map(|s| (*s).to_string()).collect(),
            blockers: blockers.iter().map(|s| (*s).to_string()).collect(),
            next_steps: next_steps.iter().map(|s| (*s).to_string()).collect(),
        },
        source_harness: "claude".to_string(),
        source_session: Some("sess".to_string()),
        anchor_commit: Some("abc1234".to_string()),
        referenced_files: files.iter().map(|s| (*s).to_string()).collect(),
        now,
    }
}

#[test]
fn merge_on_empty_branch_creates_initial_handoff_and_merges_non_empty() {
    let data = TempDir::new().expect("data");
    let (mut store, _) = MemoryStore::open(data.path(), "ws_merge", OpenMode::Write).expect("open");

    // Empty branch + Merge acts as initial handoff creation.
    let first = store
        .save_handoff(
            &make_input(
                "main",
                "Ship v0.3.1",
                &["schema"],
                &["waiting review"],
                &["write tests", "update docs"],
                &["src/store.rs"],
                100,
            ),
            HandoffMode::Merge,
        )
        .expect("initial merge");

    // Second merge preserves still-open items, dedups overlaps, drops newly completed items from blockers/next_steps.
    let second = store
        .save_handoff(
            &make_input(
                "main",
                "Add memory-cooking skill",
                &["schema", "write tests", "waiting review"],
                &["needs smoke test"],
                &["update docs", "install binary"],
                &["src/store.rs", "skills/memory-cooking/SKILL.md"],
                200,
            ),
            HandoffMode::Merge,
        )
        .expect("second merge");
    assert_ne!(first.id, second.id);

    let active = store
        .get_active_handoff("main")
        .expect("get active")
        .expect("active exists");
    let card: HandoffCard = serde_json::from_str(&active.content).expect("card json");
    assert_eq!(card.goal, "Ship v0.3.1; Add memory-cooking skill");
    assert_eq!(
        card.completed,
        vec!["schema", "write tests", "waiting review"]
    );
    assert_eq!(card.blockers, vec!["needs smoke test"]);
    assert_eq!(card.next_steps, vec!["update docs", "install binary"]);
    assert_eq!(
        active.referenced_files,
        vec!["src/store.rs", "skills/memory-cooking/SKILL.md"]
    );

    let old = store
        .get_memory_by_id(first.id)
        .expect("get old")
        .expect("old exists");
    assert_eq!(old.status, MemoryStatus::Cold);
}

#[test]
fn merge_overflow_preserves_active_card_and_returns_full_ground_truth() {
    let data = TempDir::new().expect("data");
    let (mut store, _) = MemoryStore::open(data.path(), "ws_trim", OpenMode::Write).expect("open");

    let long_done_old = format!("old-done-{}", "a".repeat(380));
    let long_done_mid = format!("mid-done-{}", "b".repeat(380));
    store
        .save_handoff(
            &make_input(
                "main",
                "Base goal",
                &[&long_done_old, &long_done_mid],
                &["old-blocker"],
                &["keep-next"],
                &["src/a.rs"],
                100,
            ),
            HandoffMode::Replace,
        )
        .expect("seed");
    let before = store
        .get_active_handoff("main")
        .expect("before")
        .expect("exists");

    let long_done_new = format!("new-done-{}", "c".repeat(380));
    let long_next_new = format!("next-{}", "d".repeat(200));
    let err = store
        .save_handoff(
            &make_input(
                "main",
                "Next goal",
                &[&long_done_new],
                &[],
                &[&long_next_new],
                &["src/b.rs"],
                200,
            ),
            HandoffMode::Merge,
        )
        .expect_err("must reject overflow instead of silently dropping completed items");

    match err {
        StoreError::HandoffTooLong {
            actual,
            max,
            ground_truth,
        } => {
            assert_eq!(max, MAX_HANDOFF_CHARS);
            assert!(actual > MAX_HANDOFF_CHARS);
            assert!(ground_truth.contains("Base goal; Next goal"));
            assert!(ground_truth.contains(&long_done_old));
            assert!(ground_truth.contains(&long_done_mid));
            assert!(ground_truth.contains(&long_done_new));
            assert!(ground_truth.contains("old-blocker"));
            assert!(ground_truth.contains("keep-next"));
            assert!(ground_truth.contains(&long_next_new));
            assert!(ground_truth.contains("src/a.rs"));
            assert!(ground_truth.contains("src/b.rs"));
        }
        other => panic!("unexpected error: {other}"),
    }

    let still = store
        .get_active_handoff("main")
        .expect("still active")
        .expect("still exists");
    assert_eq!(still.id, before.id);
    assert_eq!(still.content, before.content);
}

#[test]
fn concurrent_merges_preserve_items_from_both_sessions() {
    let data = TempDir::new().expect("data");
    let (mut init_store, _) =
        MemoryStore::open(data.path(), "ws_conc", OpenMode::Write).expect("open");
    init_store
        .save_handoff(
            &make_input("main", "Shared goal", &[], &[], &["base-step"], &[], 100),
            HandoffMode::Replace,
        )
        .expect("seed");
    drop(init_store);

    let barrier = Arc::new(Barrier::new(2));
    let mut handles = Vec::new();
    for (idx, step) in [(1, "step-from-claude"), (2, "step-from-agy")] {
        let dd = data.path().to_path_buf();
        let b = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            let (mut st, _) = MemoryStore::open(&dd, "ws_conc", OpenMode::Write).expect("open");
            b.wait();
            st.save_handoff(
                &make_input("main", "Shared goal", &[], &[], &[step], &[], 200 + idx),
                HandoffMode::Merge,
            )
            .expect("merge");
        }));
    }
    for h in handles {
        h.join().expect("join");
    }

    let (st, _) = MemoryStore::open(data.path(), "ws_conc", OpenMode::Read).expect("read");
    let active = st.get_active_handoff("main").expect("get").expect("exists");
    let card: HandoffCard = serde_json::from_str(&active.content).expect("card");
    assert_eq!(card.goal, "Shared goal");
    assert!(card.next_steps.contains(&"base-step".to_string()));
    assert!(card.next_steps.contains(&"step-from-claude".to_string()));
    assert!(card.next_steps.contains(&"step-from-agy".to_string()));
}

#[test]
fn mcp_and_cli_handoff_merge_end_to_end() {
    let data = TempDir::new().expect("data");
    let run_dir = TempDir::new().expect("run");
    let home = TempDir::new().expect("home");
    let repo = TempDir::new().expect("repo");
    init_repo(repo.path());

    // CLI initial handoff (replace) and CLI --merge.
    let out1 = cargo_bin_cmd!("session-memory")
        .current_dir(repo.path())
        .env("XDG_DATA_HOME", data.path())
        .env("XDG_RUNTIME_DIR", run_dir.path())
        .env("HOME", home.path())
        .env_remove("SESSION_MEMORY_DISABLED")
        .env_remove("SESSION_MEMORY_INJECT")
        .args([
            "handoff", "--goal", "CLI base", "--next", "task-a", "--next", "task-b",
        ])
        .output()
        .expect("cli handoff 1");
    assert!(out1.status.success(), "{:?}", out1);

    let out2 = cargo_bin_cmd!("session-memory")
        .current_dir(repo.path())
        .env("XDG_DATA_HOME", data.path())
        .env("XDG_RUNTIME_DIR", run_dir.path())
        .env("HOME", home.path())
        .env_remove("SESSION_MEMORY_DISABLED")
        .env_remove("SESSION_MEMORY_INJECT")
        .args([
            "handoff", "--merge", "--goal", "CLI base", "--done", "task-a", "--next", "task-c",
            "--file", "lib.rs",
        ])
        .output()
        .expect("cli handoff 2");
    assert!(out2.status.success(), "{:?}", out2);

    // MCP JSON-RPC memory_handoff with mode=merge and invalid mode error.
    let mut child = Command::new(assert_cmd::cargo::cargo_bin!("session-memory"))
        .arg("mcp")
        .current_dir(repo.path())
        .env("XDG_DATA_HOME", data.path())
        .env("XDG_RUNTIME_DIR", run_dir.path())
        .env("HOME", home.path())
        .env_remove("SESSION_MEMORY_DISABLED")
        .env_remove("SESSION_MEMORY_INJECT")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn mcp");
    let mut stdin = child.stdin.take().expect("stdin");
    let mut stdout = BufReader::new(child.stdout.take().expect("stdout"));
    let mut send_recv = |val: Value| -> Value {
        writeln!(stdin, "{val}").expect("write");
        stdin.flush().expect("flush");
        let mut line = String::new();
        stdout.read_line(&mut line).expect("read");
        serde_json::from_str(&line).expect("json")
    };

    let _ = send_recv(
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"capabilities":{}}}),
    );
    let ok_resp = send_recv(json!({
        "jsonrpc":"2.0","id":2,"method":"tools/call",
        "params":{"name":"memory_handoff","arguments":{"goal":"MCP follow-up","mode":"merge","next_steps":["task-d"]}}
    }));
    assert_ne!(ok_resp["result"]["isError"], true);

    let bad_mode = send_recv(json!({
        "jsonrpc":"2.0","id":3,"method":"tools/call",
        "params":{"name":"memory_handoff","arguments":{"goal":"Bad","mode":"invalid"}}
    }));
    assert_eq!(bad_mode["result"]["isError"], true);

    let overflow_next = format!("overflow-item-{}", "z".repeat(1150));
    let overflow_resp = send_recv(json!({
        "jsonrpc":"2.0","id":4,"method":"tools/call",
        "params":{"name":"memory_handoff","arguments":{"goal":"Too large","mode":"merge","next_steps":[overflow_next]}}
    }));
    assert_eq!(overflow_resp["result"]["isError"], true);
    let msg = overflow_resp["result"]["content"][0]["text"]
        .as_str()
        .expect("overflow text");
    assert!(msg.contains("ground truth"));
    assert!(msg.contains("CLI base; MCP follow-up; Too large"));
    assert!(msg.contains("task-d"));

    drop(stdin);
    let _ = child.wait();

    let ws = git::resolve_workspace(repo.path(), true);
    let (st, _) = MemoryStore::open(
        &data.path().join("session-memory"),
        &ws.workspace_id,
        OpenMode::Read,
    )
    .expect("read");
    let active = st
        .get_active_handoff(&ws.branch)
        .expect("get")
        .expect("exists");
    let card: HandoffCard = serde_json::from_str(&active.content).expect("card");
    assert_eq!(card.goal, "CLI base; MCP follow-up");
    assert_eq!(card.completed, vec!["task-a"]);
    assert_eq!(card.next_steps, vec!["task-b", "task-c", "task-d"]);
    assert_eq!(active.referenced_files, vec!["lib.rs"]);
}

fn dummy_ws(is_detached: bool) -> git::WorkspaceInfo {
    git::WorkspaceInfo {
        canon_cwd: "/tmp/x".into(),
        main_root: "/tmp/x".into(),
        workspace_id: "0123456789abcdef".to_string(),
        branch: "main".to_string(),
        head_sha: Some("abc1234".to_string()),
        is_git: true,
        is_detached,
        dirty_count: 0,
        dirty_paths: vec![],
        recent_subjects: vec![],
    }
}

#[test]
fn workspace_handoff_branch_rule() {
    let s = |v: &str| Some(v.to_string());
    assert_eq!(dummy_ws(false).handoff_branch(None), s("main"));
    assert_eq!(dummy_ws(false).handoff_branch(Some(" feat ")), s("feat"));
    assert_eq!(dummy_ws(true).handoff_branch(None), None);
    assert_eq!(dummy_ws(true).handoff_branch(Some("  ")), None);
    assert_eq!(dummy_ws(true).handoff_branch(Some("feat")), s("feat"));
}

#[test]
fn detached_head_handoff_rule_is_shared_by_cli_and_mcp() {
    let data = TempDir::new().expect("data");
    let run_dir = TempDir::new().expect("run");
    let home = TempDir::new().expect("home");
    let repo = TempDir::new().expect("repo");
    init_repo(repo.path());
    git_ok(repo.path(), &["checkout", "--detach", "HEAD"]);

    let cli = |args: &[&str]| {
        cargo_bin_cmd!("session-memory")
            .current_dir(repo.path())
            .env("XDG_DATA_HOME", data.path())
            .env("XDG_RUNTIME_DIR", run_dir.path())
            .env("HOME", home.path())
            .env_remove("SESSION_MEMORY_DISABLED")
            .env_remove("SESSION_MEMORY_INJECT")
            .arg("handoff")
            .args(args)
            .output()
            .expect("cli handoff")
    };
    assert!(!cli(&["--goal", "cli no branch"]).status.success());
    assert!(!cli(&["--branch", "   ", "--goal", "x"]).status.success());
    assert!(cli(&["--branch", "feat-cli", "--goal", "cli explicit"])
        .status
        .success());

    let mut child = Command::new(assert_cmd::cargo::cargo_bin!("session-memory"))
        .arg("mcp")
        .current_dir(repo.path())
        .env("XDG_DATA_HOME", data.path())
        .env("XDG_RUNTIME_DIR", run_dir.path())
        .env("HOME", home.path())
        .env_remove("SESSION_MEMORY_DISABLED")
        .env_remove("SESSION_MEMORY_INJECT")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn mcp");
    let mut stdin = child.stdin.take().expect("stdin");
    let mut stdout = BufReader::new(child.stdout.take().expect("stdout"));
    let mut send_recv = |val: Value| -> Value {
        writeln!(stdin, "{val}").expect("write");
        stdin.flush().expect("flush");
        let mut line = String::new();
        stdout.read_line(&mut line).expect("read");
        serde_json::from_str(&line).expect("json")
    };
    let _ = send_recv(
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"capabilities":{}}}),
    );
    let mut call = |id: u64, args: Value| {
        send_recv(json!({
            "jsonrpc":"2.0","id":id,"method":"tools/call",
            "params":{"name":"memory_handoff","arguments":args}
        }))
    };
    assert_eq!(
        call(2, json!({"goal":"mcp no branch"}))["result"]["isError"],
        true
    );
    assert_eq!(
        call(3, json!({"goal":"x","branch":"  "}))["result"]["isError"],
        true
    );
    let ok = call(4, json!({"goal":"mcp explicit","branch":"feat-mcp"}));
    assert_ne!(ok["result"]["isError"], true, "{ok}");
    drop(stdin);
    let _ = child.wait();

    let ws = git::resolve_workspace(repo.path(), true);
    let (st, _) = MemoryStore::open(
        &data.path().join("session-memory"),
        &ws.workspace_id,
        OpenMode::Read,
    )
    .expect("read");
    let goal = |br: &str| {
        st.get_active_handoff(br).expect("get").map(|r| {
            serde_json::from_str::<HandoffCard>(&r.content)
                .expect("card")
                .goal
        })
    };
    assert_eq!(goal("feat-cli").as_deref(), Some("cli explicit"));
    assert_eq!(goal("feat-mcp").as_deref(), Some("mcp explicit"));
    assert_eq!(goal(&ws.branch), None);
    assert_eq!(goal("main"), None);
}
