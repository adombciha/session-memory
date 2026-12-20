use std::fs;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use assert_cmd::cargo::cargo_bin_cmd;
use serde_json::{json, Value};
use tempfile::TempDir;

use session_memory::adapters::adapter_for;
use session_memory::config::{
    HarnessKind, HookPhase, MemoryScope, MemoryStatus, MAX_HANDOFF_CHARS, MAX_PIN_CHARS,
    MAX_REFERENCED_FILES, MAX_REFERENCED_FILE_CHARS, MAX_SEARCH_TOKENS,
};
use session_memory::git;
use session_memory::retrieve::estimate_tokens;
use session_memory::store::{MemoryStore, OpenMode};

struct EnvCtx {
    _tmp: TempDir,
    xdg_data: PathBuf,
    xdg_runtime: PathBuf,
    home: PathBuf,
    repo: PathBuf,
}

impl EnvCtx {
    fn new() -> Self {
        let tmp = TempDir::new().expect("tempdir");
        let xdg_data = tmp.path().join("xdg-data");
        let xdg_runtime = tmp.path().join("xdg-runtime");
        let home = tmp.path().join("home");
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&home).expect("mkdir home");
        init_git_repo(&repo);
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

    fn seeded_dir(&self) -> PathBuf {
        self.xdg_runtime.join("session-memory").join("seeded")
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

    fn run_cli(&self, args: &[&str]) -> String {
        let out = self.cmd().args(args).assert().success();
        String::from_utf8(out.get_output().stdout.clone()).expect("utf8 stdout")
    }

    fn run_hook(&self, h: &str, p: &str, stdin: &str, env: &[(&str, &str)]) -> String {
        let mut cmd = self.cmd();
        for (k, v) in env {
            cmd.env(k, v);
        }
        let out = cmd
            .args(["hook", h, p])
            .write_stdin(stdin)
            .assert()
            .success();
        String::from_utf8(out.get_output().stdout.clone())
            .expect("utf8 stdout")
            .trim_end_matches('\n')
            .to_string()
    }

    fn active_count_on(&self, branch: &str) -> usize {
        let ws = git::resolve_workspace(&self.repo, false);
        let st = MemoryStore::open(&self.data_dir(), &ws.workspace_id, OpenMode::Read)
            .expect("open")
            .0;
        st.list_memories_for_show(None)
            .expect("show")
            .iter()
            .filter(|r| r.branch == branch && r.status == MemoryStatus::Active)
            .count()
    }
}

fn git_ok(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn init_git_repo(dir: &Path) {
    fs::create_dir_all(dir.join("src")).expect("mkdir src");
    git_ok(dir, &["init", "-b", "main"]);
    git_ok(dir, &["config", "user.name", "Test Bot"]);
    git_ok(dir, &["config", "user.email", "test@example.invalid"]);
    fs::write(dir.join("README.md"), "# demo\n").expect("write readme");
    fs::write(dir.join("src/lib.rs"), "pub fn ok() {}\n").expect("write lib");
    git_ok(dir, &["add", "."]);
    git_ok(dir, &["commit", "-m", "initial commit"]);
}

fn fixture_with_cwd(name: &str, h: HarnessKind, p: HookPhase, cwd: &Path) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name);
    let raw = fs::read_to_string(&path).expect("read fixture");
    adapter_for(h)
        .parse_hook_stdin(p, &raw)
        .expect("raw fixture parses");
    raw.replace("/tmp/session-memory-fixture", &cwd.to_string_lossy())
}

struct McpProc {
    child: Child,
    stdin: BufWriter<ChildStdin>,
    stdout: BufReader<ChildStdout>,
}

