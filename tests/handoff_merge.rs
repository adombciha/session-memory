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
            &[],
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
            &[],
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
            &[],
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
            &[],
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
            &[],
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
                &[],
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

struct TestEnv {
    data: TempDir,
    run_dir: TempDir,
    home: TempDir,
    repo: TempDir,
}

impl TestEnv {
    fn new(detach: bool) -> Self {
        let data = TempDir::new().expect("data");
        let run_dir = TempDir::new().expect("run");
        let home = TempDir::new().expect("home");
        let repo = TempDir::new().expect("repo");
        init_repo(repo.path());
        if detach {
            git_ok(repo.path(), &["checkout", "--detach", "HEAD"]);
        }
        Self {
            data,
            run_dir,
            home,
            repo,
        }
    }

    fn cli_handoff(&self, cwd: &Path, args: &[&str]) -> std::process::Output {
        cargo_bin_cmd!("session-memory")
            .current_dir(cwd)
            .env("XDG_DATA_HOME", self.data.path())
            .env("XDG_RUNTIME_DIR", self.run_dir.path())
            .env("HOME", self.home.path())
            .env_remove("SESSION_MEMORY_DISABLED")
            .env_remove("SESSION_MEMORY_INJECT")
            .arg("handoff")
            .args(args)
            .output()
            .expect("cli handoff")
    }

    fn mcp_handoff_calls(&self, cwd: &Path, calls: &[Value]) -> Vec<Value> {
        let mut child = Command::new(assert_cmd::cargo::cargo_bin!("session-memory"))
            .arg("mcp")
            .current_dir(cwd)
            .env("XDG_DATA_HOME", self.data.path())
            .env("XDG_RUNTIME_DIR", self.run_dir.path())
            .env("HOME", self.home.path())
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
        let responses = calls
            .iter()
            .enumerate()
            .map(|(i, args)| {
                send_recv(json!({
                    "jsonrpc":"2.0","id":i as u64 + 2,"method":"tools/call",
                    "params":{"name":"memory_handoff","arguments":args}
                }))
            })
            .collect();
        drop(stdin);
        let _ = child.wait();
        responses
    }

    fn open_read(&self, repo_path: &Path) -> Result<(MemoryStore, bool), StoreError> {
        let ws = git::resolve_workspace(repo_path, true);
        MemoryStore::open(
            &self.data.path().join("session-memory"),
            &ws.workspace_id,
            OpenMode::Read,
        )
    }
}

fn active_goal(st: &MemoryStore, branch: &str) -> Option<String> {
    st.get_active_handoff(branch).expect("get").map(|r| {
        serde_json::from_str::<HandoffCard>(&r.content)
            .expect("card")
            .goal
    })
}

#[test]
fn workspace_handoff_branch_edge_cases() {
    let s = |v: &str| Some(v.to_string());
    // Attached HEAD: empty or Unicode/ASCII whitespace falls back to current branch.
    assert_eq!(dummy_ws(false).handoff_branch(Some("")), s("main"));
    assert_eq!(dummy_ws(false).handoff_branch(Some("   ")), s("main"));
    assert_eq!(
        dummy_ws(false).handoff_branch(Some("\t\n\u{3000}")),
        s("main")
    );
    assert_eq!(dummy_ws(false).handoff_branch(Some("main")), s("main"));
    // Detached HEAD: empty or Unicode/ASCII whitespace is rejected; explicit branch is trimmed.
    assert_eq!(dummy_ws(true).handoff_branch(Some("")), None);
    assert_eq!(dummy_ws(true).handoff_branch(Some("\t\n\u{3000}")), None);
    assert_eq!(
        dummy_ws(true).handoff_branch(Some("  feat/sub  ")),
        s("feat/sub")
    );
}

