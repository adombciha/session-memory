# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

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