impl McpProc {
    fn spawn_init(ctx: &EnvCtx, extra_env: &[(&str, &str)], roots: bool) -> (Self, Value) {
        let bin = assert_cmd::cargo::cargo_bin!("session-memory");
        let mut cmd = Command::new(bin);
        cmd.arg("mcp")
            .env("XDG_DATA_HOME", &ctx.xdg_data)
            .env("XDG_RUNTIME_DIR", &ctx.xdg_runtime)
            .env("HOME", &ctx.home)
            .env_remove("SESSION_MEMORY_DISABLED")
            .env_remove("SESSION_MEMORY_INJECT")
            .current_dir(&ctx.repo)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().expect("spawn mcp");
        let stdin = BufWriter::new(child.stdin.take().expect("stdin"));
        let stdout = BufReader::new(child.stdout.take().expect("stdout"));
        let mut proc = Self {
            child,
            stdin,
            stdout,
        };
        let caps = if roots {
            json!({"roots": {"listChanged": true}})
        } else {
            json!({})
        };
        proc.send(&json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"capabilities": caps}}));
        let init = proc.recv();
        proc.send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        (proc, init)
    }

    fn send(&mut self, msg: &Value) {
        serde_json::to_writer(&mut self.stdin, msg).expect("write json");
        self.stdin.write_all(b"\n").expect("newline");
        self.stdin.flush().expect("flush");
    }

    fn recv(&mut self) -> Value {
        let mut line = String::new();
        let n = self.stdout.read_line(&mut line).expect("read line");
        assert!(n > 0, "unexpected EOF from mcp server");
        serde_json::from_str(line.trim()).expect("parse mcp json")
    }

    fn call_tool(&mut self, id: i64, name: &str, args: Value) -> Value {
        self.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": { "name": name, "arguments": args }
        }));
        self.recv()
    }

    fn close(mut self) {
        drop(self.stdin);
        assert!(self.child.wait().expect("wait mcp").success());
    }
}

fn tool_txt(resp: &Value) -> &str {
    resp.pointer("/result/content/0/text")
        .and_then(Value::as_str)
        .expect("tool text")
}

fn tool_is_err(resp: &Value) -> bool {
    resp.pointer("/result/isError").and_then(Value::as_bool) == Some(true)
}