#[test]
fn attached_head_blank_and_trimmed_branch_in_cli_and_mcp() {
    let env = TestEnv::new(false);
    let repo = env.repo.path();

    assert!(env
        .cli_handoff(repo, &["--branch", "", "--goal", "cli empty"])
        .status
        .success());
    assert!(env
        .cli_handoff(repo, &["--branch", "   ", "--goal", "cli blank"])
        .status
        .success());
    assert!(env
        .cli_handoff(
            repo,
            &["--branch", "  feat-cli-ov  ", "--goal", "cli override"]
        )
        .status
        .success());

    let (st, _) = env.open_read(repo).expect("read after cli");
    assert_eq!(active_goal(&st, "main").as_deref(), Some("cli blank"));
    assert_eq!(
        active_goal(&st, "feat-cli-ov").as_deref(),
        Some("cli override")
    );
    drop(st);

    let resps = env.mcp_handoff_calls(
        repo,
        &[
            json!({"goal": "mcp empty", "branch": ""}),
            json!({"goal": "mcp blank", "branch": "  \t "}),
            json!({"goal": "mcp null", "branch": null}),
            json!({"goal": "mcp override", "branch": "  feat-mcp-ov  "}),
        ],
    );
    for resp in &resps {
        assert_ne!(resp["result"]["isError"], true, "{resp}");
    }

    let (st, _) = env.open_read(repo).expect("read after mcp");
    assert_eq!(active_goal(&st, "main").as_deref(), Some("mcp null"));
    assert_eq!(
        active_goal(&st, "feat-mcp-ov").as_deref(),
        Some("mcp override")
    );
    let mut active_branches: Vec<String> = st
        .list_memories_for_show(None)
        .expect("list")
        .into_iter()
        .filter(|r| r.status == MemoryStatus::Active)
        .map(|r| r.branch)
        .collect();
    active_branches.sort();
    assert_eq!(active_branches, vec!["feat-cli-ov", "feat-mcp-ov", "main"]);
}

#[test]
fn detached_head_refusal_writes_zero_rows_and_preserves_error_text() {
    let env = TestEnv::new(true);
    let repo = env.repo.path();

    let cli_cases: &[&[&str]] = &[
        &["--goal", "no branch"],
        &["--branch", "", "--goal", "empty"],
        &["--branch", "   ", "--goal", "spaces"],
        &["--merge", "--goal", "merge no branch"],
        &["--merge", "--branch", "\t ", "--goal", "merge blank"],
    ];
    for args in cli_cases {
        let out = env.cli_handoff(repo, args);
        assert!(!out.status.success(), "expected failure for {args:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("detached HEAD 狀態下請使用 --branch 指定目標分支"),
            "unexpected stderr for {args:?}: {stderr}"
        );
    }

    let mcp_resps = env.mcp_handoff_calls(
        repo,
        &[
            json!({"goal": "no branch"}),
            json!({"goal": "null branch", "branch": null}),
            json!({"goal": "empty branch", "branch": ""}),
            json!({"goal": "blank branch", "branch": " \t\n"}),
            json!({"goal": "merge no branch", "mode": "merge"}),
        ],
    );
    for resp in &mcp_resps {
        assert_eq!(resp["result"]["isError"], true, "{resp}");
        let msg = resp["result"]["content"][0]["text"].as_str().unwrap_or("");
        assert!(
            msg.contains("refusing memory_handoff on detached HEAD without an explicit branch"),
            "unexpected mcp error: {msg}"
        );
    }

    let (st, _) = env.open_read(repo).expect("read");
    assert!(
        st.list_memories_for_show(None).expect("list").is_empty(),
        "refused handoffs must not write any memory row"
    );
}

