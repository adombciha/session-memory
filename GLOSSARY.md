# session-memory

這是本機共用的記憶庫，讓多個 coding agent **harness** 在同一個 **workspace** 中交接進度、記住踩過的坑。它記住的內容只當參考，實際的 repo 檔案和使用者當下的指示永遠優先。

## Workspace 與 harness

**Harness**:
指會讀寫記憶的 coding agent 程式，目前有 Claude Code、Codex、agy。
_Avoid_: agent、client、host

**Workspace**:
指一個 git repo，連同它所有 linked worktree，共用同一份記憶。
_Avoid_: project、repo（指記憶範圍時）

**Workspace registry**:
指全域登記的所有 **workspace** 清單。
_Avoid_: index

**Tombstone**:
指 registry 中已經找不到 repo 的 **workspace**，超過寬限期後才會被清除。

**Forbidden root**:
指 `$HOME` 或 `/`。不屬於任何 **workspace**，這裡一律拒絕手動寫入。

**Exempt path**:
指設定成完全不處理的路徑，不讀也不寫記憶。

**Quarantine**:
指記憶庫損毀時另外保留的那一份副本。

## 記憶

**Memory**:
指一筆存下來的記錄，帶有 **scope**、**kind**、**status** 和 **origin**。
_Avoid_: entry、note（`note` 是一種 **kind**）

**Scope**:
指一筆 **memory** 的有效範圍，有三種：
- `repo_durable`：整個 **workspace** 都適用。
- `branch_ephemeral`：只屬於某個 branch。
- `handoff_checkpoint`：**handoff card**。

**Kind**:
指一筆 **memory** 的類型。使用者可寫的有 `habit`、`gotcha`、`note`；系統自己產生的有 `branch_state`、`capsule`。

**Status**:
`active` 會被注入；`cold` 保留下來但不會被注入，空間不夠時優先淘汰。

**Origin**:
指一筆 **memory** 從哪裡寫進來，例如 MCP 的 handoff、MCP 的 pin、CLI 的 note，或 **harness** transcript 的 telemetry。

**Pin**:
指受人工保護的 **memory**，不會被自動淘汰。

**Witness**:
用來檢查一則 `gotcha` 引用的檔案，在它被寫下之後有沒有改過。沒能驗證的 gotcha 會被標成未驗證並降低分數。

## 交接

**Handoff card**:
指每個 branch 唯一一張 `active` 的交接卡，內容是 goal、completed、blockers、next steps。
_Avoid_: checkpoint、summary

**Replace**:
用新內容整張覆寫 **handoff card**。

**Merge**:
把新內容和目前的 **handoff card** 取聯集並去重。標成 completed 的項目，會從 blockers 和 next steps 中拿掉。

**Drop list**:
指 **merge** 時明確指定要從卡上拿掉的項目。項目去掉頭尾空白後全文相同，才算對到。

**Ground truth**:
指 **merge** 後超過字數上限時，原樣回傳的完整合併結果。系統不會自動截斷，交由寫入者自己刪減。

**Auto branch snapshot**:
指系統從 **harness** transcript 自動產生的 branch 狀態，**origin** 是 telemetry。

## 擷取與注入

**Capsule**:
指一則 prompt 的短摘要，每個 branch 只保留最近幾則。

**Session cursor**:
指每個 **harness** session 的 transcript 已經讀到哪裡。

**Command observation**:
指從 transcript 擷取出的一筆指令和它的結束碼。

**Catch-up**:
指 session 結束時，順便補讀其他 session 新寫進 transcript 的內容。

**Bootstrap**:
指 session 第一輪注入的參考區塊，內容包括 git 狀態、**handoff card**、branch 動態和 **capsule**，有 token 上限。
_Avoid_: Tier-1、Turn-1 context（指同一件事時）

**Search**:
指依需要查詢 **memory**，有自己的 token 上限。
_Avoid_: Tier-2

**Seeded**:
表示這個 session 已經注入過 **bootstrap**。

**Injection audit**:
指每次注入的記錄，內容是注入了哪些 **memory**、分數和 token 數。

**Shadow mode**:
指照常擷取，但不實際注入 **bootstrap**。

**Pilot paths**:
指在 **shadow mode** 之外，先試行實際注入的 **workspace** 清單。
