# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- **Handoff merge drop list (`store_v3`, `store`, `mcp`, `cli`, `cli_ops`):** merge 現在可帶 drop list，明確拿掉目前交接卡上的既有項目。CLI 用可重複的 `--drop`，MCP `memory_handoff` 用 `drop` 陣列。
  - 比對規則與 merge 去重相同：去掉頭尾空白後全文相同。drop 同時套用在舊卡的 completed、blockers、next_steps；新傳入的項目一律保留，goal 與 `referenced_files` 不受影響。
  - drop 在 1200 字元檢查之前套用，可以用它把過長的卡片刪減到上限以內。
  - 沒對到的項目不算錯誤，會在 CLI 輸出與 MCP 回應中列出（`HandoffOutcome::unmatched_drops`）。空字串與重複的項目會被忽略。
  - replace 搭配非空的 drop list 會被拒絕（新的 `StoreError::DropListNeedsMerge`），而且什麼都不存。

### Changed

- `MemoryStore::save_handoff` 多接一個 drop list 參數，回傳 `HandoffOutcome`（`id`、`redacted_count`、`unmatched_drops`）。
- **MCP `memory_handoff` on detached HEAD (`git`, `cli_ops`, `mcp`):** 現在可帶明確的 `branch` 寫入，規則與 CLI `--branch` 相同。空白的 `branch` 視為未指定，沒有 `branch` 時仍拒絕且不寫入任何資料。這條規則集中在 `WorkspaceInfo::handoff_branch`，CLI 與 MCP 共用。

### Tests

- **Hermetic spawned binaries (`tests/handoff_merge.rs`, `tests/adversarial_regression.rs`):**
  - Every integration test that launches `session-memory` now clears `SESSION_MEMORY_DISABLED` and `SESSION_MEMORY_INJECT` for the child process, so an exported `SESSION_MEMORY_DISABLED=1` (as in the pipeline baseline) no longer makes `mcp_and_cli_handoff_merge_end_to_end` fail. That test also gives the child its own temporary `HOME`.
  - The `$HOME` symlink refusal test and the concurrent `note` test now reach the real code path instead of being short-circuited by the inherited kill switch. No assertion was changed and `src/` is untouched.

## [0.3.1] - 2026-12-20

### Added

- **Atomic handoff merging (`store_v3`, `store`, `mcp`):**
  - Added `HandoffMode` (`Replace` / `Merge`) and `MemoryStore::save_handoff` inside a single `BEGIN IMMEDIATE` transaction so concurrent sessions can merge onto the active branch handoff without losing each other's items (union-deduping `completed`/`blockers`/`next_steps`/`referenced_files`, dropping newly completed items from old `blockers`/`next_steps`, and never silently trimming items above `1200` chars — returning `StoreError::HandoffTooLong` with the full merged ground truth for the user to prune while leaving the active card untouched).
  - Extended MCP `memory_handoff` with optional `mode: "replace" | "merge"` (default `"replace"`).
- **CLI `handoff` command (`cli`, `cli_ops`):**
  - Added `session-memory handoff [--merge] [--branch <name>] --goal <text> [--done ...] [--blocker ...] [--next ...] [--file ...]`.
- **Portable `memory-cooking` skill (`skills/memory-cooking/SKILL.md`):**
  - Added a cross-harness skill implementing the single-command flow: create an initial handoff when the branch has none, run `memory_handoff(mode="merge")` when an active handoff exists, distill durable `memory_pin` entries, and clean up confirmed noisy unpinned telemetry.
- **Integration tests (`tests/handoff_merge.rs`):**
  - Covers empty-branch creation, non-empty merge deduplication and completion clearing, no-silent-drop overflow ground-truth output and atomic rollback, concurrent merges, MCP `mode="merge"` / invalid mode handling, and CLI `handoff --merge`.

### Changed

- Bumped `Cargo.toml` version and MCP `serverInfo.version` to `0.3.1`.

## [0.3.0] - 2026-12-20

### Added

- **Rolling prompt capsules (`capture_capsules`, `capture_parsers`, `store_v3`, `retrieve`):**
  - Passively extracts user prompts (`RawPromptEvent`) from Claude, Codex, and `agy` transcripts during `Stop`, Claude `PreCompact`, and `gc` catch-up (with prompt-only session cursor persistence so `byte_offset` advances even without commands or file edits).
  - Applies non-greedy per-block wrapper stripping (`<session-memory-context>`, `<environment_context>`, `<system-reminder>`, `<INSTRUCTIONS>`), whitespace collapsing, pre-write secret/path redaction (dropping `[REDACTED_PATH]`, `[REDACTED PRIVATE KEY]`, and `<4`-char inputs), delimiter escaping, and `160`-char UTF-8 truncation (`sanitize_capsule_text`).
  - Stores `MemoryKind::Capsule` (`scope='branch_ephemeral'`, `origin='telemetry'`, `pinned=0`) inside a bounded ring buffer (`8` newest unpinned capsules per branch, `64` per workspace), skipping detached `HEAD` and `$HOME`/`/`.
  - Surfaces up to `3` recent branch `[capsule]` lines in Turn-1 bootstrap (`<=90` tokens within the `<=500`-token budget) and includes capsules in Tier-2 `memory_search` (`<=800` tokens, `scope_weight` `1.1`).