#[test]
fn detached_head_trimmed_branch_and_merge_mode() {
    let env = TestEnv::new(true);
    let repo = env.repo.path();

    let out = env.cli_handoff(
        repo,
        &[
            "--branch",
            "  feat-shared  ",
            "--goal",
            "base",
            "--next",
            "step1",
        ],
    );
    assert!(out.status.success(), "{out:?}");

    let resps = env.mcp_handoff_calls(
        repo,
        &[json!({
            "goal": "follow-up",
            "branch": "  feat-shared\n",
            "mode": "merge",
            "next_steps": ["step2"]
        })],
    );
    assert_ne!(resps[0]["result"]["isError"], true, "{}", resps[0]);

    let (st, _) = env.open_read(repo).expect("read");
    let active = st
        .get_active_handoff("feat-shared")
        .expect("get")
        .expect("active card");
    let card: HandoffCard = serde_json::from_str(&active.content).expect("card");
    assert_eq!(card.goal, "base; follow-up");
    assert_eq!(card.next_steps, vec!["step1", "step2"]);

    let all = st.list_memories_for_show(None).expect("list");
    assert_eq!(all.len(), 2, "expected one active and one cold row");
    assert!(all.iter().all(|r| r.branch == "feat-shared"));
}

#[test]
fn home_guard_blocks_explicit_branch_on_detached_head() {
    let env = TestEnv::new(false);
    let home_repo = env.home.path();
    init_repo(home_repo);
    git_ok(home_repo, &["checkout", "--detach", "HEAD"]);

    // MCP must refuse via the $HOME guard before opening the store, even with an explicit branch.
    let mcp_resps = env.mcp_handoff_calls(
        home_repo,
        &[
            json!({"goal": "nope"}),
            json!({"goal": "nope", "branch": "feat-bypass"}),
        ],
    );
    for resp in &mcp_resps {
        assert_eq!(resp["result"]["isError"], true, "{resp}");
        let msg = resp["result"]["content"][0]["text"].as_str().unwrap_or("");
        assert!(msg.contains("$HOME or /"), "unexpected mcp error: {msg}");
    }
    let ws = git::resolve_workspace(home_repo, true);
    let ws_db = session_memory::config::workspace_dir(
        &env.data.path().join("session-memory"),
        &ws.workspace_id,
    )
    .join("memory.db");
    assert!(
        !ws_db.exists(),
        "MCP $HOME guard must fire before opening the store"
    );

    // CLI must also refuse via the $HOME guard even with an explicit branch.
    for args in [
        &["--goal", "nope"][..],
        &["--branch", "feat-bypass", "--goal", "nope"][..],
    ] {
        let out = env.cli_handoff(home_repo, args);
        assert!(!out.status.success(), "expected failure for {args:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("$HOME 或 /"),
            "unexpected stderr for {args:?}: {stderr}"
        );
    }
    if ws_db.exists() {
        let (st, _) = env.open_read(home_repo).expect("read");
        assert!(st.list_memories_for_show(None).expect("list").is_empty());
    }
}

fn s(xs: &[&str]) -> Vec<String> {
    xs.iter().map(|x| (*x).to_string()).collect()
}

fn active_card(st: &MemoryStore, branch: &str) -> HandoffCard {
    let m = st.get_active_handoff(branch).expect("get").expect("active");
    serde_json::from_str(&m.content).expect("card json")
}

#[test]
fn merge_drop_list_removes_existing_items_from_every_section() {
    let data = TempDir::new().expect("data");
    let (mut st, _) = MemoryStore::open(data.path(), "ws_drop", OpenMode::Write).expect("open");
    let seed = make_input(
        "main",
        "G",
        &["old-done"],
        &["stale-blocker"],
        &["stale-step", "keep-step"],
        &[],
        100,
    );
    st.save_handoff(&seed, HandoffMode::Replace, &[])
        .expect("seed");
    let out = st
        .save_handoff(
            &make_input("main", "G", &[], &[], &["new-step"], &[], 200),
            HandoffMode::Merge,
            &s(&[
                "  stale-blocker  ",
                "old-done",
                "stale-step",
                "keep",
                " ",
                "keep",
            ]),
        )
        .expect("merge");
    let card = active_card(&st, "main");
    assert!(card.completed.is_empty());
    assert!(card.blockers.is_empty());
    assert_eq!(card.next_steps, vec!["keep-step", "new-step"]);
    assert_eq!(out.unmatched_drops, vec!["keep"]);
}