#[test]
fn three_harness_hook_fixtures_and_turn2_skip_behavior() {
    let ctx = EnvCtx::new();
    ctx.run_cli(&[
        "note",
        "--scope",
        "repo",
        "--kind",
        "habit",
        "--pin",
        "Seeded habit alpha",
    ]);

    // 1. Claude: start injects once, Turn-2 skips, resume/clear/compact skip, stop_hook_active skips maintenance.
    let claude_start = fixture_with_cwd(
        "claude_start.json",
        HarnessKind::Claude,
        HookPhase::Start,
        &ctx.repo,
    );
    let v1: Value =
        serde_json::from_str(&ctx.run_hook("claude", "start", &claude_start, &[])).expect("json");
    assert_eq!(v1["hookSpecificOutput"]["hookEventName"], "SessionStart");
    let c_ctx = v1["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .expect("ctx");
    assert!(c_ctx.contains("<session-memory-context") && c_ctx.contains("Seeded habit alpha"));
    assert_eq!(ctx.run_hook("claude", "start", &claude_start, &[]), "");

    let claude_resume = fixture_with_cwd(
        "claude_resume.json",
        HarnessKind::Claude,
        HookPhase::Start,
        &ctx.repo,
    );
    assert_eq!(ctx.run_hook("claude", "start", &claude_resume, &[]), "");
    for src in ["clear", "compact"] {
        let p =
            json!({"cwd": ctx.repo, "session_id": format!("c-{src}"), "source": src}).to_string();
        assert_eq!(ctx.run_hook("claude", "start", &p, &[]), "");
    }

    git_ok(&ctx.repo, &["checkout", "-b", "feat/stale-hook"]);
    ctx.run_cli(&["note", "--scope", "branch", "Ephemeral branch note"]);
    git_ok(&ctx.repo, &["checkout", "main"]);
    git_ok(&ctx.repo, &["branch", "-D", "feat/stale-hook"]);

    let stop_active =
        json!({"cwd": ctx.repo, "session_id": "claude-sess-1", "stop_hook_active": true})
            .to_string();
    assert_eq!(ctx.run_hook("claude", "stop", &stop_active, &[]), "{}");
    assert_eq!(ctx.active_count_on("feat/stale-hook"), 1);

    let claude_stop = fixture_with_cwd(
        "claude_stop.json",
        HarnessKind::Claude,
        HookPhase::Stop,
        &ctx.repo,
    );
    assert_eq!(ctx.run_hook("claude", "stop", &claude_stop, &[]), "{}");
    assert_eq!(ctx.active_count_on("feat/stale-hook"), 0);

    // 2. Codex: start injects once, Turn-2 and resume skip, stop returns "{}".
    let codex_start = fixture_with_cwd(
        "codex_start.json",
        HarnessKind::Codex,
        HookPhase::Start,
        &ctx.repo,
    );
    let cx1: Value =
        serde_json::from_str(&ctx.run_hook("codex", "start", &codex_start, &[])).expect("cx json");
    assert!(cx1["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .expect("ctx")
        .contains("Seeded habit alpha"));
    assert_eq!(ctx.run_hook("codex", "start", &codex_start, &[]), "");
    let cx_res =
        json!({"cwd": ctx.repo, "session_id": "codex-resume-1", "source": "resume"}).to_string();
    assert_eq!(ctx.run_hook("codex", "start", &cx_res, &[]), "");
    let codex_stop = fixture_with_cwd(
        "codex_stop.json",
        HarnessKind::Codex,
        HookPhase::Stop,
        &ctx.repo,
    );
    assert_eq!(ctx.run_hook("codex", "stop", &codex_stop, &[]), "{}");

    // 3. Agy: Turn 1 injects and writes 0o600 marker; Turn 2 short-circuits via marker even with DB absent.
    let agy_start = fixture_with_cwd(
        "agy_preinvocation.json",
        HarnessKind::Agy,
        HookPhase::Start,
        &ctx.repo,
    );
    let agy1: Value =
        serde_json::from_str(&ctx.run_hook("agy", "start", &agy_start, &[])).expect("agy json");
    assert!(agy1["injectSteps"][0]["systemMessage"]["systemMessage"]
        .as_str()
        .expect("sys")
        .contains("Seeded habit alpha"));
    let marker = ctx.seeded_dir().join("agy-agy-conv-1");
    assert!(marker.exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&marker).expect("m").permissions().mode() & 0o777,
            0o600
        );
    }

    let ws = git::resolve_workspace(&ctx.repo, false);
    let db_path = ctx
        .data_dir()
        .join("workspaces")
        .join(&ws.workspace_id)
        .join("memory.db");
    fs::remove_file(&db_path).expect("rm db");
    assert_eq!(ctx.run_hook("agy", "start", &agy_start, &[]), "{}");
    assert!(!db_path.exists());

    let agy_stop = fixture_with_cwd(
        "agy_stop.json",
        HarnessKind::Agy,
        HookPhase::Stop,
        &ctx.repo,
    );
    assert_eq!(ctx.run_hook("agy", "stop", &agy_stop, &[]), "{}");

    // Traversal conversationId is sanitized inside seeded_dir.
    let trav_in =
        json!({"conversationId": "../../evil/conv", "workspacePaths": [ctx.repo]}).to_string();
    let trav_out: Value =
        serde_json::from_str(&ctx.run_hook("agy", "start", &trav_in, &[])).expect("trav");
    assert!(trav_out["injectSteps"][0]["systemMessage"]["systemMessage"].is_string());
    assert!(ctx.seeded_dir().join("agy-____evil_conv").exists());
}

