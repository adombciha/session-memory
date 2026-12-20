//! Handoff merge drop list: removes existing card items by exact trimmed text (split from handoff_merge.rs to keep files under 800 lines).

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Stdio};

use assert_cmd::cargo::cargo_bin_cmd;
use serde_json::{json, Value};
use tempfile::TempDir;

use session_memory::config::{HandoffCard, MAX_HANDOFF_CHARS};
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
