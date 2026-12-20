use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde::Deserialize;
use serde_json::{json, Value};
use thiserror::Error;

use crate::config::{
    self, Config, HandoffCard, MemoryKind, MemoryOrigin, MemoryScope, MAX_HANDOFF_CHARS,
    MAX_PIN_CHARS, MAX_REFERENCED_FILES, MAX_REFERENCED_FILE_CHARS,
};
use crate::git::{self, WorkspaceInfo};
use crate::hygiene;
use crate::retrieve::{self, SearchParams};
use crate::store::{
    self, MemoryStore, OpenMode, ReplaceHandoffInput, StoreError, UpsertMemoryInput,
};

const TOOL_SCHEMAS_JSON: &str = r#"[
  {"name":"memory_bootstrap","description":"Return the Turn-1 advisory context block on demand.","inputSchema":{"type":"object","properties":{"cwd":{"type":"string"}},"additionalProperties":false}},
  {"name":"memory_search","description":"Search workspace habits, gotchas, and handoffs (FTS5 trigram + <3-char fallback).","inputSchema":{"type":"object","required":["query"],"properties":{"cwd":{"type":"string"},"query":{"type":"string"},"synonyms":{"type":"array","items":{"type":"string"}},"paths":{"type":"array","items":{"type":"string"}},"error_tokens":{"type":"array","items":{"type":"string"}},"branch":{"type":"string"},"include_cold":{"type":"boolean","default":false},"limit":{"type":"integer","minimum":1,"maximum":5,"default":5}},"additionalProperties":false}},
  {"name":"memory_handoff","description":"Replace or atomically merge the active branch handoff card (sum of trimmed fields <=1200 chars). Merge may take a drop list: existing items equal after trimming are removed.","inputSchema":{"type":"object","required":["goal"],"properties":{"cwd":{"type":"string"},"branch":{"type":"string"},"mode":{"type":"string","enum":["replace","merge"],"default":"replace"},"goal":{"type":"string"},"completed":{"type":"array","items":{"type":"string"}},"blockers":{"type":"array","items":{"type":"string"}},"next_steps":{"type":"array","items":{"type":"string"}},"referenced_files":{"type":"array","items":{"type":"string"}},"drop":{"type":"array","items":{"type":"string"}}},"additionalProperties":false}},
  {"name":"memory_pin","description":"Save a repo/branch habit, gotcha, or note (<=800 chars, writes pinned=0; human CLI sets pinned=1).","inputSchema":{"type":"object","required":["scope","kind","content"],"properties":{"cwd":{"type":"string"},"scope":{"type":"string","enum":["repo_durable","branch_ephemeral"]},"kind":{"type":"string","enum":["habit","gotcha","note"]},"content":{"type":"string"},"referenced_files":{"type":"array","items":{"type":"string"}}},"additionalProperties":false}}
]"#;

#[derive(Debug, Error)]
pub enum McpError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

struct ServerState<'a> {
    spawn_cwd: &'a Path,
    env: &'a dyn Fn(&str) -> Option<String>,
    home_dir: Option<PathBuf>,
    supports_roots: bool,
    next_id: i64,
}

/// Run the newline-delimited JSON-RPC 2.0 MCP server on `stdin`/`stdout`.
pub fn serve_stdio() -> Result<(), McpError> {
    let cwd = std::env::current_dir()?;
    let (sin, sout) = (io::stdin(), io::stdout());
    serve_io(
        BufReader::new(sin.lock()),
        BufWriter::new(sout.lock()),
        &cwd,
    )
}

/// Run the newline-delimited JSON-RPC 2.0 MCP server over generic buffered streams.
pub fn serve_io<R: BufRead, W: Write>(reader: R, writer: W, cwd: &Path) -> Result<(), McpError> {
    let env = |k: &str| std::env::var(k).ok();
    serve_io_with(reader, writer, cwd, &env, dirs::home_dir())
}