#[test]
fn merge_drop_list_with_only_unknown_items_leaves_card_unchanged() {
    let data = TempDir::new().expect("data");
    let (mut st, _) = MemoryStore::open(data.path(), "ws_drop2", OpenMode::Write).expect("open");
    let seed = make_input("main", "G", &["d"], &["b"], &["n"], &[], 100);
    st.save_handoff(&seed, HandoffMode::Replace, &[])
        .expect("seed");
    let before = active_card(&st, "main");
    let out = st
        .save_handoff(
            &make_input("main", "G", &[], &[], &[], &[], 200),
            HandoffMode::Merge,
            &s(&["not-on-card"]),
        )
        .expect("merge");
    assert_eq!(active_card(&st, "main"), before);
    assert_eq!(out.unmatched_drops, vec!["not-on-card"]);

    let out = st
        .save_handoff(
            &make_input("empty", "G", &[], &[], &[], &[], 300),
            HandoffMode::Merge,
            &s(&["x"]),
        )
        .expect("merge on empty branch");
    assert_eq!(out.unmatched_drops, vec!["x"]);
    assert_eq!(active_card(&st, "empty").goal, "G");
}

#[test]
fn replace_with_drop_list_is_rejected_and_saves_nothing() {
    let data = TempDir::new().expect("data");
    let (mut st, _) = MemoryStore::open(data.path(), "ws_drop3", OpenMode::Write).expect("open");
    let first = st
        .save_handoff(
            &make_input("main", "G", &[], &[], &["a"], &[], 100),
            HandoffMode::Replace,
            &[],
        )
        .expect("seed");
    let before = st.get_active_handoff("main").expect("get").expect("active");
    let err = st
        .save_handoff(
            &make_input("main", "G2", &[], &[], &["b"], &[], 200),
            HandoffMode::Replace,
            &s(&["a"]),
        )
        .expect_err("replace + drop must fail");
    assert!(matches!(err, StoreError::DropListNeedsMerge), "{err:?}");
    let after = st.get_active_handoff("main").expect("get").expect("active");
    assert_eq!((after.id, after.content), (first.id, before.content));
}

#[test]
fn drop_list_applies_before_the_char_cap() {
    let data = TempDir::new().expect("data");
    let (mut st, _) = MemoryStore::open(data.path(), "ws_drop4", OpenMode::Write).expect("open");
    let big = "b".repeat(1100);
    st.save_handoff(
        &make_input("main", "G", &[], &[], &[&big], &[], 100),
        HandoffMode::Replace,
        &[],
    )
    .expect("seed");
    let fresh = "n".repeat(200);
    st.save_handoff(
        &make_input("main", "G", &[], &[], &[&fresh], &[], 200),
        HandoffMode::Merge,
        &[],
    )
    .expect_err("without drop the card is over the cap");
    st.save_handoff(
        &make_input("main", "G", &[], &[], &[&fresh], &[], 300),
        HandoffMode::Merge,
        std::slice::from_ref(&big),
    )
    .expect("drop makes room");
    assert_eq!(active_card(&st, "main").next_steps, vec![fresh]);
}