#[test]
fn shadow_mode_exemption_and_pilot_gates() {
    let ctx = EnvCtx::new();
    ctx.run_cli(&["note", "--scope", "repo", "Gate test memory"]);

    let claude_in = json!({"cwd": ctx.repo, "session_id": "sh-c", "source": "startup"}).to_string();
    let codex_in = json!({"cwd": ctx.repo, "session_id": "sh-x", "source": "startup"}).to_string();
    let agy_in = json!({"conversationId": "sh-a", "workspacePaths": [ctx.repo]}).to_string();
    let shadow = [("SESSION_MEMORY_INJECT", "0")];
    assert_eq!(ctx.run_hook("claude", "start", &claude_in, &shadow), "");
    assert_eq!(ctx.run_hook("codex", "start", &codex_in, &shadow), "");
    assert_eq!(ctx.run_hook("agy", "start", &agy_in, &shadow), "{}");
    assert!(!ctx.seeded_dir().join("agy-sh-a").exists());

    // Stop maintenance & MCP memory_bootstrap still work under SESSION_MEMORY_INJECT=0.
    git_ok(&ctx.repo, &["checkout", "-b", "feat/shadow-stale"]);
    ctx.run_cli(&["note", "--scope", "branch", "shadow branch note"]);
    git_ok(&ctx.repo, &["checkout", "main"]);
    git_ok(&ctx.repo, &["branch", "-D", "feat/shadow-stale"]);
    let claude_stop =
        json!({"cwd": ctx.repo, "session_id": "sh-c", "stop_hook_active": false}).to_string();
    assert_eq!(ctx.run_hook("claude", "stop", &claude_stop, &shadow), "{}");
    assert_eq!(ctx.active_count_on("feat/shadow-stale"), 0);

    let (mut mcp, _) = McpProc::spawn_init(&ctx, &shadow, false);
    let boot = mcp.call_tool(2, "memory_bootstrap", json!({}));
    assert!(!tool_is_err(&boot) && tool_txt(&boot).contains("Gate test memory"));
    mcp.close();

    // SESSION_MEMORY_DISABLED=1 exempts hooks and MCP (reads -> "", writes -> isError: true).
    let dis = [("SESSION_MEMORY_DISABLED", "1")];
    assert_eq!(ctx.run_hook("claude", "start", &claude_in, &dis), "");
    assert_eq!(ctx.run_hook("agy", "start", &agy_in, &dis), "{}");
    let (mut mcp_dis, _) = McpProc::spawn_init(&ctx, &dis, false);
    assert_eq!(
        tool_txt(&mcp_dis.call_tool(2, "memory_bootstrap", json!({}))),
        ""
    );
    assert_eq!(
        tool_txt(&mcp_dis.call_tool(3, "memory_search", json!({"query": "Gate"}))),
        ""
    );
    assert!(tool_is_err(&mcp_dis.call_tool(
        4,
        "memory_pin",
        json!({"scope": "repo_durable", "kind": "note", "content": "x"})
    )));
    assert!(tool_is_err(&mcp_dis.call_tool(
        5,
        "memory_handoff",
        json!({"goal": "x"})
    )));
    mcp_dis.close();

    // pause / pause --off.
    ctx.run_cli(&["pause"]);
    assert!(ctx.data_dir().join("paused").exists());
    assert_eq!(ctx.run_hook("claude", "start", &claude_in, &[]), "");
    ctx.run_cli(&["pause", "--off"]);
    assert!(!ctx.data_dir().join("paused").exists());

    // Default ignore_paths exempts nested */.cache/auto-improve/*.
    let nested = ctx._tmp.path().join(".cache/auto-improve/wt-1/repo");
    init_git_repo(&nested);
    let nested_in = json!({"cwd": nested, "session_id": "ign-1", "source": "startup"}).to_string();
    assert_eq!(ctx.run_hook("claude", "start", &nested_in, &[]), "");

    // Partial config.json pilot_paths gate.
    fs::create_dir_all(ctx.data_dir()).expect("mk data");
    fs::write(
        ctx.data_dir().join("config.json"),
        r#"{"pilot_paths": ["/nonexistent/pilot/*"]}"#,
    )
    .expect("cfg");
    let p_skip = json!({"cwd": ctx.repo, "session_id": "p-skip", "source": "startup"}).to_string();
    assert_eq!(ctx.run_hook("claude", "start", &p_skip, &[]), "");

    let repo_glob = format!("{}*", ctx.repo.to_string_lossy());
    fs::write(
        ctx.data_dir().join("config.json"),
        json!({"pilot_paths": [repo_glob]}).to_string(),
    )
    .expect("cfg2");
    let p_ok_in = json!({"cwd": ctx.repo, "session_id": "p-ok", "source": "startup"}).to_string();
    assert!(ctx
        .run_hook("claude", "start", &p_ok_in, &[])
        .contains("Gate test memory"));
}