pub(crate) fn serve_io_with<R: BufRead, W: Write>(
    mut reader: R,
    mut writer: W,
    spawn_cwd: &Path,
    env: &dyn Fn(&str) -> Option<String>,
    home_dir: Option<PathBuf>,
) -> Result<(), McpError> {
    let mut state = ServerState {
        spawn_cwd,
        env,
        home_dir,
        supports_roots: false,
        next_id: 1,
    };
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                write_json_line(
                    &mut writer,
                    &rpc_err(Value::Null, -32700, &format!("Parse: {e}")),
                )?;
                continue;
            }
        };
        let Some(obj) = msg.as_object() else {
            write_json_line(
                &mut writer,
                &rpc_err(Value::Null, -32600, "Invalid Request"),
            )?;
            continue;
        };
        // Ignore JSON-RPC notifications (messages without an `"id"` member).
        let Some(id) = obj.get("id").cloned() else {
            continue;
        };
        let Some(method) = obj.get("method").and_then(Value::as_str) else {
            write_json_line(&mut writer, &rpc_err(id, -32600, "Missing method"))?;
            continue;
        };
        let params = obj.get("params").cloned().unwrap_or_else(|| json!({}));
        let response = match method {
            "initialize" => {
                state.supports_roots = params
                    .pointer("/capabilities/roots")
                    .is_some_and(Value::is_object);
                let res = json!({"protocolVersion":"2024-11-05","capabilities":{"tools":{}},"serverInfo":{"name":"session-memory","version":env!("CARGO_PKG_VERSION")}});
                rpc_ok(id, res)
            }
            "ping" => rpc_ok(id, json!({})),
            "tools/list" => {
                let tools: Value = serde_json::from_str(TOOL_SCHEMAS_JSON)?;
                rpc_ok(id, json!({ "tools": tools }))
            }
            "tools/call" => handle_tools_call(id, &params, &mut state, &mut reader, &mut writer)?,
            _ => rpc_err(id, -32601, &format!("Method not found: {method}")),
        };
        write_json_line(&mut writer, &response)?;
    }
    Ok(())
}

fn write_json_line<W: Write>(writer: &mut W, value: &Value) -> Result<(), McpError> {
    serde_json::to_writer(&mut *writer, value)?;
    writer.write_all(b"\n")?;
    writer.flush()?;
    Ok(())
}

fn rpc_ok(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}
fn rpc_err(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}
fn tool_text(text: &str) -> Value {
    json!({ "content": [{ "type": "text", "text": text }] })
}
fn tool_error(reason: &str) -> Value {
    json!({ "isError": true, "content": [{ "type": "text", "text": reason }] })
}

fn handle_tools_call<R: BufRead, W: Write>(
    id: Value,
    params: &Value,
    state: &mut ServerState<'_>,
    reader: &mut R,
    writer: &mut W,
) -> Result<Value, McpError> {
    let Some(name) = params.get("name").and_then(Value::as_str) else {
        return Ok(rpc_err(id, -32602, "Missing tool name"));
    };
    let args = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    if !args.is_object() {
        return Ok(rpc_ok(id, tool_error("arguments must be a JSON object")));
    }
    let is_write = match name {
        "memory_bootstrap" | "memory_search" => false,
        "memory_handoff" | "memory_pin" => true,
        _ => return Ok(rpc_err(id, -32602, &format!("Unknown tool: {name}"))),
    };
    let cwd = resolve_tool_cwd(&args, state, reader, writer)?;
    let exempt_reply = if is_write {
        tool_error("session-memory disabled")
    } else {
        tool_text("")
    };

    let data_dir = match config::data_dir_with(state.env) {
        Ok(dir) => dir,
        Err(err) => {
            let reply = if config::is_exempt(&cwd, state.env, &Config::default(), Path::new("")) {
                exempt_reply
            } else {
                tool_error(&err.to_string())
            };
            return Ok(rpc_ok(id, reply));
        }
    };
    let cfg = Config::load_or_default(&data_dir);
    if config::is_exempt(&cwd, state.env, &cfg, &data_dir) {
        return Ok(rpc_ok(id, exempt_reply));
    }

    let result = match name {
        "memory_bootstrap" => run_memory_bootstrap(&cwd, &data_dir),
        "memory_search" => run_memory_search(&cwd, &data_dir, &args),
        "memory_handoff" => run_memory_handoff(&cwd, &data_dir, state.home_dir.as_deref(), &args),
        "memory_pin" => run_memory_pin(&cwd, &data_dir, state.home_dir.as_deref(), &args),
        _ => unreachable!(),
    }
    .unwrap_or_else(|e| e);
    Ok(rpc_ok(id, result))
}

