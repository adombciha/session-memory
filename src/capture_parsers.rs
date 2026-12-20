use std::collections::{HashMap, VecDeque};

use serde_json::Value;

#[derive(Debug, Default)]
pub(crate) struct ParsedBatch {
    pub(crate) events: Vec<RawCmdEvent>,
    pub(crate) edited_files: Vec<String>,
    pub(crate) prompts: Vec<RawPromptEvent>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RawPromptEvent {
    pub(crate) text: String,
    pub(crate) turn_seq: i64,
}

#[derive(Debug)]
pub(crate) struct RawCmdEvent {
    pub(crate) command: String,
    pub(crate) exit_code: i32,
    pub(crate) output: String,
    pub(crate) turn_seq: i64,
    pub(crate) edited_files: Vec<String>,
}

pub(crate) fn parse_claude_lines(bytes: &[u8]) -> ParsedBatch {
    let mut out = ParsedBatch::default();
    let mut pending: HashMap<String, (String, i64)> = HashMap::new();
    let mut pending_files: Vec<String> = Vec::new();
    let mut turn_seq = 0i64;

    for raw_line in bytes.split(|&b| b == b'\n') {
        let Ok(line) = std::str::from_utf8(raw_line) else {
            continue;
        };
        if !line.contains("\"tool_use\"")
            && !line.contains("\"tool_result\"")
            && !line.contains("\"user\"")
        {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if val.get("isSidechain").and_then(Value::as_bool) == Some(true)
            || val.get("isMeta").and_then(Value::as_bool) == Some(true)
            || val.get("isCompactSummary").and_then(Value::as_bool) == Some(true)
        {
            continue;
        }
        let Some(rec_type) = val.get("type").and_then(Value::as_str) else {
            continue;
        };
        let Some(content_val) = val.pointer("/message/content") else {
            continue;
        };

        if rec_type == "assistant" {
            let Some(items) = content_val.as_array() else {
                continue;
            };
            for item in items {
                if item.get("type").and_then(Value::as_str) != Some("tool_use") {
                    continue;
                }
                let name = item.get("name").and_then(Value::as_str).unwrap_or("");
                match name {
                    "Bash" => {
                        if let (Some(id), Some(cmd)) = (
                            item.get("id").and_then(Value::as_str),
                            item.pointer("/input/command").and_then(Value::as_str),
                        ) {
                            turn_seq += 1;
                            pending.insert(id.to_string(), (cmd.to_string(), turn_seq));
                        }
                    }
                    "Edit" | "Write" | "MultiEdit" => {
                        if let Some(fp) = item.pointer("/input/file_path").and_then(Value::as_str) {
                            out.edited_files.push(fp.to_string());
                            pending_files.push(fp.to_string());
                        }
                    }
                    _ => {}
                }
            }
        } else if rec_type == "user" {
            match content_val {
                Value::String(text) => {
                    if !text.trim().is_empty() {
                        turn_seq += 1;
                        out.prompts.push(RawPromptEvent {
                            text: text.clone(),
                            turn_seq,
                        });
                    }
                }
                Value::Array(items) => {
                    let mut has_tool_result = false;
                    for item in items {
                        if item.get("type").and_then(Value::as_str) != Some("tool_result") {
                            continue;
                        }
                        has_tool_result = true;
                        let Some(id) = item.get("tool_use_id").and_then(Value::as_str) else {
                            continue;
                        };
                        let Some((command, seq)) = pending.remove(id) else {
                            continue;
                        };
                        let text = extract_text_content(item.get("content"));
                        let is_error = item.get("is_error").and_then(Value::as_bool) == Some(true);
                        let exit_code = if is_error {
                            parse_exit_code(&text).unwrap_or(1)
                        } else {
                            0
                        };
                        out.events.push(RawCmdEvent {
                            command,
                            exit_code,
                            output: text,
                            turn_seq: seq,
                            edited_files: std::mem::take(&mut pending_files),
                        });
                    }
                    if !has_tool_result {
                        let prompt_text = items
                            .iter()
                            .filter(|i| i.get("type").and_then(Value::as_str) == Some("text"))
                            .filter_map(|i| i.get("text").and_then(Value::as_str))
                            .collect::<Vec<_>>()
                            .join("\n");
                        if !prompt_text.trim().is_empty() {
                            turn_seq += 1;
                            out.prompts.push(RawPromptEvent {
                                text: prompt_text,
                                turn_seq,
                            });
                        }
                    }
                }
                _ => {}
            }
        }
    }
    out
}

pub(crate) fn parse_codex_lines(bytes: &[u8]) -> ParsedBatch {
    let mut out = ParsedBatch::default();
    let mut pending: HashMap<String, (String, i64)> = HashMap::new();
    let mut pending_files: Vec<String> = Vec::new();
    let mut turn_seq = 0i64;

    for raw_line in bytes.split(|&b| b == b'\n') {
        let Ok(line) = std::str::from_utf8(raw_line) else {
            continue;
        };
        if !line.contains("function_call")
            && !line.contains("custom_tool_call")
            && !line.contains("\"user\"")
            && !line.contains("\"user_message\"")
        {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let top_type = val.get("type").and_then(Value::as_str);
        let Some(pl) = val.get("payload") else {
            continue;
        };
        let Some(ptype) = pl.get("type").and_then(Value::as_str) else {
            continue;
        };
        if top_type == Some("event_msg") {
            if ptype == "user_message" {
                let text = pl
                    .get("message")
                    .and_then(Value::as_str)
                    .map(ToString::to_string)
                    .unwrap_or_else(|| extract_text_content(pl.get("content")));
                if !text.trim().is_empty() {
                    turn_seq += 1;
                    out.prompts.push(RawPromptEvent { text, turn_seq });
                }
            }
            continue;
        }
        if top_type != Some("response_item") {
            continue;
        }
        match ptype {
            "message" => {
                if pl.get("role").and_then(Value::as_str) == Some("user") {
                    let text = extract_text_content(pl.get("content"));
                    if !text.trim().is_empty() {
                        turn_seq += 1;
                        out.prompts.push(RawPromptEvent { text, turn_seq });
                    }
                }
            }
            "function_call" => {
                let name = pl.get("name").and_then(Value::as_str).unwrap_or("");
                let call_id = pl.get("call_id").and_then(Value::as_str).unwrap_or("");
                let args_str = pl.get("arguments").and_then(Value::as_str).unwrap_or("");
                if matches!(name, "exec_command" | "shell_command" | "shell") {
                    if let Some(cmd) = extract_codex_cmd(args_str) {
                        if !call_id.is_empty() {
                            turn_seq += 1;
                            pending.insert(call_id.to_string(), (cmd, turn_seq));
                        }
                    }
                } else if name == "apply_patch" {
                    let patch_text = serde_json::from_str::<Value>(args_str)
                        .ok()
                        .and_then(|v| {
                            v.get("input")
                                .or_else(|| v.get("patch"))
                                .and_then(Value::as_str)
                                .map(ToString::to_string)
                        })
                        .unwrap_or_else(|| args_str.to_string());
                    for fp in extract_patch_files(&patch_text) {
                        out.edited_files.push(fp.clone());
                        pending_files.push(fp);
                    }
                }
            }
            "custom_tool_call" => {
                let name = pl.get("name").and_then(Value::as_str).unwrap_or("");
                let call_id = pl.get("call_id").and_then(Value::as_str).unwrap_or("");
                let input = pl.get("input").and_then(Value::as_str).unwrap_or("");
                if name == "apply_patch" {
                    for fp in extract_patch_files(input) {
                        out.edited_files.push(fp.clone());
                        pending_files.push(fp);
                    }
                } else if matches!(name, "exec_command" | "shell_command" | "shell")
                    && !call_id.is_empty()
                    && !input.trim().is_empty()
                {
                    let cmd = extract_codex_cmd(input).unwrap_or_else(|| input.trim().to_string());
                    turn_seq += 1;
                    pending.insert(call_id.to_string(), (cmd, turn_seq));
                }
            }
            "function_call_output" | "custom_tool_call_output" => {
                let Some(call_id) = pl.get("call_id").and_then(Value::as_str) else {
                    continue;
                };
                let Some((command, seq)) = pending.remove(call_id) else {
                    continue;
                };
                let output = extract_text_content(pl.get("output"));
                let meta_exit = serde_json::from_str::<Value>(&output)
                    .ok()
                    .and_then(|v| v.pointer("/metadata/exit_code").and_then(Value::as_i64))
                    .map(|n| n as i32);
                let exit_code = meta_exit.or_else(|| parse_exit_code(&output)).unwrap_or(0);
                out.events.push(RawCmdEvent {
                    command,
                    exit_code,
                    output,
                    turn_seq: seq,
                    edited_files: std::mem::take(&mut pending_files),
                });
            }
            _ => {}
        }
    }
    out
}

#[derive(Debug)]
enum AgyPending {
    Command(String, i64),
    FileEdit(String),
    Other,
}

pub(crate) fn parse_agy_lines(bytes: &[u8]) -> ParsedBatch {
    let mut out = ParsedBatch::default();
    let mut queue: VecDeque<AgyPending> = VecDeque::new();
    let mut pending_files: Vec<String> = Vec::new();
    let mut turn_seq = 0i64;

    for raw_line in bytes.split(|&b| b == b'\n') {
        let Ok(line) = std::str::from_utf8(raw_line) else {
            continue;
        };
        if !line.contains("\"PLANNER_RESPONSE\"")
            && !line.contains("\"GENERIC\"")
            && !line.contains("\"USER_INPUT\"")
        {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        match val.get("type").and_then(Value::as_str) {
            Some("USER_INPUT") => {
                let text = extract_text_content(val.get("content"));
                if !text.trim().is_empty() {
                    turn_seq += 1;
                    out.prompts.push(RawPromptEvent { text, turn_seq });
                }
            }
            Some("PLANNER_RESPONSE") => {
                queue.clear();
                if let Some(tcs) = val.get("tool_calls").and_then(Value::as_array) {
                    for tc in tcs {
                        let name = tc.get("name").and_then(Value::as_str).unwrap_or("");
                        let args = tc.get("args");
                        match name {
                            "run_command" => {
                                if let Some(cmd) = args
                                    .and_then(|a| a.get("CommandLine"))
                                    .and_then(unwrap_agy_arg)
                                {
                                    turn_seq += 1;
                                    queue.push_back(AgyPending::Command(cmd, turn_seq));
                                } else {
                                    queue.push_back(AgyPending::Other);
                                }
                            }
                            "edit_file" | "write_file" => {
                                if let Some(fp) =
                                    args.and_then(|a| a.get("Path")).and_then(unwrap_agy_arg)
                                {
                                    queue.push_back(AgyPending::FileEdit(fp));
                                } else {
                                    queue.push_back(AgyPending::Other);
                                }
                            }
                            _ => queue.push_back(AgyPending::Other),
                        }
                    }
                }
            }
            Some("GENERIC") => {
                let Some(item) = queue.pop_front() else {
                    continue;
                };
                let status = val.get("status").and_then(Value::as_str).unwrap_or("DONE");
                let content = val.get("content").and_then(Value::as_str).unwrap_or("");
                let err_field = val.get("error").and_then(Value::as_str).unwrap_or("");
                match item {
                    AgyPending::Command(command, seq) => {
                        if content.contains("Tool is running as a background task")
                            || err_field.contains("tool call denied by pre-tool hook")
                            || content.contains("tool call denied by pre-tool hook")
                        {
                            continue;
                        }
                        if let Some(code) = parse_exit_code(content) {
                            let body = content
                                .split_once("Command output:\n")
                                .map_or(content, |(_, rest)| rest);
                            out.events.push(RawCmdEvent {
                                command,
                                exit_code: code,
                                output: body.to_string(),
                                turn_seq: seq,
                                edited_files: std::mem::take(&mut pending_files),
                            });
                        } else if status == "ERROR" {
                            let msg = if err_field.is_empty() {
                                content
                            } else {
                                err_field
                            };
                            out.events.push(RawCmdEvent {
                                command,
                                exit_code: 1,
                                output: msg.to_string(),
                                turn_seq: seq,
                                edited_files: std::mem::take(&mut pending_files),
                            });
                        }
                    }
                    AgyPending::FileEdit(fp) => {
                        if status != "ERROR" {
                            out.edited_files.push(fp.clone());
                            pending_files.push(fp);
                        }
                    }
                    AgyPending::Other => {}
                }
            }
            _ => {}
        }
    }
    out
}

fn unwrap_agy_arg(val: &Value) -> Option<String> {
    let raw = val.as_str()?.trim();
    if raw.is_empty() {
        return None;
    }
    if raw.starts_with('"') && raw.ends_with('"') {
        if let Ok(inner) = serde_json::from_str::<String>(raw) {
            let trimmed = inner.trim();
            return (!trimmed.is_empty()).then(|| trimmed.to_string());
        }
    }
    Some(raw.to_string())
}

fn extract_text_content(val: Option<&Value>) -> String {
    match val {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|i| i.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn extract_codex_cmd(args_str: &str) -> Option<String> {
    let val: Value = serde_json::from_str(args_str).ok()?;
    if let Some(s) = val
        .get("cmd")
        .or_else(|| val.get("command"))
        .and_then(Value::as_str)
    {
        return (!s.trim().is_empty()).then(|| s.trim().to_string());
    }
    if let Some(arr) = val.get("command").and_then(Value::as_array) {
        let parts: Vec<&str> = arr.iter().filter_map(Value::as_str).collect();
        if parts.len() >= 3
            && matches!(parts[0], "bash" | "sh" | "/bin/bash" | "/bin/sh")
            && matches!(parts[1], "-c" | "-lc")
        {
            return Some(parts[2..].join(" "));
        }
        if !parts.is_empty() {
            return Some(parts.join(" "));
        }
    }
    None
}

fn extract_patch_files(patch: &str) -> Vec<String> {
    let mut files = Vec::new();
    for line in patch.lines() {
        let trimmed = line.trim();
        for pfx in ["*** Update File: ", "*** Add File: ", "*** Delete File: "] {
            if let Some(rest) = trimmed.strip_prefix(pfx) {
                let fp = rest.trim();
                if !fp.is_empty() {
                    files.push(fp.to_string());
                }
            }
        }
    }
    files
}

fn parse_exit_code(text: &str) -> Option<i32> {
    for marker in [
        "Command exited with code ",
        "Process exited with code ",
        "Exited with code ",
        "Exit code: ",
        "Exit code ",
    ] {
        if let Some(pos) = text.find(marker) {
            let rest = &text[pos + marker.len()..];
            let digits: String = rest
                .chars()
                .take_while(|c| c.is_ascii_digit() || *c == '-')
                .collect();
            if let Ok(code) = digits.parse::<i32>() {
                return Some(code);
            }
        }
    }
    None
}

#[cfg(test)]
#[path = "capture_parsers_tests.rs"]
mod tests;
