use super::*;

#[test]
fn claude_parser_skips_meta_compact_sidechain_malformed_and_tracks_edits_errors_and_prompts() {
    let mut bytes = Vec::new();
    // Non-UTF8 line should be skipped without aborting subsequent lines.
    bytes.extend_from_slice(b"\xff\xfe{\"type\":\"user\"}\n");
    // Unfiltered noise, invalid JSON, missing type, missing /message/content, non-array assistant content.
    bytes.extend_from_slice(
        concat!(
            "{\"type\":\"system\",\"message\":{\"content\":\"ignored\"}}\n",
            "{\"type\":\"user\", bad json\n",
            "{\"message\":{\"content\":\"missing type\",\"role\":\"user\"}}\n",
            "{\"type\":\"user\",\"other\":\"no message content\"}\n",
            "{\"type\":\"assistant\",\"message\":{\"content\":\"not an array\"}}\n",
            // Skipped metadata/sidechain/compactSummary records.
            "{\"type\":\"user\",\"isMeta\":true,\"message\":{\"content\":\"meta prompt\"}}\n",
            "{\"type\":\"user\",\"isCompactSummary\":true,\"message\":{\"content\":\"compact summary\"}}\n",
            "{\"type\":\"assistant\",\"isSidechain\":true,\"message\":{\"content\":[{\"type\":\"tool_use\",\"id\":\"sc1\",\"name\":\"Bash\",\"input\":{\"command\":\"cargo check\"}}]}}\n",
            // Assistant with non-tool_use item, ignored tool (Read), Write and MultiEdit, and Bash.
            "{\"type\":\"assistant\",\"message\":{\"content\":[",
            "{\"type\":\"text\",\"text\":\"thinking\"},",
            "{\"type\":\"tool_use\",\"id\":\"r1\",\"name\":\"Read\",\"input\":{\"file_path\":\"src/lib.rs\"}},",
            "{\"type\":\"tool_use\",\"id\":\"w1\",\"name\":\"Write\",\"input\":{\"file_path\":\"src/new.rs\"}},",
            "{\"type\":\"tool_use\",\"id\":\"m1\",\"name\":\"MultiEdit\",\"input\":{\"file_path\":\"src/mod.rs\"}},",
            "{\"type\":\"tool_use\",\"id\":\"b1\",\"name\":\"Bash\",\"input\":{\"command\":\"cargo test\"}},",
            "{\"type\":\"tool_use\",\"id\":\"b2\",\"name\":\"Bash\",\"input\":{\"command\":\"pytest\"}}",
            "]}}\n",
            // User tool_result with missing id, unknown id, error with array text & Exit code: 2, error without marker -> 1.
            "{\"type\":\"user\",\"message\":{\"content\":[",
            "{\"type\":\"tool_result\",\"is_error\":false,\"content\":\"no id\"},",
            "{\"type\":\"tool_result\",\"tool_use_id\":\"unknown\",\"is_error\":false,\"content\":\"unknown id\"},",
            "{\"type\":\"tool_result\",\"tool_use_id\":\"b1\",\"is_error\":true,\"content\":[{\"type\":\"text\",\"text\":\"Exit code: 2\\nfailed\"}]},",
            "{\"type\":\"tool_result\",\"tool_use_id\":\"b2\",\"is_error\":true,\"content\":\"generic failure without code\"}",
            "]}}\n",
            // User prompts: string, array of text items, empty/whitespace ignored, non-string/non-array ignored.
            "{\"type\":\"user\",\"message\":{\"content\":\"Fix the login flow\"}}\n",
            "{\"type\":\"user\",\"message\":{\"content\":\"   \\n\\t  \"}}\n",
            "{\"type\":\"user\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"Line one\"},{\"type\":\"text\",\"text\":\"Line two\"}]}}\n",
            "{\"type\":\"user\",\"message\":{\"content\":123}}\n",
        )
        .as_bytes(),
    );

    let batch = parse_claude_lines(&bytes);
    assert_eq!(batch.edited_files, vec!["src/new.rs", "src/mod.rs"]);
    assert_eq!(batch.events.len(), 2);

    assert_eq!(batch.events[0].command, "cargo test");
    assert_eq!(batch.events[0].exit_code, 2);
    assert_eq!(batch.events[0].output, "Exit code: 2\nfailed");
    assert_eq!(
        batch.events[0].edited_files,
        vec!["src/new.rs", "src/mod.rs"]
    );

    assert_eq!(batch.events[1].command, "pytest");
    assert_eq!(batch.events[1].exit_code, 1);
    assert!(batch.events[1].edited_files.is_empty());

    assert_eq!(
        batch.prompts,
        vec![
            RawPromptEvent {
                text: "Fix the login flow".to_string(),
                turn_seq: 3,
            },
            RawPromptEvent {
                text: "Line one\nLine two".to_string(),
                turn_seq: 4,
            },
        ]
    );
}

