# session-memory

[English](./README.md)

**狀態：** 已發布 `v0.3.1`（純本機單一執行檔 Rust 實作，支援 0-token transcript 擷取、rolling prompt capsules、Claude `PreCompact`、選配 CJK bigram FTS5 與原子交接卡合併）。

純本機、單一執行檔的 Rust 記憶工具（`session-memory`），讓 **Claude Code**、**Codex CLI** 與 **Antigravity CLI（`agy`）** 在記憶體有限的開發機上共用每個資料夾與 branch 的工作脈絡——不需要背景 daemon、不需要 Docker 容器、不需要本地 LLM 服務，也不會在專案目錄留下任何檔案。

## 總覽

在同一個 repository 切換 session 或切換不同 coding agent 時，專案的操作習慣（建置與測試指令、環境注意事項）、當前 branch 的工作目標，以及除錯踩過的坑都會反覆遺失。手動 compact 與 reload 每次切換都會消耗大量 token，而依賴 Docker 與本地 LLM 的記憶服務則會對記憶體造成明顯壓力。

`session-memory` 編譯為單一 Rust 執行檔（`session-memory`，release 執行檔 `<=10 MiB`），內建 bundled SQLite（`WAL` + `FTS5` `trigram`）。全流程只在本地執行，沒有開啟任何 agent session 時 daemon RAM 為 `0 MiB`（單次 CLI／hook 呼叫或開啟中的 `stdio` MCP 子行程瞬時 RSS `<=15 MiB`），所有資料都放在專案目錄之外。

## 核心設計

*   **零專案目錄殘留：** 所有資料集中存於 `$XDG_DATA_HOME/session-memory/`（預設 `~/.local/share/session-memory/`，目錄權限 `0700`、檔案權限 `0600`），不會在專案內建立檔案、符號連結或修改 `.gitignore`。
*   **內建 SQLite 詞法檢索與選配 CJK bigram FTS5（`v0.3.0`）：** 採用 SQLite `WAL` + `FTS5`（`tokenize='trigram'`）搭配字面雙引號跳脫與正值 `-bm25()` 排序；針對長度 `<3` 字元的查詢詞（例如 `快取`、`權限`、`測試` 等兩字繁體中文詞彙，以及 `-q`、`ci`、`pr` 等短旗標）自動改走參數化 SQL `instr()` 回退查詢。在 `config.json` 設定 `"cjk_bigram_fts": true`（或執行 `session-memory reindex --cjk-bigram`）即可啟用寫入期 `memories_cjk_fts`（`unicode61`）雙字元索引以加速 `>=2` 字元中文檢索（單次查詢上限 `64` 個 bigram），同時保留對非中文短旗標、單字元中文與未遷移 `v1`/`v2` 資料庫的 `instr()` 相容性。
*   **保留 Prefix Prompt Cache 的兩層注入：**
    *   **Turn-1 bootstrap（`<=500` tokens，含 CJK 字元估算）：** 只在全新 session 的第一輪注入一次（`--resume`、`--continue`、`/clear`、`/compact` 與第 2 輪以後皆略過），外層包覆 `<session-memory-context trust="advisory_only">`。
    *   **按需尾部檢索（`<=800` tokens）：** 透過 `stdio` MCP（`memory_search`）以工具輸出附加在對話尾端，不破壞前綴快取。