fn resolve_tool_cwd<R: BufRead, W: Write>(
    args: &Value,
    state: &mut ServerState<'_>,
    reader: &mut R,
    writer: &mut W,
) -> Result<PathBuf, McpError> {
    if let Some(s) = args.get("cwd").and_then(Value::as_str) {
        if !s.trim().is_empty() {
            return Ok(PathBuf::from(s.trim()));
        }
    }
    if state.supports_roots {
        if let Some(root_path) = request_first_root(state, reader, writer)? {
            return Ok(root_path);
        }
    }
    Ok(state.spawn_cwd.to_path_buf())
}

fn request_first_root<R: BufRead, W: Write>(
    state: &mut ServerState<'_>,
    reader: &mut R,
    writer: &mut W,
) -> Result<Option<PathBuf>, McpError> {
    let req_id = state.next_id;
    state.next_id += 1;
    let req = json!({ "jsonrpc": "2.0", "id": req_id, "method": "roots/list", "params": {} });
    write_json_line(writer, &req)?;

    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            return Ok(None);
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
            return Ok(None);
        };
        let Some(obj) = msg.as_object() else {
            return Ok(None);
        };
        let Some(resp_id) = obj.get("id") else {
            continue;
        };
        if resp_id.as_i64() != Some(req_id) {
            continue;
        }
        if obj.get("error").is_some() {
            return Ok(None);
        }
        let Some(roots) = msg.pointer("/result/roots").and_then(Value::as_array) else {
            return Ok(None);
        };
        return Ok(roots
            .iter()
            .filter_map(|r| r.get("uri").and_then(Value::as_str))
            .find_map(parse_file_uri));
    }
}

fn parse_file_uri(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let raw_path = if let Some(after_host) = rest.strip_prefix("localhost/") {
        format!("/{after_host}")
    } else if rest.starts_with('/') {
        rest.to_string()
    } else {
        return None;
    };
    let bytes = percent_decode_bytes(&raw_path);
    if bytes.is_empty() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        Some(PathBuf::from(OsString::from_vec(bytes)))
    }
    #[cfg(not(unix))]
    {
        String::from_utf8(bytes).ok().map(PathBuf::from)
    }
}