- **Claude `PreCompact` handling (`adapters`, `cli`, `capture`, `config`):**
  - Added `HookPhase::PreCompact` (`hook claude pre-compact` / `precompact` alias), `AdapterError::UnsupportedPhase` for Codex/`agy`, and `ClaudePreCompactPayload` parsing (`trigger`, `transcript_path`, `custom_instructions`).
  - Flushes transcript observations/capsules, persists non-empty `custom_instructions` as a sanitized capsule, runs passive WAL checkpointing (`>1 MiB`), and returns fail-open `{}` with exit `0` while keeping `SessionStart` (`source: "compact"`) cache-safe.
  - Updated `session-memory hooks print [--shadow]` to emit Claude Code's `PreCompact` hook without `SESSION_MEMORY_INJECT=0`.
- **Optional write-time CJK bigram FTS5 indexing (`cjk`, `store_v3`, `retrieve_search`, `cli_ops`):**
  - Added `Config.cjk_bigram_fts` (default `false`), schema `v3` (`PRAGMA user_version = 3`) transactional `v2 -> v3` migration (`OpenMode::Read` remains strictly read-only), `memories_cjk_fts` (`tokenize='unicode61'`), `memory_meta['cjk_fts_ready']`, and `session-memory reindex [--cjk-bigram | --clear]`.
  - Indexes deduplicated overlapping 2-char CJK bigrams from `content` + `referenced_files` on every write (`DELETE` + `INSERT` in `BEGIN IMMEDIATE`; cleared on delete via `memories_ad` and cleared on toggle-off writes), and queries `memories_cjk_fts` (`<=64` query bigrams) while preserving parameterized `<3`-char `instr()` fallback for non-CJK short tokens, 1-char CJK queries, disabled configs, and unindexed/unmigrated DBs.
- **Hardening & module splits (`capture`, `capture_parsers`, `diag`, `store_registry`, `retrieve_search`, `cli_ops`):**
  - Updated `sanitize_command` to strip chained `cd <dir> &&` prefixes and split oversized modules so every `.rs` file remains strictly `< 800` lines.

### Changed

- Bumped `Cargo.toml` version and MCP `serverInfo.version` to `0.3.0`.

## [0.2.0] - 2026-12-20

### Added

- **Zero-LLM-token automatic transcript capture (`capture`, `store_capture`):**
  - Incremental byte-offset JSONL readers for Claude Code (`assistant`/`user` `tool_use`/`tool_result`, skipping `isSidechain`/`isMeta`/`isCompactSummary`), Codex CLI (`response_item` `function_call`/`custom_tool_call` including `apply_patch`), and Antigravity CLI (`agy` `PLANNER_RESPONSE`/`GENERIC` with double-encoded JSON arg unwrapping and fallback transcript path resolution).
  - Bounded `1 MiB` tail reads on `Stop`, clean line-boundary recovery on truncation/rotation, and bounded catch-up (up to `2` recent unclosed sessions) during `Stop` and `gc` so transcripts survive `Ctrl+C`.
  - Deterministic extraction rules writing `origin='telemetry'` (`pinned=0`): recurring passing command habit promotion (`>=2` distinct sessions), `(error -> fix)` gotcha mining within a 5-turn window anchored to `HEAD` and edited files, and automatic `branch_ephemeral` / `branch_state` activity snapshots that never overwrite manual `handoff_checkpoint` cards.
  - Pure string/char parsing (zero new `Regex` allocations, zero new dependencies) with full pre-write secret redaction, sensitive-path dropping (`.env*`, `~/keys/*`, `~/.ssh/*`, `*.pem`), and `<session-memory-context>` delimiter escaping.
- **Schema `v2` & transactional migration (`store`, `store_capture`):**
  - Idempotent `BEGIN IMMEDIATE` `v1 -> v2` migration in `OpenMode::Write` (preserving `OpenMode::Read` strictly read-only) that widens `memories.origin` to include `'telemetry'`, preserves all existing row IDs and rebuilds `memories_fts`, extends `session_cursors` with `transcript_path` and `byte_offset`, and adds `command_observations` capped at `200` latest rows.