*   **Worktree 感知與過期檢查：** 以正規化 `--git-common-dir`（SHA-256 前 8 bytes 轉 16 位小寫十六進位）計算 `workspace_id`，讓 linked worktrees 共用 `repo_durable` 習慣與踩坑紀錄，同時將 `branch_ephemeral` 與 `handoff_checkpoint` 隔離在各別 branch。已刪除的 branch 會在 `Stop`／`gc` 期間降級為 `cold`；引用檔案有異動或找不到 `anchor_commit` 的踩坑紀錄會標記 `[UNVERIFIED / FILES CHANGED]` 或 `[UNVERIFIED / ANCHOR MISSING]`。
*   **已刪除資料夾清理與容量上限：** `registry.sqlite` 追蹤的是 `main_root`（正規化 `--git-common-dir` 的父目錄），因此移除 linked worktree 不會誤標記整個 repo。整個專案資料夾刪除後會先寫入 `missing_since`，保留 14 天緩衝期後自動清理（也可透過 `session-memory gc --prune` 立即清除）。各工作區 `memory.db` 設有 `25 MiB` 軟上限（依序淘汰未釘選的 `cold` 紀錄並執行 `VACUUM`），`diag.jsonl` 則於 `5 MiB` 自動輪替。
*   **0-token 自動 transcript 擷取與 Rolling Prompt Capsules（`v0.2.0`–`v0.3.0`）：** 於 `Stop`、Claude `PreCompact` 與補掃描期間（`Stop`／`gc` 最多補掃描 2 個近期未正常關閉的 session）增量讀取新增的 JSONL 紀錄（單次上限 `1 MiB`，純字串解析、零 LLM 呼叫），涵蓋 Claude Code、Codex CLI 與 `agy`。透過確定性規則將跨 `>=2` 個 session 成功的指令升級為 `repo_durable` 習慣、挖掘 `(error -> fix)` 踩坑紀錄並綁定 `HEAD` 與修改檔案、更新精簡的 `branch_ephemeral` 活動快照（不覆寫手動 `handoff_checkpoint`），並擷取經清理的 **rolling prompt capsules**（單則 `<=160` 字元，每個 branch 上限 `8` 則、每個工作區上限 `64` 則，detached `HEAD` 與 `$HOME`/`/` 略過）。Turn-1 bootstrap 會在 `<=500` tokens 總預算內顯示最多 `3` 則 `[capsule]`（`<=90` tokens），亦可透過 Tier-2 `memory_search` 檢索（`<=800` tokens）。所有寫入內容皆先經過非貪婪包裝標籤移除、密鑰遮蔽、敏感路徑過濾與分隔符號跳脫。
*   **Fail-open 與寫入前清理：** Hook 指令以 `catch_unwind` 包覆並在錯誤時維持 exit `0`。所有寫入與診斷紀錄都會經過未成對分隔符號跳脫（`<session-memory-context`、`</session-memory-context>`、`[mem:`）、密鑰遮蔽、敏感路徑過濾（排除 `.env.example`／`.env.sample`／`.env.template`）與 UTF-8 安全截斷。停用開關包含 `SESSION_MEMORY_DISABLED=1`、`SESSION_MEMORY_INJECT=0`（shadow capture）、`~/.local/share/session-memory/paused` 與 `config.json` 的 `ignore_paths`／`pilot_paths`。

## 支援的 Harness

| Harness | Hook 設定檔 | MCP 設定檔 | 啟動事件 | 結束／維護事件 |
| --- | --- | --- | --- | --- |
| **Claude Code** | `~/.claude/settings.json` | `~/.claude.json` | `SessionStart`（`matcher: "startup"`） | `PreCompact` + `Stop`（略過 `stop_hook_active`） |
| **Codex CLI** | `~/.codex/hooks.json` | `~/.codex/config.toml` | `SessionStart`（每個 session 一次，需於 `/hooks` 核准） | `Stop` |
| **Antigravity CLI（`agy`）** | `~/.gemini/config/hooks.json` | `~/.gemini/config/mcp_config.json` | `PreInvocation`（透過 `$XDG_RUNTIME_DIR` 標記僅執行一次） | `Stop` |

`session-memory` 不會自動改寫現有設定檔；請執行 `session-memory hooks print` 印出帶入實際執行檔路徑的 JSON／TOML 設定片段並手動貼入。若要在開啟 Turn-1 注入前先進行影子驗證（shadow capture），可改用 `session-memory hooks print --shadow`，此模式會在各啟動 hook 指令（Claude Code／Codex CLI 的 `SessionStart` 與 `agy` 的 `PreInvocation`）前加上 `SESSION_MEMORY_INJECT=0 `，同時保留 `PreCompact`、`Stop` 維護與 MCP 工具正常運作。

Claude Code 的 `PreCompact` hook（`session-memory hook claude pre-compact`，別名 `precompact`）會在壓縮前補寫入尚未處理的 transcript、將非空白的 `custom_instructions` 存為經清理的 prompt capsule，並於 `-wal` 超過 `1 MiB` 時執行 passive WAL checkpoint，最後以 fail-open `{}` 與 exit `0` 結束；`SessionStart`（`source: "compact"`）則維持略過 Turn-1 注入以保護前綴 prompt cache。

## CLI 與 MCP 介面（`v0.3.0`）

### CLI 指令