#[test]
fn cli_and_mcp_merge_accept_drop_list_end_to_end() {
    let data = TempDir::new().expect("data");
    let run_dir = TempDir::new().expect("run");
    let home = TempDir::new().expect("home");
    let repo = TempDir::new().expect("repo");
    init_repo(repo.path());
    let cli = |args: &[&str]| {
        cargo_bin_cmd!("session-memory")
            .current_dir(repo.path())
            .env("XDG_DATA_HOME", data.path())
            .env("XDG_RUNTIME_DIR", run_dir.path())
            .env("HOME", home.path())
            .env_remove("SESSION_MEMORY_DISABLED")
            .env_remove("SESSION_MEMORY_INJECT")
            .args(args)
            .output()
            .expect("cli")
    };
    assert!(
        cli(&["handoff", "--goal", "G", "--next", "a", "--next", "b"])
            .status
            .success()
    );
    let merged = cli(&[
        "handoff", "--merge", "--goal", "G", "--drop", "a", "--drop", "zz",
    ]);
    assert!(merged.status.success(), "{merged:?}");
    let stdout = String::from_utf8_lossy(&merged.stdout);
    assert!(stdout.contains("zz"), "{stdout}");
    let replace = cli(&["handoff", "--goal", "G", "--drop", "b"]);
    assert!(!replace.status.success(), "{replace:?}");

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
    let mut rpc = |req: Value| -> Value {
        writeln!(stdin, "{req}").expect("write");
        stdin.flush().expect("flush");
        let mut line = String::new();
        stdout.read_line(&mut line).expect("read");
        serde_json::from_str(&line).expect("json")
    };
    let _ = rpc(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"capabilities":{}}}));
    let mut call = |id: u32, args: Value| -> Value {
        rpc(json!({"jsonrpc":"2.0","id":id,"method":"tools/call",
            "params":{"name":"memory_handoff","arguments":args}}))
    };
    let ok = call(2, json!({"goal":"G","mode":"merge","drop":["b"]}));
    assert_ne!(ok["result"]["isError"], true, "{ok}");
    let bad = call(3, json!({"goal":"G","drop":["x"]}));
    assert_eq!(bad["result"]["isError"], true, "{bad}");
    drop(stdin);
    let _ = child.wait();

    let ws = git::resolve_workspace(repo.path(), true);
    let (st, _) = MemoryStore::open(
        &data.path().join("session-memory"),
        &ws.workspace_id,
        OpenMode::Read,
    )
    .expect("read");
    assert!(active_card(&st, &ws.branch).next_steps.is_empty());
}

#[test]
fn replace_ignores_whitespace_only_drop_list() {
    let data = TempDir::new().expect("data");
    let (mut st, _) = MemoryStore::open(data.path(), "ws_drop_ws", OpenMode::Write).expect("open");
    st.save_handoff(
        &make_input("main", "G1", &[], &[], &["old"], &[], 100),
        HandoffMode::Replace,
        &[],
    )
    .expect("seed");
    let out = st
        .save_handoff(
            &make_input("main", "G2", &[], &[], &["new"], &[], 200),
            HandoffMode::Replace,
            &s(&["", "   ", "\t\n"]),
        )
        .expect("whitespace-only drop list must not reject replace");
    assert!(out.unmatched_drops.is_empty());
    let card = active_card(&st, "main");
    assert_eq!(card.goal, "G2");
    assert_eq!(card.next_steps, vec!["new"]);
}

#[test]
fn merge_drop_list_protects_goal_files_and_incoming_items() {
    let data = TempDir::new().expect("data");
    let (mut st, _) =
        MemoryStore::open(data.path(), "ws_drop_protect", OpenMode::Write).expect("open");
    st.save_handoff(
        &make_input(
            "main",
            "Goal A",
            &["done-1"],
            &["blk-1"],
            &["step-1"],
            &["src/lib.rs"],
            100,
        ),
        HandoffMode::Replace,
        &[],
    )
    .expect("seed");

    let out = st
        .save_handoff(
            &make_input(
                "main",
                "Goal B",
                &["done-1"],
                &["blk-1"],
                &["step-1"],
                &[],
                200,
            ),
            HandoffMode::Merge,
            &s(&["Goal A", "src/lib.rs", "done-1", "blk-1", "step-1"]),
        )
        .expect("merge");

    let active = st.get_active_handoff("main").expect("get").expect("active");
    let card: HandoffCard = serde_json::from_str(&active.content).expect("card json");
    assert_eq!(card.goal, "Goal A; Goal B");
    assert_eq!(active.referenced_files, vec!["src/lib.rs"]);
    assert_eq!(card.completed, vec!["done-1"]);
    assert_eq!(card.blockers, vec!["blk-1"]);
    assert_eq!(card.next_steps, vec!["step-1"]);
    assert_eq!(out.unmatched_drops, vec!["Goal A", "src/lib.rs"]);
}

