# session-memory

[繁體中文](./README.zh-TW.md)

**Status:** `v0.3.1` shipped (local single-binary Rust implementation with zero-token transcript capture, rolling prompt capsules, Claude `PreCompact` flushing, optional CJK bigram FTS5, and atomic handoff merging).

A local-only, single-binary Rust memory tool (`session-memory`) that gives **Claude Code**, **Codex CLI**, and **Antigravity CLI (`agy`)** shared per-folder and per-branch continuity on memory-constrained workstations — with no background daemon, no Docker containers, no local LLM server, and zero files written inside project repositories.

## Overview

Switching sessions or coding agents inside the same repository repeatedly drops operational habits (build/test commands, environment quirks), active branch intent, and debugging gotchas. Manual session compaction and reload burn thousands of tokens across every boundary, while Docker- and LLM-backed memory servers add gigabytes of RAM pressure.

`session-memory` builds into a single Rust binary (`session-memory`, `<=10 MiB` release binary) backed by bundled SQLite (`WAL` + `FTS5` `trigram`). It stays strictly local, keeps `0 MiB` daemon RAM when no agent session is open (`<=15 MiB` transient RSS per CLI/hook call or active `stdio` MCP child process), and stores all state outside project working trees.

## Core Design

*   **Zero project-directory footprint:** All data lives under `$XDG_DATA_HOME/session-memory/` (default `~/.local/share/session-memory/`, `0700` dir / `0600` files). No files, symlinks, or `.gitignore` changes are written inside project folders.
*   **Bundled SQLite lexical retrieval & optional CJK bigram FTS5 (`v0.3.0`):** Uses SQLite `WAL` + `FTS5` (`tokenize='trigram'`) with literal phrase quoting and positive `-bm25()` scoring, plus a parameterized SQL `instr()` fallback for `<3`-character tokens (2-character Traditional Chinese terms such as `快取`, `權限`, `測試`, and short flags such as `-q`, `ci`, `pr`). Enabling `"cjk_bigram_fts": true` in `config.json` (or running `session-memory reindex --cjk-bigram`) activates an optional write-time `memories_cjk_fts` (`unicode61`) bigram index for `>=2`-char CJK queries (`<=64` query bigrams) while preserving full `instr()` fallback compatibility for non-CJK flags, 1-char CJK terms, and unmigrated `v1`/`v2` databases.
*   **Prompt-cache-safe two-tier delivery:**
    *   **Turn-1 bootstrap (`<=500` tokens, CJK-aware):** Injected once on fresh sessions only (skipped on `--resume`, `--continue`, `/clear`, `/compact`, and turns 2..N) wrapped in `<session-memory-context trust="advisory_only">`.
    *   **On-demand tail search (`<=800` tokens):** Served through `stdio` MCP (`memory_search`) and appended at the conversation tail as normal tool output.