| 指令 | 用途 |
| --- | --- |
| `session-memory hook <claude\|codex\|agy> <start\|stop\|pre-compact>` | Harness hook 入口（支援 `precompact` 別名；永遠回傳 exit `0`） |
| `session-memory mcp` | Session 範圍的 `stdio` MCP server |
| `session-memory show [--branch <name\|all>]` | 顯示即時 git 狀態、當前 handoff 與 repo 紀錄 |
| `session-memory trace [--last \| --id <id>]` | 檢視注入的紀錄 ID、分數、token 估算與耗時 |
| `session-memory search <query> [--cold] [--limit <1..=5>] [--explain]` | 本機 FTS5（`trigram` + 選配 CJK bigram）+ `<3` 字元 `instr()` 搜尋 |
| `session-memory note <text> [--scope repo\|branch] [--kind habit\|gotcha\|note] [--pin] [--file <path>]` | 手動新增紀錄（`--pin` 設定人工保護） |
| `session-memory pin <id> [--unpin]` | 設定或解除人工 `pinned=1` 保護 |
| `session-memory forget <id>` | 立即刪除指定紀錄 |
| `session-memory doctor [--verify]` | 檢查資料庫完整性、最後存取時間、近期錯誤與設定接線 |
| `session-memory gc [--dry-run \| --prune]` | 降級過期 branch、執行 WAL checkpoint、容量淘汰與 tombstone GC |
| `session-memory pause [--off]` | 建立或移除全域暫停標記 |
| `session-memory hooks print [--shadow]` | 印出三套 harness 的 JSON／TOML 設定片段（支援 `--shadow` 模式） |
| `session-memory reindex [--cjk-bigram \| --clear]` | 重建或清除選配的 `memories_cjk_fts` CJK bigram FTS5 索引 |
| `session-memory handoff [--merge] [--branch <name>] --goal <text> [--done ...] [--blocker ...] [--next ...] [--file ...] [--drop ...]` | 建立或原子合併當前 branch 的交接卡（`--drop` 僅限 merge：拿掉去除頭尾空白後全文相同的既有項目，沒對到的會列出） |

### MCP 工具（`stdio` JSON-RPC 2.0）

`session-memory mcp` 依序解析工作區 `cwd`：優先使用明確傳入的 `arguments.cwd`，其次向支援 `initialize.params.capabilities.roots` 的 client 請求 `roots/list`，最後回退至行程啟動目錄。

| 工具 | 用途 |
| --- | --- |
| `memory_bootstrap` | 按需取得 Turn-1 參考脈絡區塊 |
| `memory_search` | 搜尋習慣、踩坑紀錄與 handoff（`limit` 1..=5、`<=800` tokens） |
| `memory_handoff` | 覆寫或原子合併（`mode: "replace" \| "merge"`）當前 branch 的交接卡（各欄位字元加總 `<=1200` 字元）；merge 另可帶 `drop`（要拿掉的既有項目，去頭尾空白後全文比對；搭配 replace 會被拒絕） |
| `memory_pin` | 寫入習慣、踩坑紀錄或筆記（`<=800` 字元；寫入 `pinned=0`，`pinned=1` 保留給人類 CLI） |

## 建置、測試與安裝方式

`.cargo/config.toml` 已設定 `[build] jobs = 2`，搭配 `CARGO_BUILD_JOBS=2` 可避免在 16 GB RAM 環境編譯與測試時佔用過高記憶體。

```bash
# 格式檢查、靜態分析與測試
cargo fmt --check
CARGO_BUILD_JOBS=2 cargo clippy --all-targets -- -D warnings
CARGO_BUILD_JOBS=2 cargo test

# Release 編譯與本機安裝
CARGO_BUILD_JOBS=2 cargo build --release
mkdir -p ~/.local/bin
install -m 0755 target/release/session-memory ~/.local/bin/session-memory
~/.local/bin/session-memory --version

# 印出各 harness 設定片段（一般模式或 shadow 模式）
~/.local/bin/session-memory hooks print
~/.local/bin/session-memory hooks print --shadow
```

## 路線圖

*   **`v0.1.0`（已發布）：** 核心儲存引擎、批次 git 快照、過期檢查、寫入前清理、`claude`／`codex`／`agy` hook adapters、`stdio` MCP server、12 項維運 CLI 指令與 `hooks print [--shadow]`。
*   **`v0.2.0`（已發布）：** Schema `v2` 遷移、跨 `claude`／`codex`／`agy` 的增量 JSONL transcript 擷取與 `Ctrl+C` 補掃描、自動習慣升級、`(error -> fix)` 踩坑挖掘，以及不覆寫手動交接卡的 branch 活動快照。
*   **`v0.3.0`（已發布）：** Schema `v3` 遷移、rolling prompt capsules（`8`/branch 與 `64`/工作區環狀緩衝區、Turn-1 `<=90`-token `[capsule]` 顯示、Tier-2 檢索）、Claude `PreCompact` fail-open 寫入（`hook claude pre-compact`），以及選配的寫入期 CJK bigram FTS5（`cjk_bigram_fts` 與 `reindex`）。
*   **`v0.3.1`（已發布）：** 原子 `memory_handoff(mode="merge")`、CLI `session-memory handoff [--merge]`，與可攜式 `skills/memory-cooking/SKILL.md`（無交接卡時建立新卡，已有交接卡時自動走合併模式；超過 `1200` 字元不靜默裁切，改回傳完整合併 ground truth 供使用者決定刪減）。