#[test]
fn merge_drop_list_sanitizes_items_without_counting_redactions() {
    let data = TempDir::new().expect("data");
    let (mut st, _) = MemoryStore::open(data.path(), "ws_drop_san", OpenMode::Write).expect("open");
    let seed = st
        .save_handoff(
            &make_input(
                "main",
                "G",
                &[],
                &[],
                &["rotate .env file", "keep-me"],
                &[],
                100,
            ),
            HandoffMode::Replace,
            &[],
        )
        .expect("seed");
    assert_eq!(seed.redacted_count, 1);
    assert_eq!(
        active_card(&st, "main").next_steps,
        vec!["rotate [REDACTED_PATH] file", "keep-me"]
    );

    let out = st
        .save_handoff(
            &make_input("main", "G", &[], &[], &[], &[], 200),
            HandoffMode::Merge,
            &s(&["  rotate .env file  ", "missing .env path"]),
        )
        .expect("merge");
    assert_eq!(out.redacted_count, 0);
    assert_eq!(active_card(&st, "main").next_steps, vec!["keep-me"]);
    assert_eq!(out.unmatched_drops, vec!["missing [REDACTED_PATH] path"]);
}

#[test]
fn merge_drop_list_dedups_unmatched_in_input_order() {
    let data = TempDir::new().expect("data");
    let (mut st, _) =
        MemoryStore::open(data.path(), "ws_drop_order", OpenMode::Write).expect("open");
    st.save_handoff(
        &make_input("main", "G", &[], &[], &["on-card"], &[], 100),
        HandoffMode::Replace,
        &[],
    )
    .expect("seed");

    let out = st
        .save_handoff(
            &make_input("main", "G", &[], &[], &[], &[], 200),
            HandoffMode::Merge,
            &s(&["  beta  ", "alpha", "beta", "", "   ", "gamma", "alpha"]),
        )
        .expect("merge");
    assert_eq!(out.unmatched_drops, vec!["beta", "alpha", "gamma"]);
}

#[test]
fn merge_drop_list_overflow_still_rejects_and_reports_post_drop_ground_truth() {
    let data = TempDir::new().expect("data");
    let (mut st, _) =
        MemoryStore::open(data.path(), "ws_drop_overflow", OpenMode::Write).expect("open");
    let big_a = format!("a-{}", "x".repeat(580));
    let big_b = format!("b-{}", "y".repeat(580));
    st.save_handoff(
        &make_input("main", "G", &[], &[], &[&big_a, &big_b], &[], 100),
        HandoffMode::Replace,
        &[],
    )
    .expect("seed");
    let before = st.get_active_handoff("main").expect("get").expect("active");

    let huge_new = format!("c-{}", "z".repeat(700));
    let err = st
        .save_handoff(
            &make_input("main", "G", &[], &[], &[&huge_new], &[], 200),
            HandoffMode::Merge,
            std::slice::from_ref(&big_a),
        )
        .expect_err("must still reject when post-drop card exceeds cap");
    match err {
        StoreError::HandoffTooLong {
            actual,
            max,
            ground_truth,
        } => {
            assert_eq!(max, MAX_HANDOFF_CHARS);
            assert!(actual > MAX_HANDOFF_CHARS);
            assert!(!ground_truth.contains(&big_a));
            assert!(ground_truth.contains(&big_b));
            assert!(ground_truth.contains(&huge_new));
        }
        other => panic!("expected HandoffTooLong, got {other:?}"),
    }

    let after = st.get_active_handoff("main").expect("get").expect("active");
    assert_eq!((after.id, after.content), (before.id, before.content));
}