*   **Worktree-aware scoping & staleness witnesses:** Derives `workspace_id` from canonical `--git-common-dir` (first 8 bytes of SHA-256 as 16 lowercase hex characters) so linked worktrees share `repo_durable` habits and gotchas while keeping `branch_ephemeral` and `handoff_checkpoint` isolated per branch. Stale branches demote to `cold` during `Stop`/`gc`, and gotchas pointing to changed files or missing commits are tagged `[UNVERIFIED / FILES CHANGED]` or `[UNVERIFIED / ANCHOR MISSING]`.
*   **Deleted-folder cleanup & storage bounds:** Tracks `main_root` (parent of canonical `--git-common-dir`) in `registry.sqlite` so deleting a linked worktree never tombstones the active repository. Deleted project directories enter a 14-day grace window (`missing_since`) before cleanup (or immediate removal via `session-memory gc --prune`). Each workspace `memory.db` enforces a `25 MiB` soft cap (FIFO eviction of unpinned `cold` rows + `VACUUM`), and `diag.jsonl` rotates at `5 MiB`.
*   **Zero-token automatic transcript capture & rolling prompt capsules (`v0.2.0`–`v0.3.0`):** During `Stop`, Claude `PreCompact`, and bounded catch-up (up to 2 recent unclosed sessions on `Stop`/`gc`), `session-memory` incrementally reads newly appended JSONL transcript lines (`<=1 MiB` tail cap per call, pure string parsing with zero LLM calls) across Claude Code, Codex CLI, and `agy`. It deterministically promotes recurring passing commands (`>=2` distinct sessions) as `repo_durable` habits, mines `(error -> fix)` command gotchas anchored to `HEAD` and edited files, updates a compact `branch_ephemeral` activity snapshot without ever overwriting manual `handoff_checkpoint` cards, and captures sanitized **rolling prompt capsules** (`<=160` chars, bounded ring buffer of `8`/branch and `64`/workspace, skipped on detached `HEAD` and `$HOME`/`/`). Up to `3` recent `[capsule]` lines surface in Turn-1 bootstrap (`<=90` tokens within the `<=500`-token budget), and stored capsules remain searchable via Tier-2 `memory_search` (`<=800` tokens). All captured text passes through non-greedy wrapper stripping, secret redaction, sensitive-path filtering, and delimiter escaping before persistence.
*   **Fail-open & pre-write hygiene:** Hook commands catch unwinding panics and always exit `0`. Every write and diagnostic snippet passes through unbalanced delimiter escaping (`<session-memory-context`, `</session-memory-context>`, `[mem:`), secret redaction, sensitive-path filtering (`.env.example`/`.env.sample`/`.env.template` exempted), and UTF-8 safe truncation. Kill switches: `SESSION_MEMORY_DISABLED=1`, `SESSION_MEMORY_INJECT=0` (shadow capture), `~/.local/share/session-memory/paused`, and `config.json` `ignore_paths`/`pilot_paths`.

## Supported Harnesses

| Harness | Hook Config | MCP Config | Startup Event | Stop Event |
| --- | --- | --- | --- | --- |
| **Claude Code** | `~/.claude/settings.json` | `~/.claude.json` | `SessionStart` (`matcher: "startup"`) | `PreCompact` + `Stop` (skips `stop_hook_active`) |
| **Codex CLI** | `~/.codex/hooks.json` | `~/.codex/config.toml` | `SessionStart` (once per session; requires `/hooks` approval) | `Stop` |
| **Antigravity CLI (`agy`)** | `~/.gemini/config/hooks.json` | `~/.gemini/config/mcp_config.json` | `PreInvocation` (once via `$XDG_RUNTIME_DIR` marker) | `Stop` |

`session-memory` does not patch live harness config files automatically. Use `session-memory hooks print` to print the JSON/TOML snippets with your resolved binary path, or `session-memory hooks print --shadow` to prepend `SESSION_MEMORY_INJECT=0 ` to each startup hook command (`SessionStart` on Claude Code / Codex CLI, `PreInvocation` on `agy`) while leaving `PreCompact`, `Stop` maintenance, and MCP tools active for shadow verification before enabling Turn-1 injection.

Claude Code's `PreCompact` hook (`session-memory hook claude pre-compact`, alias `precompact`) flushes trailing transcript events, persists any non-empty `custom_instructions` as a sanitized prompt capsule, and runs a passive WAL checkpoint (`>1 MiB` threshold) before returning fail-open `{}` with exit `0`, while `SessionStart` (`source: "compact"`) continues to skip Turn-1 injection so prompt prefixes stay cache-safe.

## CLI & MCP Interface (`v0.3.0`)

### CLI Commands