fn percent_decode_bytes(input: &str) -> Vec<u8> {
    let (raw, mut out, mut i) = (input.as_bytes(), Vec::with_capacity(input.len()), 0usize);
    let hex = |b: u8| (b as char).to_digit(16).map(|d| d as u8);
    while i < raw.len() {
        if raw[i] == b'%' && i + 2 < raw.len() {
            if let (Some(hi), Some(lo)) = (hex(raw[i + 1]), hex(raw[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(raw[i]);
        i += 1;
    }
    out
}

fn is_forbidden_write_root(ws: &WorkspaceInfo, home_dir: Option<&Path>) -> bool {
    let canon = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let (main_root, cwd, root) = (canon(&ws.main_root), canon(&ws.canon_cwd), Path::new("/"));
    main_root == root
        || cwd == root
        || home_dir
            .map(canon)
            .is_some_and(|h| main_root == h || cwd == h)
}

fn map_store_error(err: StoreError) -> Value {
    if err.is_busy() {
        tool_error("SQLite database is busy (SQLITE_BUSY)")
    } else {
        tool_error(&format!("Storage error: {err}"))
    }
}

fn open_write_ws(
    cwd: &Path,
    data_dir: &Path,
    snapshot: bool,
    home_guard: Option<Option<&Path>>,
) -> Result<(WorkspaceInfo, MemoryStore, i64), Value> {
    let ws = git::resolve_workspace(cwd, snapshot);
    if let Some(home) = home_guard {
        if is_forbidden_write_root(&ws, home) {
            return Err(tool_error("refusing to write memory at $HOME or /"));
        }
    }
    let (store, _) =
        MemoryStore::open(data_dir, &ws.workspace_id, OpenMode::Write).map_err(map_store_error)?;
    Ok((ws, store, config::now_unix_secs()))
}

fn validate_files(files: &[String]) -> Result<Vec<String>, Value> {
    if files.len() > MAX_REFERENCED_FILES {
        return Err(tool_error(&format!(
            "referenced_files > {MAX_REFERENCED_FILES}"
        )));
    }
    if files
        .iter()
        .any(|p| p.chars().count() > MAX_REFERENCED_FILE_CHARS)
    {
        return Err(tool_error(&format!(
            "referenced_files item > {MAX_REFERENCED_FILE_CHARS} chars"
        )));
    }
    Ok(hygiene::sanitize_referenced_files(files))
}

fn run_memory_bootstrap(cwd: &Path, data_dir: &Path) -> Result<Value, Value> {
    let started = Instant::now();
    let (ws, mut store, now) = open_write_ws(cwd, data_dir, true, None)?;
    let boot = retrieve::render_bootstrap(&store, &ws, now).map_err(map_store_error)?;
    let ms = started.elapsed().as_millis() as u64;
    store
        .record_injection(
            now,
            "mcp",
            "mcp",
            &ws.branch,
            "bootstrap",
            &boot.record_ids,
            &boot.scores,
            boot.est_tokens,
            ms,
        )
        .map_err(map_store_error)?;
    Ok(tool_text(&boot.text))
}

#[derive(Debug, Deserialize)]
struct SearchArgs {
    query: String,
    #[serde(default)]
    synonyms: Vec<String>,
    #[serde(default)]
    paths: Vec<String>,
    #[serde(default)]
    error_tokens: Vec<String>,
    #[serde(default)]
    branch: Option<String>,
    #[serde(default)]
    include_cold: bool,
    limit: Option<usize>,
}

fn run_memory_search(cwd: &Path, data_dir: &Path, args: &Value) -> Result<Value, Value> {
    let p: SearchArgs = serde_json::from_value(args.clone())
        .map_err(|e| tool_error(&format!("Invalid args: {e}")))?;
    let sp = SearchParams {
        query: p.query,
        synonyms: p.synonyms,
        paths: p.paths,
        error_tokens: p.error_tokens,
        branch: p.branch,
        include_cold: p.include_cold,
        limit: p.limit.unwrap_or(5).clamp(1, 5),
    };
    let started = Instant::now();
    let (ws, mut store, now) = open_write_ws(cwd, data_dir, false, None)?;
    let res = retrieve::search_memories(&store, &ws, &sp, now).map_err(map_store_error)?;
    let ms = started.elapsed().as_millis() as u64;
    let br = sp.branch.as_deref().unwrap_or(&ws.branch);
    store
        .record_injection(
            now,
            "mcp",
            "mcp",
            br,
            "mcp_search",
            &res.record_ids,
            &res.scores,
            res.est_tokens,
            ms,
        )
        .map_err(map_store_error)?;
    Ok(tool_text(&res.rendered_text))
}

#[derive(Debug, Deserialize)]
struct HandoffArgs {
    goal: String,
    branch: Option<String>,
    mode: Option<String>,
    #[serde(default)]
    completed: Vec<String>,
    #[serde(default)]
    blockers: Vec<String>,
    #[serde(default)]
    next_steps: Vec<String>,
    #[serde(default)]
    referenced_files: Vec<String>,
    #[serde(default)]
    drop: Vec<String>,
}

fn run_memory_handoff(
    cwd: &Path,
    data_dir: &Path,
    home: Option<&Path>,
    args: &Value,
) -> Result<Value, Value> {
    let p: HandoffArgs = serde_json::from_value(args.clone())
        .map_err(|e| tool_error(&format!("Invalid args: {e}")))?;
    let goal = p.goal.trim();
    if goal.is_empty() {
        return Err(tool_error("goal must not be empty"));
    }
    let clean_files = validate_files(&p.referenced_files)?;
    let extra_chars: usize = p
        .completed
        .iter()
        .chain(&p.blockers)
        .chain(&p.next_steps)
        .map(|s| s.trim().chars().count())
        .sum();
    let total_chars = goal.chars().count() + extra_chars;
    if total_chars > MAX_HANDOFF_CHARS {
        return Err(tool_error(&format!(
            "handoff > {MAX_HANDOFF_CHARS} chars ({total_chars})"
        )));
    }
    let (ws, mut store, now) = open_write_ws(cwd, data_dir, false, Some(home))?;
    let branch = ws.handoff_branch(p.branch.as_deref()).ok_or_else(|| {
        tool_error("refusing memory_handoff on detached HEAD without an explicit branch")
    })?;
    let card = HandoffCard {
        goal: goal.to_string(),
        completed: p.completed,
        blockers: p.blockers,
        next_steps: p.next_steps,
    };
    let mode =
        crate::store_v3::HandoffMode::parse_opt(p.mode.as_deref()).map_err(|e| tool_error(&e))?;
    let outcome = store
        .save_handoff(
            &ReplaceHandoffInput {
                branch: branch.clone(),
                card,
                source_harness: "mcp".into(),
                source_session: None,
                anchor_commit: ws.head_sha.clone(),
                referenced_files: clean_files,
                now,
            },
            mode,
            &p.drop,
        )
        .map_err(map_store_error)?;
    store::upsert_workspace(data_dir, &ws.workspace_id, &ws.main_root, now)
        .map_err(map_store_error)?;
    Ok(tool_text(&format!(
        "Saved handoff [mem:{}] for branch {branch} (redacted: {}){}",
        outcome.id,
        outcome.redacted_count,
        outcome.unmatched_note()
    )))
}

#[derive(Debug, Deserialize)]
struct PinArgs {
    scope: String,
    kind: String,
    content: String,
    #[serde(default)]
    referenced_files: Vec<String>,
}

fn run_memory_pin(
    cwd: &Path,
    data_dir: &Path,
    home: Option<&Path>,
    args: &Value,
) -> Result<Value, Value> {
    let p: PinArgs = serde_json::from_value(args.clone())
        .map_err(|e| tool_error(&format!("Invalid args: {e}")))?;
    let scope = match p.scope.as_str() {
        "repo_durable" => MemoryScope::RepoDurable,
        "branch_ephemeral" => MemoryScope::BranchEphemeral,
        other => return Err(tool_error(&format!("Invalid scope: {other}"))),
    };
    let kind = match p.kind.as_str() {
        "habit" => MemoryKind::Habit,
        "gotcha" => MemoryKind::Gotcha,
        "note" => MemoryKind::Note,
        other => return Err(tool_error(&format!("Invalid kind: {other}"))),
    };
    let content = p.content.trim();
    let chars = content.chars().count();
    if chars == 0 || chars > MAX_PIN_CHARS {
        return Err(tool_error(&format!(
            "content must be 1..={MAX_PIN_CHARS} chars (got {chars})"
        )));
    }
    let clean_files = validate_files(&p.referenced_files)?;
    let (ws, mut store, now) = open_write_ws(cwd, data_dir, false, Some(home))?;
    let branch = if scope == MemoryScope::RepoDurable {
        String::new()
    } else {
        ws.branch.clone()
    };
    let outcome = store
        .upsert_memory(&UpsertMemoryInput {
            scope,
            kind,
            branch,
            content: content.to_string(),
            origin: MemoryOrigin::McpPin,
            source_harness: "mcp".into(),
            source_session: None,
            anchor_commit: ws.head_sha.clone(),
            referenced_files: clean_files,
            pinned: false,
            now,
        })
        .map_err(map_store_error)?;
    store::upsert_workspace(data_dir, &ws.workspace_id, &ws.main_root, now)
        .map_err(map_store_error)?;
    Ok(tool_text(&format!(
        "Saved {} memory [mem:{}] (redacted: {})",
        kind.as_str(),
        outcome.id,
        outcome.redacted_count
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::HashMap, fs, process::Command};
    use tempfile::TempDir;

    fn git_ok(dir: &Path, args: &[&str]) {
        assert!(Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("git")
            .status
            .success());
    }
    fn init_repo(dir: &Path) {
        fs::create_dir_all(dir).expect("mk");
        for args in [
            &["init", "-b", "main"][..],
            &["config", "user.name", "Test"],
            &["config", "user.email", "test@example.invalid"],
        ] {
            git_ok(dir, args);
        }
        fs::write(dir.join("lib.rs"), "pub fn ok() {}\n").expect("w");
        git_ok(dir, &["add", "."]);
        git_ok(dir, &["commit", "-m", "init"]);
    }
    fn run(
        ctx: (&Path, &Path),
        extra: &[(&str, &str)],
        home: Option<&Path>,
        input: &str,
    ) -> Vec<Value> {
        let mut map = HashMap::from([(
            "XDG_DATA_HOME".to_string(),
            ctx.1.to_string_lossy().into_owned(),
        )]);
        for (k, v) in extra {
            map.insert((*k).into(), (*v).into());
        }
        let mut out = Vec::new();
        let h = home.map(Path::to_path_buf);
        serve_io_with(
            io::Cursor::new(input.as_bytes()),
            &mut out,
            ctx.0,
            &|k| map.get(k).cloned(),
            h,
        )
        .expect("srv");
        String::from_utf8(out)
            .expect("u8")
            .lines()
            .map(|l| serde_json::from_str(l).expect("j"))
            .collect()
    }
    fn txt(v: &Value) -> &str {
        v.pointer("/result/content/0/text")
            .and_then(Value::as_str)
            .expect("txt")
    }
    fn is_err(v: &Value) -> bool {
        v.pointer("/result/isError").and_then(Value::as_bool) == Some(true)
    }

    #[test]
    fn initialize_notifications_tools_list_and_roots_precedence() {
        let tmp = TempDir::new().expect("tmp");
        let (xdg, spawn_repo, root_repo) = (
            tmp.path().join("xdg"),
            tmp.path().join("spawn"),
            tmp.path().join("root with space"),
        );
        init_repo(&spawn_repo);
        init_repo(&root_repo);
        let root_uri = format!("file://{}", root_repo.to_string_lossy().replace(' ', "%20"));
        let spawn_str = spawn_repo.to_string_lossy();
        let input = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"capabilities":{{"roots":{{"listChanged":true}}}}}}}}
{{"jsonrpc":"2.0","method":"notifications/initialized"}}
{{"jsonrpc":"2.0","id":2,"method":"tools/list"}}
{{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{{"name":"memory_pin","arguments":{{"scope":"repo_durable","kind":"habit","content":"use cargo test -q"}}}}}}
{{"jsonrpc":"2.0","id":1,"result":{{"roots":[{{"uri":"{root_uri}"}}]}}}}
{{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{{"name":"memory_bootstrap","arguments":{{"cwd":"{spawn_str}"}}}}}}
"#
        );
        let resps = run((&spawn_repo, &xdg), &[], None, &input);
        assert_eq!(resps.len(), 5);
        assert_eq!(resps[0]["result"]["protocolVersion"], "2024-11-05");
        assert_eq!(resps[1]["result"]["tools"].as_array().expect("t").len(), 4);
        assert_eq!(resps[2]["method"], "roots/list");
        assert!(!is_err(&resps[3]) && !txt(&resps[4]).contains("use cargo test -q"));

        let data_root = xdg.join("session-memory");
        let spawn_ws = git::resolve_workspace(&spawn_repo, false);
        let st = MemoryStore::open(&data_root, &spawn_ws.workspace_id, OpenMode::Read)
            .expect("o")
            .0;
        let inj = st.get_last_injection().expect("l").expect("s");
        assert_eq!(
            (
                inj.trigger.as_str(),
                inj.harness.as_str(),
                inj.session_id.as_str()
            ),
            ("bootstrap", "mcp", "mcp")
        );
        assert!(!st
            .get_session_seeded(config::HarnessKind::Claude, "mcp")
            .expect("seeded"));
    }

    #[test]
    fn mcp_gates_validation_and_roundtrip_search_and_handoff() {
        let tmp = TempDir::new().expect("tmp");
        let (xdg, repo, home) = (
            tmp.path().join("xdg"),
            tmp.path().join("repo"),
            tmp.path().join("home"),
        );
        init_repo(&repo);
        fs::create_dir_all(&home).expect("mk");
        let ctx = (repo.as_path(), xdg.as_path());

        let ex_in = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}
{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"memory_pin","arguments":{"scope":"repo_durable","kind":"note","content":"blocked"}}}
{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"memory_bootstrap","arguments":{}}}
"#;
        let ex = run(ctx, &[("SESSION_MEMORY_DISABLED", "1")], Some(&home), ex_in);
        assert!(is_err(&ex[1]) && txt(&ex[2]).is_empty());

        let home_str = home.to_string_lossy();
        let hr_in = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{}}}}
{{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{{"name":"memory_pin","arguments":{{"cwd":"{home_str}","scope":"repo_durable","kind":"note","content":"home"}}}}}}
{{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{{"name":"memory_handoff","arguments":{{"cwd":"/","goal":"root"}}}}}}
"#
        );
        let hr = run(ctx, &[], Some(&home), &hr_in);
        assert!(is_err(&hr[1]) && is_err(&hr[2]));

        let big_ho = "y".repeat(MAX_HANDOFF_CHARS + 1);
        let big_pin = "x".repeat(MAX_PIN_CHARS + 1);
        let many: String = (0..=MAX_REFERENCED_FILES)
            .map(|i| format!("\"f{i}.rs\""))
            .collect::<Vec<_>>()
            .join(",");
        let main_in = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{}}}}
{{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{{"name":"memory_handoff","arguments":{{"goal":"   "}}}}}}
{{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{{"name":"memory_handoff","arguments":{{"goal":"{big_ho}"}}}}}}
{{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{{"name":"memory_pin","arguments":{{"scope":"repo_durable","kind":"note","content":"{big_pin}"}}}}}}
{{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{{"name":"memory_pin","arguments":{{"scope":"repo_durable","kind":"note","content":"ok","referenced_files":[{many}]}}}}}}
{{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{{"name":"memory_handoff","arguments":{{"goal":"Ship Auth","next_steps":["Run tests"],"referenced_files":["lib.rs",".env"]}}}}}}
{{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{{"name":"memory_search","arguments":{{"query":"Auth"}}}}}}
{{"jsonrpc":"2.0","id":8,"method":"tools/call","params":{{"name":"memory_bootstrap","arguments":{{}}}}}}
"#
        );
        let resps = run(
            ctx,
            &[("SESSION_MEMORY_INJECT", "0")],
            Some(&home),
            &main_in,
        );
        assert!(resps[1..=4].iter().all(is_err) && !is_err(&resps[5]));
        assert!(txt(&resps[6]).contains("Ship Auth") && txt(&resps[7]).contains("Ship Auth"));

        git_ok(&repo, &["checkout", "--detach", "HEAD"]);
        let det_in = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}
{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"memory_handoff","arguments":{"goal":"Fail"}}}
"#;
        let det = run(ctx, &[], Some(&home), det_in);
        assert!(is_err(&det[1]));
    }

    #[test]
    fn mcp_roots_error_fallback_pin_metadata_and_sqlite_busy() {
        let tmp = TempDir::new().expect("tmp");
        let (xdg, repo) = (tmp.path().join("xdg"), tmp.path().join("repo"));
        init_repo(&repo);
        let ctx = (repo.as_path(), xdg.as_path());

        let r_in = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"capabilities":{"roots":{}}}}
{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"memory_pin","arguments":{"scope":"repo_durable","kind":"gotcha","content":"always use --no-optional-locks","referenced_files":["lib.rs",".env"]}}}
{"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"unsupported"}}
{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"memory_search","arguments":{"query":"optional","limit":99}}}
{"jsonrpc":"2.0","id":2,"result":{"roots":[]}}
"#;
        let resps = run(ctx, &[], None, r_in);
        assert!(!is_err(&resps[2]) && txt(&resps[4]).contains("optional-locks"));

        let data_root = xdg.join("session-memory");
        let ws = git::resolve_workspace(&repo, false);
        let st = MemoryStore::open(&data_root, &ws.workspace_id, OpenMode::Read)
            .expect("o")
            .0;
        let recs = st.list_active_repo_durable().expect("recs");
        assert_eq!(recs.len(), 1);
        assert!(
            !recs[0].pinned && recs[0].origin == MemoryOrigin::McpPin && recs[0].branch.is_empty()
        );
        assert_eq!(recs[0].referenced_files, vec!["lib.rs".to_string()]);
        assert_eq!(store::list_workspaces(&data_root).expect("ws").len(), 1);

        let lock_conn = rusqlite::Connection::open(st.db_path()).expect("lock");
        lock_conn.execute_batch("BEGIN EXCLUSIVE;").expect("excl");
        let busy_in = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}
{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"memory_pin","arguments":{"scope":"repo_durable","kind":"note","content":"busy"}}}
"#;
        let busy = run(ctx, &[], None, busy_in);
        assert!(is_err(&busy[1]) && txt(&busy[1]).contains("SQLITE_BUSY"));
    }
}
