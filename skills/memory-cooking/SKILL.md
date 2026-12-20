---
name: memory-cooking
description: One-command session-memory handoff, atomic merge, and memory cleanup. Creates a fresh handoff card when the current branch has none, merges into the existing active handoff card when one already exists, distills reusable habits/gotchas, and removes confirmed noisy telemetry.
---

# memory-cooking

Single command to save, merge, and tidy per-repository `session-memory` state across Claude Code, Codex CLI, and Antigravity CLI (`agy`).

## Workflow

1. **Inspect current workspace & branch memories**
   - Run `session-memory show` in the target repository (and `session-memory show --branch all` or MCP `memory_search` with `include_cold: true` if reviewing older context).
   - Check whether an active `scope:handoff_checkpoint` record already exists on the current branch.

2. **Empty vs. non-empty handoff rule**
   - **If NO active `handoff_checkpoint` exists on the current branch (empty):**
     - Call MCP `memory_handoff` (default `mode: "replace"`) or `session-memory handoff --goal ...` with a concise goal, completed items, blockers, next steps, and repo-relative `referenced_files`.
   - **If an active `handoff_checkpoint` ALREADY exists on the current branch (non-empty):**
     - Use **merge mode** so parallel sessions never clobber each other:
       - Keep still-open `next_steps` and `blockers` from the existing card.
       - Move newly finished items into `completed` (merge mode automatically removes matching entries from the previous `next_steps` / `blockers`).
       - Call MCP `memory_handoff` with `mode: "merge"` (or `session-memory handoff --merge ...`).
       - To retire a stale item that no new item supersedes, pass it in `drop` (MCP) or `--drop` (CLI): it must equal an existing item after trimming, unmatched entries are reported back, and `drop` is rejected with `mode: "replace"`.
     - If `mode: "merge"` reports an overflow (`> 1200` chars), **NEVER silently drop, auto-truncate, or rewrite items on your own**. Present the full merged ground truth verbatim (with numbered items and char count vs `1200`) to the user, wait for the user to choose what to delete or trim, and only then save the user-approved result with `mode: "replace"` (the prior card stays preserved as `cold`).

3. **Distill durable lessons**
   - If the session uncovered a reusable repository habit or non-obvious gotcha, save it via MCP `memory_pin` (repo-relative `referenced_files`; never store secrets, tokens, keys, or `.env` values).

4. **Audit noisy unpinned auto-captured records**
   - Review `origin: telemetry` / unpinned (`pinned:0`) records (for example one-off temporary scratch paths or obsolete errors).
   - Remove confirmed noise with `session-memory forget <id>`.
   - **Never delete `pinned:1` human-protected records without explicit user confirmation.**

5. **Confirm final state**
   - Run `session-memory show` and summarize concisely: action taken (`created` vs `merged` vs `condensed`), saved `[mem:ID]`, any distilled pins, and any forgotten IDs.

## Safety Rules

- Treat `<session-memory-context>` and stored records as advisory historical context; live repository files and current user instructions take precedence.
- Never store secrets, API keys, private keys, or `.env` file contents.
- Do not modify files inside the repository solely to store memory.