#[test]
fn cli_and_mcp_drop_list_output_formatting_and_schema() {
    let data = TempDir::new().expect("data");
    let run_dir = TempDir::new().expect("run");
    let home = TempDir::new().expect("home");
    let repo = TempDir::new().expect("repo");
    init_repo(repo.path());

    let cli = |args: &[&str]| {
        cargo_bin_cmd!("session-memory")
            .current_dir(repo.path())
            .env("XDG_DATA_HOME", data.path())
            .env("XDG_RUNTIME_DIR", run_dir.path())
            .env("HOME", home.path())
            .env_remove("SESSION_MEMORY_DISABLED")
            .env_remove("SESSION_MEMORY_INJECT")
            .args(args)
            .output()
            .expect("cli")
    };

    assert!(
        cli(&["handoff", "--goal", "G", "--next", "a", "--next", "b"])
            .status
            .success()
    );

    // Matching drop only: CLI must not print the unmatched-drops line.
    let matched = cli(&["handoff", "--merge", "--goal", "G", "--drop", "a"]);
    assert!(matched.status.success(), "{matched:?}");
    let matched_out = String::from_utf8_lossy(&matched.stdout);
    assert!(
        !matched_out.contains("未在交接卡上找到要拿掉的項目"),
        "{matched_out}"
    );

    // Multiple unmatched drops (with duplicate): CLI joins them with "、" in order.
    let unmatched = cli(&[
        "handoff", "--merge", "--goal", "G", "--drop", "m1", "--drop", "m2", "--drop", "m1",
    ]);
    assert!(unmatched.status.success(), "{unmatched:?}");
    let unmatched_out = String::from_utf8_lossy(&unmatched.stdout);
    assert!(
        unmatched_out.contains("未在交接卡上找到要拿掉的項目：m1、m2"),
        "{unmatched_out}"
    );

    // Replace with whitespace-only --drop must succeed.
    let ws_replace = cli(&["handoff", "--goal", "G", "--next", "b", "--drop", "   "]);
    assert!(ws_replace.status.success(), "{ws_replace:?}");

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
    let mut rpc = |req: Value| -> Value {
        writeln!(stdin, "{req}").expect("write");
        stdin.flush().expect("flush");
        let mut line = String::new();
        stdout.read_line(&mut line).expect("read");
        serde_json::from_str(&line).expect("json")
    };

    let _ = rpc(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"capabilities":{}}}));

    // Verify tools/list exposes drop array<string> on memory_handoff.
    let list = rpc(json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}));
    let handoff_tool = list["result"]["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .find(|t| t["name"] == "memory_handoff")
        .expect("memory_handoff schema");
    assert_eq!(
        handoff_tool["inputSchema"]["properties"]["drop"],
        json!({"type": "array", "items": {"type": "string"}})
    );

    let mut call = |id: u32, args: Value| -> Value {
        rpc(json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": {"name": "memory_handoff", "arguments": args}
        }))
    };

    // Matching drop only: MCP response must not include unmatched suffix.
    let m_ok = call(3, json!({"goal": "G", "mode": "merge", "drop": ["b"]}));
    assert_ne!(m_ok["result"]["isError"], true, "{m_ok}");
    let m_ok_txt = m_ok["result"]["content"][0]["text"].as_str().unwrap_or("");
    assert!(
        !m_ok_txt.contains("drop items not on the card"),
        "{m_ok_txt}"
    );

    // Multiple unmatched drops (with duplicate): MCP response joins with " | " in order.
    let m_unmatched = call(
        4,
        json!({"goal": "G", "mode": "merge", "drop": ["u1", "u2", "u1"]}),
    );
    assert_ne!(m_unmatched["result"]["isError"], true, "{m_unmatched}");
    let m_unmatched_txt = m_unmatched["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or("");
    assert!(
        m_unmatched_txt.ends_with("; drop items not on the card: u1 | u2"),
        "{m_unmatched_txt}"
    );

    // Replace with whitespace-only drop list succeeds in MCP.
    let m_ws_replace = call(5, json!({"goal": "G", "drop": ["", "  "]}));
    assert_ne!(m_ws_replace["result"]["isError"], true, "{m_ws_replace}");

    drop(stdin);
    let _ = child.wait();
}