#[test]
fn hook_fail_open_on_invalid_json_logs_diag() {
    let ctx = EnvCtx::new();
    assert_eq!(ctx.run_hook("claude", "start", "{invalid-json", &[]), "");
    assert_eq!(ctx.run_hook("agy", "start", "{invalid-json", &[]), "{}");
    assert_eq!(ctx.run_hook("codex", "stop", "{invalid-json", &[]), "{}");

    let diag = fs::read_to_string(ctx.data_dir().join("diag.jsonl")).expect("diag");
    let lines: Vec<Value> = diag
        .lines()
        .map(|l| serde_json::from_str(l).expect("json"))
        .collect();
    assert_eq!(lines.len(), 3);
    assert!(lines.iter().all(|v| v["outcome"] == "error"));
}

#[test]
fn operator_cli_all_12_subcommands() {
    let ctx = EnvCtx::new();
    assert_eq!(
        ctx.run_cli(&["--version"]).trim(),
        format!("session-memory {}", env!("CARGO_PKG_VERSION"))
    );

    ctx.run_cli(&[
        "note",
        "--scope",
        "repo",
        "--kind",
        "habit",
        "--pin",
        "--file",
        "src/lib.rs",
        "Always format before check",
    ]);
    ctx.run_cli(&[
        "note",
        "--scope",
        "branch",
        "--kind",
        "gotcha",
        "Watch branch state",
    ]);

    let show = ctx.run_cli(&["show", "--branch", "all"]);
    assert!(show.contains("[git] branch=main"));
    assert!(show.contains("Always format before check") && show.contains("Watch branch state"));

    let search = ctx.run_cli(&["search", "format", "--limit", "5", "--explain", "--cold"]);
    assert!(search.contains("Always format before check") && search.contains("explain [mem:1]"));
    ctx.cmd()
        .args(["search", "format", "--limit", "9"])
        .assert()
        .failure();

    ctx.run_cli(&["pin", "1", "--unpin"]);
    ctx.run_cli(&["pin", "1"]);

    let _ = ctx.run_hook(
        "claude",
        "start",
        &json!({"cwd": ctx.repo, "session_id": "tr-1", "source": "startup"}).to_string(),
        &[],
    );
    assert!(ctx
        .run_cli(&["trace", "--last"])
        .contains("trigger=bootstrap"));
    assert!(ctx.run_cli(&["trace", "--id", "1"]).contains("id=1"));

    ctx.run_cli(&["forget", "2"]);
    assert!(!ctx.run_cli(&["show"]).contains("Watch branch state"));

    for (rel, body) in [
        (".claude/settings.json", "{\"hooks\":{\"SessionStart\":[]}}"),
        (".claude.json", "{\"mcpServers\":{\"session-memory\":{}}}"),
        (".codex/hooks.json", "{}"),
        (".codex/config.toml", "[mcp_servers.session-memory]\n"),
        (".gemini/config/hooks.json", "{}"),
        (".gemini/config/mcp_config.json", "{}"),
    ] {
        let p = ctx.home.join(rel);
        fs::create_dir_all(p.parent().expect("p")).expect("mk");
        fs::write(p, body).expect("w");
    }
    let doc = ctx.run_cli(&["doctor", "--verify"]);
    assert!(
        doc.contains("registry.sqlite quick_check: ok")
            && doc.contains("memory.db quick_check: ok")
    );
    assert!(doc.contains("Claude Hooks") && doc.contains("Agy MCP"));

    ctx.run_cli(&["gc", "--dry-run"]);
    ctx.run_cli(&["gc", "--prune"]);

    let normal_hooks = ctx.run_cli(&["hooks", "print"]);
    assert!(!normal_hooks.contains("SESSION_MEMORY_INJECT=0"));
    assert!(normal_hooks.contains("hook claude start") && normal_hooks.contains("hook agy start"));
    for line in normal_hooks
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
    {
        assert!(
            !line.contains("~/"),
            "resolved bin must not contain ~/: {line}"
        );
    }

    let shadow_hooks = ctx.run_cli(&["hooks", "print", "--shadow"]);
    assert_eq!(shadow_hooks.matches("SESSION_MEMORY_INJECT=0 ").count(), 3);
    assert!(
        shadow_hooks.contains("hook claude start")
            && shadow_hooks.contains("hook codex start")
            && shadow_hooks.contains("hook agy start")
    );
    for line in shadow_hooks
        .lines()
        .filter(|l| (l.contains("hook ") && l.contains(" stop")) || l.contains("\"mcp\""))
    {
        assert!(
            !line.contains("SESSION_MEMORY_INJECT=0"),
            "Stop/MCP must not be shadowed: {line}"
        );
    }
}