- **Turn-1 bootstrap activity surfacing (`retrieve`):**
  - Surfaces `[branch]` when no manual handoff exists (`<=220` tokens) and compact `[activity]` (`<=90` tokens) when a newer telemetry snapshot exists from another session after an older manual handoff, keeping total bootstrap `<=500` tokens.
- **Integration tests & sanitized fixtures (`tests/capture_transcripts.rs`):**
  - End-to-end coverage for `v1 -> v2` migration, all three transcript parsers, incremental cursors, habit promotion, `(error -> fix)` mining, manual handoff precedence, `Ctrl+C` catch-up, truncation, `>1 MiB` tail reads, and transcript hygiene.

### Changed

- Updated `Cargo.toml` version and MCP `serverInfo.version` (via `env!("CARGO_PKG_VERSION")`) to `0.2.0`.
- Extended `HookEventV1` and all three harness adapters with optional `transcript_path` and `last_assistant_message` fields.

## [0.1.0] - 2026-12-20

### Added

- **Out-of-tree XDG SQLite storage engine (`store`):**
  - Global `registry.sqlite` and per-workspace `memory.db` (`PRAGMA user_version = 1`) stored under `$XDG_DATA_HOME/session-memory` (`0700` directories / `0600` files) using bundled SQLite in `WAL` mode.
  - `FTS5` `trigram` virtual table (`memories_fts`) synced via triggers, paired with parameterized `instr()` fallback for `<3`-character queries.
  - Bounded `injections` audit table (capped at 500 latest rows), `session_cursors` deduplication, `wal_checkpoint(PASSIVE)` on `Stop` when `-wal` exceeds `1 MiB`, `25 MiB` soft-cap FIFO eviction of unpinned `cold` rows with `VACUUM` + `wal_checkpoint(TRUNCATE)`, and `.corrupt.*` quarantine capped at `3` snapshots.
- **Worktree-safe Git identity & staleness witnesses (`git`):**
  - Canonical `--git-common-dir` SHA-256 `workspace_id` resolution so linked worktrees share `repo_durable` knowledge while isolating `branch_ephemeral` and `handoff_checkpoint` entries per branch.
  - Bounded `20 ms` git queries (`-c core.fsmonitor=false`, `--no-optional-locks`), detached-`HEAD` handoff protection, stale-branch demotion via `refs/heads`, worktree-local file witness verification (`[UNVERIFIED / FILES CHANGED]`, `[UNVERIFIED / ANCHOR MISSING]`), and 14-day `main_root` tombstone GC.
- **Pre-write hygiene, exemption gates & diagnostics (`config`, `hygiene`):**
  - Split exemption (`is_exempt` via `SESSION_MEMORY_DISABLED=1`, `<data_dir>/paused`, and `ignore_paths`) vs. Turn-1 injection gating (`should_inject_turn1` via `SESSION_MEMORY_INJECT != "0"` and `pilot_paths`).
  - Unbalanced delimiter escaping (`<session-memory-context`, `</session-memory-context>`, `[mem:`), secret-assignment/token/PEM redaction, sensitive-path filtering (with `.env.example`, `.env.sample`, and `.env.template` exempted), UTF-8 safe truncation, and `5 MiB` `diag.jsonl` rotation.
- **Two-tier prompt-cache-safe retrieval (`retrieve`):**
  - CJK-aware token estimator enforcing `<=500`-token Turn-1 `<session-memory-context>` bootstrap (with `<=220`-token active handoff budget) and `<=800`-token Tier-2 ranked search combining `bm25`, `instr()`, scope boosts, recency decay, and witness penalties.
- **Harness adapters & `stdio` MCP server (`adapters`, `mcp`):**
  - Hook adapters for Claude Code (`claude`), Codex CLI (`codex`), and Antigravity CLI (`agy`) with `$XDG_RUNTIME_DIR` fast-path marker short-circuiting and fail-open `exit 0` panic recovery.
  - Newline-delimited JSON-RPC 2.0 `stdio` MCP server exposing `memory_bootstrap`, `memory_search`, `memory_handoff`, and `memory_pin`, with `capabilities.roots` (`roots/list`) workspace resolution fallback and `$HOME`/`/` write guards.
- **Operator CLI & tests (`cli`, `main`, `tests/`):**
  - 12-command operator CLI: `hook`, `mcp`, `show`, `trace`, `search`, `note`, `pin`, `forget`, `doctor`, `gc`, `pause`, and `hooks print [--shadow]`.
  - Integration test suites (`storage_concurrency`, `lifecycle_gc`, `hygiene_and_witness`, `adapters_and_mcp`) with deterministic fixtures, plus bilingual documentation (`README.md`, `README.zh-TW.md`) and `.cargo/config.toml` (`jobs = 2`).