| Command | Purpose |
| --- | --- |
| `session-memory hook <claude\|codex\|agy> <start\|stop\|pre-compact>` | Harness hook dispatcher (`precompact` alias supported; always exits `0`) |
| `session-memory mcp` | Session-scoped `stdio` MCP server |
| `session-memory show [--branch <name\|all>]` | Display live git state, active handoff, and repo items |
| `session-memory trace [--last \| --id <id>]` | Inspect injected record IDs, scores, tokens, and latency |
| `session-memory search <query> [--cold] [--limit <1..=5>] [--explain]` | Local FTS5 (`trigram` + optional CJK bigram) + `<3`-char `instr()` search |
| `session-memory note <text> [--scope repo\|branch] [--kind habit\|gotcha\|note] [--pin] [--file <path>]` | Save a manual entry (`--pin` sets human protection) |
| `session-memory pin <id> [--unpin]` | Set or clear human `pinned=1` protection |
| `session-memory forget <id>` | Delete a memory entry immediately |
| `session-memory doctor [--verify]` | Check DB integrity, registry age, recent errors, and config wiring |
| `session-memory gc [--dry-run \| --prune]` | Demote stale branches, checkpoint WAL, enforce quota, and run tombstone GC |
| `session-memory pause [--off]` | Create or remove the global pause marker |
| `session-memory hooks print [--shadow]` | Print JSON/TOML snippets for all three harnesses (optionally in shadow mode) |
| `session-memory reindex [--cjk-bigram \| --clear]` | Rebuild or clear the optional `memories_cjk_fts` CJK bigram FTS5 index |
| `session-memory handoff [--merge] [--branch <name>] --goal <text> [--done ...] [--blocker ...] [--next ...] [--file ...] [--drop ...]` | Save or atomically merge the active branch handoff card (`--drop` is merge-only: removes existing items equal after trimming; unmatched ones are listed) |

### MCP Tools (`stdio` JSON-RPC 2.0)

`session-memory mcp` resolves the workspace `cwd` in order: explicit `arguments.cwd`, client `roots/list` (when `initialize.params.capabilities.roots` is advertised), then process spawn `cwd`.

| Tool | Purpose |
| --- | --- |
| `memory_bootstrap` | Return the Turn-1 advisory context block on demand |
| `memory_search` | Search habits, gotchas, and handoffs (`limit` 1..=5, `<=800` tokens) |
| `memory_handoff` | Replace or atomically merge (`mode: "replace" \| "merge"`) the active branch handoff card (`<=1200` chars across card fields); merge also accepts `drop` (existing items to remove, trimmed full-text match; rejected with replace) |
| `memory_pin` | Save a habit, gotcha, or note (`<=800` chars; writes `pinned=0`, reserving `pinned=1` for human CLI) |

## Build, Test & Install

`.cargo/config.toml` sets `[build] jobs = 2`, and passing `CARGO_BUILD_JOBS=2` keeps peak compile-time memory usage bounded on 16 GB RAM hosts.

```bash
# Format, lint, and test
cargo fmt --check
CARGO_BUILD_JOBS=2 cargo clippy --all-targets -- -D warnings
CARGO_BUILD_JOBS=2 cargo test

# Release build and local install
CARGO_BUILD_JOBS=2 cargo build --release
mkdir -p ~/.local/bin
install -m 0755 target/release/session-memory ~/.local/bin/session-memory
~/.local/bin/session-memory --version

# Print harness snippets (normal or shadow mode)
~/.local/bin/session-memory hooks print
~/.local/bin/session-memory hooks print --shadow
```

## Roadmap

*   **`v0.1.0` (Shipped):** Core storage engine, batched git snapshots, staleness witnesses, pre-write hygiene, `claude`/`codex`/`agy` hook adapters, `stdio` MCP server, 12-command operator CLI, and `hooks print [--shadow]`.
*   **`v0.2.0` (Shipped):** Schema `v2` migration, incremental JSONL transcript capture across `claude`/`codex`/`agy` with `Ctrl+C` catch-up, automatic habit promotion, `(error -> fix)` gotcha mining, and non-clobbering branch activity snapshots surfaced in Turn-1 bootstrap.
*   **`v0.3.0` (Shipped):** Schema `v3` migration, rolling prompt capsules (`8`/branch & `64`/workspace ring buffer, `<=90`-token Turn-1 `[capsule]` surfacing, Tier-2 search), Claude `PreCompact` fail-open flushing (`hook claude pre-compact`), and optional write-time CJK bigram FTS5 (`cjk_bigram_fts` + `reindex`).
*   **`v0.3.1` (Shipped):** Atomic `memory_handoff(mode="merge")`, CLI `session-memory handoff [--merge]`, and portable `skills/memory-cooking/SKILL.md` (empty branch creates initial handoff; non-empty branch runs merge mode; merges exceeding `1200` chars never silently drop items and return the full merged ground truth for the user to prune).