#[test]
fn mcp_stdio_jsonrpc_end_to_end() {
    let ctx = EnvCtx::new();
    let space_repo = ctx._tmp.path().join("space repo");
    init_git_repo(&space_repo);
    let space_uri = format!(
        "file://{}",
        space_repo.to_string_lossy().replace(' ', "%20")
    );

    // Session A: initialize with capabilities.roots -> tools/list -> roots/list round-trip -> validations -> fallback.
    let (mut mcp, init) = McpProc::spawn_init(&ctx, &[], true);
    assert_eq!(init["result"]["protocolVersion"], "2024-11-05");
    assert_eq!(
        init["result"]["serverInfo"]["version"],
        env!("CARGO_PKG_VERSION")
    );

    mcp.send(&json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}));
    assert_eq!(
        mcp.recv()["result"]["tools"]
            .as_array()
            .expect("tools")
            .len(),
        4
    );

    // 1. roots/list round-trip with %20 percent-encoded URI routes memory_pin to space_repo.
    mcp.send(&json!({
        "jsonrpc": "2.0", "id": 3, "method": "tools/call",
        "params": {"name": "memory_pin", "arguments": {"scope": "repo_durable", "kind": "habit", "content": "Space repo habit"}}
    }));
    let roots_req = mcp.recv();
    assert_eq!(roots_req["method"], "roots/list");
    mcp.send(&json!({"jsonrpc": "2.0", "id": roots_req["id"], "result": {"roots": [{"uri": space_uri}]}}));
    let pin_resp = mcp.recv();
    assert_eq!(pin_resp["id"], 3);
    assert!(!tool_is_err(&pin_resp));

    let space_ws = git::resolve_workspace(&space_repo, false);
    let space_st = MemoryStore::open(&ctx.data_dir(), &space_ws.workspace_id, OpenMode::Read)
        .expect("space")
        .0;
    let space_recs = space_st.list_active_repo_durable().expect("space recs");
    assert_eq!(space_recs.len(), 1);
    assert!(!space_recs[0].pinned && space_recs[0].branch.is_empty());
    drop(space_st);

    // 2. memory_handoff excludes referenced_files from 1200-char sum and sanitizes .env.
    let mut ho_files: Vec<String> = (0..10)
        .map(|i| format!("src/{}_{}.rs", "p".repeat(80), i))
        .collect();
    ho_files.push(".env".to_string());
    let ho_ok = mcp.call_tool(4, "memory_handoff", json!({
        "cwd": ctx.repo, "goal": "a".repeat(600), "next_steps": ["b".repeat(600)], "referenced_files": ho_files
    }));
    assert!(!tool_is_err(&ho_ok));

    let main_ws = git::resolve_workspace(&ctx.repo, false);
    let main_st = MemoryStore::open(&ctx.data_dir(), &main_ws.workspace_id, OpenMode::Read)
        .expect("main")
        .0;
    let ho_rec = main_st
        .get_active_handoff("main")
        .expect("get")
        .expect("handoff");
    assert!(
        !ho_rec.referenced_files.contains(&".env".to_string())
            && ho_rec.content.contains("\"goal\"")
    );
    drop(main_st);

    // 3. Validation & root-guard error cases (isError: true).
    let too_many: Vec<String> = (0..=MAX_REFERENCED_FILES)
        .map(|i| format!("f{i}.rs"))
        .collect();
    let long_file = format!("src/{}.rs", "x".repeat(MAX_REFERENCED_FILE_CHARS));
    for (id, name, args) in [
        (5, "memory_handoff", json!({"cwd": ctx.repo, "goal": "   "})),
        (
            6,
            "memory_handoff",
            json!({"cwd": ctx.repo, "goal": "x".repeat(MAX_HANDOFF_CHARS + 1)}),
        ),
        (
            7,
            "memory_handoff",
            json!({"cwd": ctx.repo, "goal": "ok", "referenced_files": too_many}),
        ),
        (
            8,
            "memory_handoff",
            json!({"cwd": ctx.repo, "goal": "ok", "referenced_files": [long_file]}),
        ),
        (
            9,
            "memory_pin",
            json!({"cwd": ctx.repo, "scope": "repo_durable", "kind": "note", "content": "y".repeat(MAX_PIN_CHARS + 1)}),
        ),
        (
            10,
            "memory_pin",
            json!({"cwd": ctx.repo, "scope": "repo_durable", "kind": "note", "content": "ok", "referenced_files": too_many}),
        ),
        (
            11,
            "memory_pin",
            json!({"cwd": ctx.home, "scope": "repo_durable", "kind": "note", "content": "home write"}),
        ),
        (
            12,
            "memory_handoff",
            json!({"cwd": "/", "goal": "root write"}),
        ),
    ] {
        assert!(
            tool_is_err(&mcp.call_tool(id, name, args)),
            "expected isError:true for {name} id={id}"
        );
    }

    // 4. memory_bootstrap logs injection without mutating session_cursors.seeded.
    let boot = mcp.call_tool(13, "memory_bootstrap", json!({"cwd": ctx.repo}));
    assert!(!tool_is_err(&boot) && tool_txt(&boot).contains("<session-memory-context"));
    let st_chk = MemoryStore::open(&ctx.data_dir(), &main_ws.workspace_id, OpenMode::Read)
        .expect("chk")
        .0;
    let inj = st_chk.get_last_injection().expect("inj").expect("some inj");
    assert_eq!(
        (
            inj.harness.as_str(),
            inj.session_id.as_str(),
            inj.trigger.as_str()
        ),
        ("mcp", "mcp", "bootstrap")
    );
    assert!(!st_chk
        .get_session_seeded(HarnessKind::Claude, "mcp")
        .expect("seeded"));
    drop(st_chk);

    // 5. roots/list error falls back to spawn cwd (ctx.repo) for memory_search (limit <=5, <=800 tokens).
    mcp.send(&json!({"jsonrpc": "2.0", "id": 14, "method": "tools/call", "params": {"name": "memory_search", "arguments": {"query": "aaaa", "limit": 99}}}));
    let roots_req2 = mcp.recv();
    assert_eq!(roots_req2["method"], "roots/list");
    mcp.send(&json!({"jsonrpc": "2.0", "id": roots_req2["id"], "error": {"code": -32601, "message": "unsupported"}}));
    let search_resp = mcp.recv();
    assert!(
        !tool_is_err(&search_resp) && estimate_tokens(tool_txt(&search_resp)) <= MAX_SEARCH_TOKENS
    );

    // 6. Detached HEAD refuses memory_handoff.
    git_ok(&ctx.repo, &["checkout", "--detach", "HEAD"]);
    assert!(tool_is_err(&mcp.call_tool(
        15,
        "memory_handoff",
        json!({"cwd": ctx.repo, "goal": "fail on detached"})
    )));
    mcp.close();

    // Session B: initialize WITHOUT capabilities.roots skips roots/list and uses spawn cwd directly.
    let (mut mcp_no_roots, _) = McpProc::spawn_init(&ctx, &[], false);
    let pin_b = mcp_no_roots.call_tool(
        2,
        "memory_pin",
        json!({"scope": "repo_durable", "kind": "note", "content": "No roots fallback"}),
    );
    assert_eq!(pin_b["id"], 2);
    assert!(!tool_is_err(&pin_b));
    mcp_no_roots.close();

    let st_b = MemoryStore::open(&ctx.data_dir(), &main_ws.workspace_id, OpenMode::Read)
        .expect("b")
        .0;
    assert!(st_b
        .list_active_repo_durable()
        .expect("l")
        .iter()
        .any(|r| r.scope == MemoryScope::RepoDurable && r.content == "No roots fallback"));
}