#[test]
fn codex_parser_covers_apply_patch_cmd_variants_custom_tools_and_prompts() {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"\xff\xfe{\"type\":\"response_item\"}\n");
    bytes.extend_from_slice(
        concat!(
            // Malformed, missing payload/type, unhandled top_type, unhandled event_msg, unhandled payload type.
            "{\"type\":\"response_item\",\"function_call\":\n",
            "{\"type\":\"response_item\",\"function_call\":true}\n",
            "{\"type\":\"response_item\",\"payload\":{\"extra\":\"function_call\"}}\n",
            "{\"type\":\"other_top\",\"payload\":{\"type\":\"function_call\"}}\n",
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"other_ev\",\"note\":\"user\"}}\n",
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"other_pl\",\"note\":\"function_call\"}}\n",
            // User prompts: event_msg user_message (message field & content fallback) + response_item message.
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"user_message\",\"message\":\"Event prompt\"}}\n",
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"user_message\",\"content\":[{\"type\":\"text\",\"text\":\"Event array prompt\"}]}}\n",
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":\"ignore assistant user\"}}\n",
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":\"Response item user prompt\"}}\n",
            // apply_patch via function_call: JSON {"input":...}, JSON {"patch":...}, and raw patch string.
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"function_call\",\"name\":\"apply_patch\",\"call_id\":\"p1\",\"arguments\":\"{\\\"input\\\":\\\"*** Update File: src/a.rs\\\\n\\\"}\"}}\n",
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"function_call\",\"name\":\"apply_patch\",\"call_id\":\"p2\",\"arguments\":\"{\\\"patch\\\":\\\"*** Add File: src/b.rs\\\\n*** Delete File: src/c.rs\\\\n\\\"}\"}}\n",
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"function_call\",\"name\":\"apply_patch\",\"call_id\":\"p3\",\"arguments\":\"*** Update File: src/d.rs\\n\"}}\n",
            // apply_patch via custom_tool_call.
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"custom_tool_call\",\"name\":\"apply_patch\",\"call_id\":\"p4\",\"input\":\"*** Add File: src/e.rs\\n\"}}\n",
            // Command variants via function_call + extract_codex_cmd.
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"function_call\",\"name\":\"exec_command\",\"call_id\":\"c1\",\"arguments\":\"{\\\"command\\\":[\\\"bash\\\",\\\"-c\\\",\\\"cargo test\\\"]}\"}}\n",
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"function_call\",\"name\":\"shell_command\",\"call_id\":\"c2\",\"arguments\":\"{\\\"command\\\":[\\\"/bin/sh\\\",\\\"-lc\\\",\\\"make check\\\"]}\"}}\n",
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"function_call\",\"name\":\"shell\",\"call_id\":\"c3\",\"arguments\":\"{\\\"command\\\":[\\\"pytest\\\",\\\"-q\\\"]}\"}}\n",
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"function_call\",\"name\":\"exec_command\",\"call_id\":\"c4\",\"arguments\":\"{\\\"command\\\":\\\"npm test\\\"}\"}}\n",
            // custom_tool_call command (both JSON and raw string).
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"custom_tool_call\",\"name\":\"exec_command\",\"call_id\":\"c5\",\"input\":\"{\\\"cmd\\\":\\\"ruff check .\\\"}\"}}\n",
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"custom_tool_call\",\"name\":\"shell\",\"call_id\":\"c6\",\"input\":\"go test ./...\"}}\n",
            // Outputs: missing call_id, unknown call_id, metadata/exit_code, parse_exit_code fallbacks.
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"function_call_output\",\"output\":\"missing id function_call\"}}\n",
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"function_call_output\",\"call_id\":\"nope\",\"output\":\"unknown id function_call\"}}\n",
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"function_call_output\",\"call_id\":\"c1\",\"output\":\"{\\\"metadata\\\":{\\\"exit_code\\\":0},\\\"output\\\":\\\"ok\\\"}\"}}\n",
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"function_call_output\",\"call_id\":\"c2\",\"output\":\"Exited with code 2\"}}\n",
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"function_call_output\",\"call_id\":\"c3\",\"output\":\"Exit code: -1\"}}\n",
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"function_call_output\",\"call_id\":\"c4\",\"output\":\"clean pass\"}}\n",
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"custom_tool_call_output\",\"call_id\":\"c5\",\"output\":\"Exit code 3\"}}\n",
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"custom_tool_call_output\",\"call_id\":\"c6\",\"output\":\"ok\"}}\n",
        )
        .as_bytes(),
    );

    let batch = parse_codex_lines(&bytes);
    assert_eq!(
        batch.edited_files,
        vec!["src/a.rs", "src/b.rs", "src/c.rs", "src/d.rs", "src/e.rs"]
    );
    assert_eq!(
        batch
            .prompts
            .iter()
            .map(|p| p.text.as_str())
            .collect::<Vec<_>>(),
        vec![
            "Event prompt",
            "Event array prompt",
            "Response item user prompt"
        ]
    );

    let got: Vec<(&str, i32)> = batch
        .events
        .iter()
        .map(|e| (e.command.as_str(), e.exit_code))
        .collect();
    assert_eq!(
        got,
        vec![
            ("cargo test", 0),
            ("make check", 2),
            ("pytest -q", -1),
            ("npm test", 0),
            ("ruff check .", 3),
            ("go test ./...", 0),
        ]
    );
    assert_eq!(
        batch.events[0].edited_files,
        vec!["src/a.rs", "src/b.rs", "src/c.rs", "src/d.rs", "src/e.rs"]
    );
    assert!(extract_codex_cmd("{\"command\":[]}").is_none());
    assert!(extract_codex_cmd("not-json").is_none());
}

#[test]
fn agy_parser_handles_queue_alignment_errors_arg_unwrapping_exit_codes_and_prompts() {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"\xff\xfe{\"type\":\"USER_INPUT\"}\n");
    bytes.extend_from_slice(
        concat!(
            // Pre-filtered & malformed lines, plus GENERIC on empty queue.
            "{\"type\":\"UNKNOWN\",\"note\":\"GENERIC\"}\n",
            "{\"type\":\"GENERIC\", bad json\n",
            "{\"type\":\"GENERIC\",\"status\":\"DONE\",\"content\":\"orphan generic\"}\n",
            // USER_INPUT prompts (non-empty and blank).
            "{\"type\":\"USER_INPUT\",\"content\":\"Inspect cache invalidation\"}\n",
            "{\"type\":\"USER_INPUT\",\"content\":\"   \"}\n",
            // PLANNER_RESPONSE interleaving missing-arg calls, read_file (Other), edits, and commands.
            "{\"type\":\"PLANNER_RESPONSE\",\"tool_calls\":[",
            "{\"name\":\"run_command\",\"args\":{}},",
            "{\"name\":\"edit_file\",\"args\":{\"Path\":\"   \"}},",
            "{\"name\":\"read_file\",\"args\":{\"Path\":\"src/lib.rs\"}},",
            "{\"name\":\"edit_file\",\"args\":{\"Path\":\"src/bad.rs\"}},",
            "{\"name\":\"write_file\",\"args\":{\"Path\":\"\\\"src/good.rs\\\"\"}},",
            "{\"name\":\"run_command\",\"args\":{\"CommandLine\":\"cargo check\"}},",
            "{\"name\":\"run_command\",\"args\":{\"CommandLine\":\"\\\"cargo test\\\"\"}},",
            "{\"name\":\"run_command\",\"args\":{\"CommandLine\":\"make lint\"}}",
            "]}\n",
            // Pop 3 AgyPending::Other slots cleanly without misaligning subsequent items.
            "{\"type\":\"GENERIC\",\"status\":\"DONE\",\"content\":\"ignored cmd\"}\n",
            "{\"type\":\"GENERIC\",\"status\":\"DONE\",\"content\":\"ignored edit\"}\n",
            "{\"type\":\"GENERIC\",\"status\":\"DONE\",\"content\":\"file contents\"}\n",
            // FileEdit with ERROR must be skipped; FileEdit with DONE is recorded.
            "{\"type\":\"GENERIC\",\"status\":\"ERROR\",\"content\":\"permission denied\"}\n",
            "{\"type\":\"GENERIC\",\"status\":\"DONE\",\"content\":\"wrote file\"}\n",
            // Command ERROR with non-empty error field (no exit code marker -> 1).
            "{\"type\":\"GENERIC\",\"status\":\"ERROR\",\"error\":\"spawn failed\",\"content\":\"raw\"}\n",
            // Command ERROR with empty error field falls back to content.
            "{\"type\":\"GENERIC\",\"status\":\"ERROR\",\"error\":\"\",\"content\":\"timed out\"}\n",
            // Command DONE with Command output marker.
            "{\"type\":\"GENERIC\",\"status\":\"DONE\",\"content\":\"Command exited with code 0\\nCommand output:\\nall good\"}\n",
        )
        .as_bytes(),
    );

    let batch = parse_agy_lines(&bytes);
    assert_eq!(batch.edited_files, vec!["src/good.rs"]);
    assert_eq!(
        batch.prompts,
        vec![RawPromptEvent {
            text: "Inspect cache invalidation".to_string(),
            turn_seq: 1,
        }]
    );
    assert_eq!(batch.events.len(), 3);
    assert_eq!(batch.events[0].command, "cargo check");
    assert_eq!(batch.events[0].exit_code, 1);
    assert_eq!(batch.events[0].output, "spawn failed");
    assert_eq!(batch.events[0].edited_files, vec!["src/good.rs"]);

    assert_eq!(batch.events[1].command, "cargo test");
    assert_eq!(batch.events[1].exit_code, 1);
    assert_eq!(batch.events[1].output, "timed out");

    assert_eq!(batch.events[2].command, "make lint");
    assert_eq!(batch.events[2].exit_code, 0);
    assert_eq!(batch.events[2].output, "all good");

    // Helper coverage: unwrap_agy_arg & parse_exit_code edge cases.
    assert_eq!(unwrap_agy_arg(&Value::from(42)), None);
    assert_eq!(unwrap_agy_arg(&Value::from("   ")), None);
    assert_eq!(unwrap_agy_arg(&Value::from("\"  \"")), None);
    assert_eq!(unwrap_agy_arg(&Value::from("plain")), Some("plain".into()));
    assert_eq!(
        unwrap_agy_arg(&Value::from("\"quoted\"")),
        Some("quoted".into())
    );

    assert_eq!(parse_exit_code("Command exited with code 7"), Some(7));
    assert_eq!(parse_exit_code("Process exited with code 9"), Some(9));
    assert_eq!(parse_exit_code("Exited with code 12"), Some(12));
    assert_eq!(parse_exit_code("Exit code: -1"), Some(-1));
    assert_eq!(parse_exit_code("Exit code 4"), Some(4));
    assert_eq!(parse_exit_code("no marker here"), None);
}
