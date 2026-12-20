# 不靠額外模型，讓 bootstrap 變得有用：capsule 過濾、Stop hook 催寫 handoff、依實際修改的 workspace 歸屬

* **Author:** adombciha
* **Date:** 2026-12-20

## Overview

目前 session-memory 在 session 開頭注入的 **bootstrap**，owner 認為沒有用處。2026-12-20 實際觀察到的情況：

- 一次 bootstrap 注入 4 筆記錄：1 張過時的 **handoff card**，加上 3 則 **capsule**，內容只有 "merge"、"do it"、"commit"。
- store 裡還有好幾種不該存的 capsule：
  - `<task-notification>` 系統通知
  - "[Request interrupted by user for tool use]"
  - slash command 外層包的 `<command-message>`/`<command-name>`/`<command-args>`
  - Claude Code 的 compaction 指令
  - agy 外層包著 `<USER_REQUEST>` 的 prompt
- 一個從 `~/ai-dev-workflow` 啟動的 session，後半段都在改 `~/session-memory`，所有記錄卻都歸到 ai-dev-workflow 這個 **workspace**。

這份構想想在三個條件下改善：不跑任何額外模型（不用 Ollama、不用付費 API）、hook 維持時間預算（owner 已放寬到 300 ms）、一律 exit 0。做法分三部分：

1. **Capsule 過濾**：在 hook 裡用固定規則拿掉 harness 外層標籤，略過不是使用者內容的 prompt。
2. **Stop hook 催寫**：這個 session 有修改檔案或 commit，而且之後沒有寫入或 merge 過 handoff card 時，Stop hook 請 session 裡正在跑的模型自己呼叫 `memory_handoff`（mode=merge）。hook 只負責檢查有沒有寫。純問答的 session 不催。
3. **歸屬**：capsule、**auto branch snapshot**、催寫的對象，都跟著實際修改或 commit 的 workspace 走，不再跟著啟動資料夾。純問答的 capsule 留在啟動資料夾的 workspace。

使用者是在同一台機器上交替使用 Claude Code 和 agy 的 owner。Codex 已安裝但沒有訂閱，不在範圍內。

## Analysis

**審查狀態：** 七個鏡頭都完成了：`egm-design`、`egm-codebase-details`、`egm-zoom-out`、`egm-comprehension`、`egm-implementation-readiness`、`egm-structural`、`egm-inventive-catalyst`，沒有任何鏡頭標為 `not run`。

**引用的查核程度：**

- **彙整者親自讀過核對的：**
  - `adapters/agy.rs` 全檔
  - `capture_capsules.rs:1-175`
  - `capture_parsers.rs:1-150`、`280-400`
  - `cli.rs:220-413`
  - `capture.rs:186-245`、`570-615`
  - `retrieve.rs:225-304`
  - `store_v3.rs:66-80`、`160-189`
  - `mcp.rs:495-506`，以及確認全檔只有 799 行
  - `claude.rs:98-117`
  - `store.rs:560-621`（Write 模式 busy 重試 12 次，每次 sleep 25 ms）
  - `config.rs` 的各項常數
  - forbidden root 的位置：三個具名函式 `capture.rs:731`、`cli.rs:464`、`mcp.rs:313`，加上 `cli_ops.rs:262` 的一處 inline 寫法
  - 用 grep 確認 `HOOK_READ_TIMEOUT_MS`、`HOOK_STOP_TIMEOUT_MS` 沒有任何使用處
- **其餘行號是審查者引用的，彙整者沒有逐一重讀。**
- **標成「假設」的是 harness 的行為**，從這個 repo 的程式碼看不到，必須另外驗證。

### 先講結論：三個部分都打不到問題的主因

**1. 「沒用的 capsule 一直出現在最前面」是讀取端的問題，不只是寫入端。**

- 同一段 capsule 文字再寫一次時，`ON CONFLICT` 會把 `updated_at` 刷新成現在（`store_v3.rs:72-79`）。
- bootstrap 只取最新的 3 則（`capture_capsules.rs:118`）。
- 所以 owner 最常打的短指令（"commit"、"merge"）每用一次就被推回最前面。
- session 結尾的 prompt 本來就幾乎都是收尾指令。就算過濾規則完美，留下來的「最新 3 則」也常是 "use option B" 這類離開上下文就看不懂的話。
- 光改寫入端的過濾，只能治標。

**2. 4 筆裡唯一不是 capsule 的那筆，是一張過時的 handoff card，三個部分都沒處理它。**

- bootstrap 注入 handoff card 時不看年齡，也不檢查新鮮度（`retrieve.rs:228-241`）。
- 每張 MCP handoff 其實都存了 `anchor_commit`（`mcp.rs:503`）。
- 有幾種便宜的處理方式，各有缺點，列在「Key Decisions」讓 owner 選。

**3. 歸屬錯誤漏出去的，比構想列出的多。**

- `sanitize_command` 會拿掉指令開頭的 `cd X &&`（`capture.rs:603-608`），而這正是唯一能看出指令在哪個 repo 執行的線索。
- 結果 `cd ~/session-memory && cargo test` 被記在 ai-dev-workflow 底下。
- 根據審查者的說法，跑過兩個 session 後，它可能被升格成 `repo_durable` 的 habit（`capture.rs:388-436`）。gotcha 也是用同樣方式挖出來的。
- habit 和 gotcha 會以 `[repo]` 行出現在 bootstrap（`retrieve.rs:259-287`），存活時間比 capsule 長很多。構想的歸屬清單沒有列它們。

### 第 1 部分：capsule 過濾

**目前程式碼的狀況**

- 所有 capsule 寫入都經過 `sanitize_capsule_with_count`，只有兩個呼叫點：transcript prompt（`capture_capsules.rs:88`）和 PreCompact（`capture.rs:113`）。過濾放在這裡，兩條路徑都會涵蓋到。
- 現有規則只會刪掉四種區塊：`session-memory-context`、`environment_context`、`system-reminder`、`instructions`（`capture_capsules.rs:14-41`）。內容檢查只有一條「少於 4 個字元就丟」（`capture_capsules.rs:53`）。
- Claude parser 只略過標了 `isSidechain`、`isMeta`、`isCompactSummary` 的行（`capture_parsers.rs:46-50`）。其他非空白的 user 文字一律當成 prompt（`capture_parsers.rs:89-96`、`126-139`）。
- agy 把每個 `USER_INPUT` 都當 prompt（`capture_parsers.rs:302-307`）。

**最弱的地方**

- **「拿掉標籤」其實是三種不同的動作，混在一起會出事。**
  - 要「拆外殼、留內容」的：`<USER_REQUEST>`、`<command-args>`。
  - 要「整塊刪掉」的：`<command-name>`、`<command-message>`。
  - 要「整則 prompt 丟掉」的：`<task-notification>`、"[Request interrupted by user"、compaction 指令。
  - 如果照抄現有的 regex（連同內容一起刪），agy 的每一則 prompt 都會變成空字串被丟掉，而通知類反而留下來。
- **用長度或字數判斷「不是內容」，會誤刪。**
  - "use option B"、"yes but not on main" 這種短句是有意義的。
  - 以空白切字對中文完全失效。「好的繼續」剛好 4 個字元，會通過。
  - 比較安全的是一小份正規化後比對的 stoplist（merge、do it、commit、push、ok、繼續、好⋯），而且要附上一份「必須保留／必須丟掉」的測試對照表。
- **compaction 指令的來源還沒確認。**
  - PreCompact 會故意把 Claude 的 `custom_instructions` 存成 capsule（`claude.rs:113-115`、`capture.rs:109-126`），這是一個可能的來源。
  - 另一個可能是 headless 的 `claude -p` 摘要程式，例如已經退役的 Hindsight，它會觸發自己的 hook，本身就是一個 session（假設）。
  - 如果是後者，應該依 session 略過，不是靠文字比對。下規則前要先查一筆實際記錄的 `source_session`。
- **舊垃圾不會自己消失。**
  - 寫入端過濾上線後，新的 capsule 變少，ring buffer（每 branch 8 則、總共 64 則，`config.rs:33-34`）就不再淘汰舊的。不活躍的 branch 會一直留著。
  - 解法是讀取時套用同一個判斷（例如取 8 則、過濾、留 3 則），或在 `gc` 加一個可重複執行的 `DELETE`。
- **標籤清單會隨 harness 改版失效，而且失效時不會有任何訊號。**
  - 目前過濾掉的 prompt 直接 `continue`（`capture_capsules.rs:88-90`），`DiagEvent` 沒有計數。
  - 需要 `capsules_filtered` 計數，加上依真實 transcript 行做的 fixture。
- **催寫的訊息本身可能被存成 capsule**（假設：Claude 可能把 block 的 `reason` 以 user 行寫進 transcript）。催寫文字要帶固定前綴，過濾規則要能丟掉它。
- **讀者看不出 capsule 是什麼。**
  - 一行 capsule 長這樣：`[capsule] [mem:N scope:branch age:… src:claude] commit`（`capture_capsules.rs:132-136`），沒有說明這是過去的 prompt 原文、而且已經處理過。
  - 假設：模型可能把 "commit" 或 "do it" 當成現在要執行的指令，即使區塊開頭寫了「僅供參考」。
  - 如果保留 capsule，前綴應該改成類似 `[past prompt, verbatim, already handled]` 的說法。

**capsule 到底值不值得留？** 這是 owner 直接問的問題，各鏡頭的答案收斂成：

- **不該和 handoff card 搶 bootstrap 的位置。**
  - `[git]` 行已經有最近 3 個 commit 標題和 dirty 路徑（審查者引用 `retrieve.rs:155-190`）。
  - handoff card 和 auto branch snapshot 已經涵蓋「做到哪裡」。
  - capsule 唯一有用的情況，是這個 branch 既沒有卡片也沒有 activity 行，而這幾乎就是純問答的 branch。
- **審查者建議改成只在缺少其他資訊時才顯示**：只有在沒有 active handoff card、也沒有 `[branch]`/`[activity]` 行時，才渲染 `[capsule]`。其他情況下 capsule 照樣寫入，仍可透過 `memory_search` 查到。
- zoom-out 鏡頭主張更激進：直接刪掉 `retrieve.rs:289-303` 那段呼叫，約 15 行。等 injection audit 證明搜尋確實有人用到 capsule，再考慮恢復。
- 另一個低成本方案：查詢加上 `AND seen_count=1`，重複出現的 prompt 自動不顯示，不分語言都有效。
- 這三種做法由 owner 拍板。

### 第 2 部分：Stop hook 催寫

這是三個部分裡風險最高、每行程式碼換到的價值最低的一塊。照目前的寫法無法安全上線，有下面幾個阻斷點。

**阻斷點 1：Stop 目前沒辦法回傳任何東西。**

- `render_stop_response(&self)` 不接參數，兩個 adapter 都寫死回傳 `{}`（`claude.rs:141-143`、`agy.rs:164-166`）。
- 根據審查者的說法，`CaptureSummary` 是 `Copy`（`capture.rs:64`），帶不了包含路徑字串的催寫決定。
- 要改 trait signature。這屬於 #5 adapter seam，應該只改一次。

**阻斷點 2：agy 能不能被 Stop hook 擋下、讓它繼續做，沒有任何證據。**

- 程式碼只顯示 agy 的 Stop 會觸發。
- agy 把 `stop_hook_active` 寫死成 `false`（`agy.rs:138`），payload 裡也沒有對應欄位，所以現有的迴圈防護（`cli.rs:306-308`）只保護 Claude。
- 一個可能的替代：Stop 時留下一個「待催寫」marker，由下一次 PreInvocation 透過 `injectSteps` 注入（`agy.rs:148-161`）。但 PreInvocation 目前被 marker 短路（`cli.rs:297-305`）。這仍是假設，使用者不再送下一輪時就會失效。
- 結論：先做 Claude 版，agy 等實際錄到一次 Stop 讓 agent 繼續的樣本再說。

**阻斷點 3：Claude 的迴圈防護只防得了同一輪，跨輪會一直催。**

- 假設：Claude Code 每輪結束都觸發 Stop；收到 `{"decision":"block","reason":…}` 時會讓模型繼續；下一次 Stop 會帶 `stop_hook_active:true`。
- 照構想的條件，每個有編輯的回合結束時都會滿足「有進展、沒有新卡片」，也就是每輪都多一次模型回合。
- 每次多出來的回合都要重讀整段 context（審查者估計長 session 是 5 萬到 15 萬 token 的 cache 讀取），再加上約 200-500 個輸出 token。
- 而 `stop_hook_active` 一成立，hook 就在做任何事之前直接返回（`cli.rs:306-308`），所以「寫了沒」無法在被催的那一輪檢查。
- 需要自己存狀態：
  - 每個 (session, workspace) 最多催一次，只有出現新的 commit 才重新啟動。
  - marker 要在輸出 block 之前寫好，寫失敗就不催。

**阻斷點 4：卡片大小的問題沒解決前，催寫會把 merge 推進錯誤路徑。#1 是硬性前置條件。**

- 先更正一處證據：goal 不是無限成長。
  - 不同的 goal 會用 "; " 串起來（`store_v3.rs:171`）。
  - 合併後超過 1200 字元（`config.rs:17`）時，整個 merge 會被拒絕，回傳 `HandoffTooLong`，什麼都沒存（審查者引用 `store_v3.rs:438-445`）。
- 會讓卡片變大的有兩個來源：
  - **goal 串接**：`memory_handoff` 規定一定要給 goal，只要模型換個說法描述 goal，就會再串一段。
  - **`completed` 的聯集**：只增不減（`store_v3.rs:176`）。每個有進展的 session 都會加項目，這部分和 goal 怎麼寫無關。
- 卡片頂到上限後，每次被催的 merge 都失敗，hook 看不到新卡片。memory-cooking skill 還會要模型停下來請 owner 刪減，等於 session 結尾變成要 owner 處理。
- 詞彙表定義了 drop list，但審查者指出 MCP schema 沒有這個參數，模型無法透過 merge 刪掉過時項目。
- **結論：**
  - #1 必須先處理 goal 規則（例如「非空的新 goal 取代舊 goal」，`merge_cards` 一行就能改），並且為 `completed` 設上限或提供刪除方式，催寫才能上線。
  - 催寫文字要求「goal 照抄」只是額外保險，能擋住 goal 串接，擋不住 `completed` 長大，不能取代 #1。
  - 另外，因為「每個 session、workspace 最多催一次」的 marker，`HandoffTooLong` 不會引發第二次催寫。

**阻斷點 5：「寫了沒」無法分辨是不是這個 session 寫的。**

- MCP 寫 handoff 時存的是 `source_session: None`（`mcp.rs:501-502`）。審查者指出 CLI 也一樣（`cli_ops.rs:290`）。
- 所以 `has_fresher_manual_handoff` 裡比對 session 的那個條件永遠不成立（`store_capture.rs:476`），只剩時間條件有用。
- 兩個可行做法：
  - **(a) 從 transcript 判斷**：transcript 本來就在解析，在 parser 加一個分支，偵測這個 session 自己的 `memory_handoff` tool_use，再比較它和最後一次編輯或 commit 的先後。這只看這個 session，不需要新的 I/O。工具名稱的格式（例如 `mcp__<server>__memory_handoff`）是假設，需要驗證。
  - **(b) 用時間判斷**：目標 workspace 的 active 卡片 `updated_at >= last_progress_at`，不管是誰寫的都算。
  - (a) 比較準。(b) 比較簡單，但同一 branch 上其他 session 寫的卡片也會讓檢查通過。

**阻斷點 6：卡片可能寫進錯的 store。**

- `memory_handoff` 決定 workspace 的順序是：`cwd` 參數 → MCP roots → MCP server 啟動時的資料夾（審查者引用 `mcp.rs:207-224`）。
- 在證據裡的那個 session，預設會寫進 ai-dev-workflow。
- 催寫文字必須明確帶上目標 workspace 的 `cwd` 和 branch，不然第 3 部分對 handoff 完全無效。
- 好處是這個參數已經存在，不用新寫程式碼。

**「進展」的定義需要收緊**

- auto branch snapshot 的觸發條件是「有編輯」或「有一個成功的 notable 指令」（`capture.rs:440`）。只跑測試的問答 session 也算，直接沿用會誤催。
- 編輯偵測的範圍比構想說的窄：
  - Claude 只認 `Edit`/`Write`/`MultiEdit`（`capture_parsers.rs:78`），而且不檢查結果是否失敗。
  - agy 只認 `edit_file`/`write_file`（`capture_parsers.rs:327`）。
  - 用 Bash 做的修改（`sed -i`、`>`）、`NotebookEdit`、subagent 的編輯都看不到。
- commit 偵測不能用處理過的指令：
  - `sanitize_command` 會丟掉含 `<<` 或超過 260 字元的指令（`capture.rs:599`）。假設：Claude Code 寫 commit message 常用 heredoc。
  - 根據審查者，`git -C X commit` 的基本指令會被解析成 `git <path>`（`capture.rs:645-647`）。
  - 必須在 sanitize 之前，從原始的 `RawCmdEvent.command` 加 `exit_code == 0` 判斷。
- 審查者指出 catch-up 可能吃掉別的 session 的進展：另一個 session 的 Stop 先讀掉了這段 transcript，這個 session 自己的 Stop 就看不到新行（`capture.rs:204-213`、`store_capture.rs:388-391`）。
  - 進展要在搶到 cursor 的同一個 transaction 裡，按 session 存下來。
  - 只有 session 自己的 Stop 決定要不要催，catch-up 永遠不催。

**催寫文字長什麼樣**

各鏡頭都要求用固定範本，由 hook 填入內容。理由：

- 結束後再被擋下，模型可能以為工作沒做完而重做。
- owner 要能看出這段訊息從哪裡來。

模型要能「照抄 goal」，hook 就必須從目標 store 讀出目前卡片的 goal 原文，填進範本。成本估算：固定文字約 60 token，加上 goal 原文（通常一兩行）；如果把整張卡片附上，會變成 300-400 token。範本大意如下：

> session-memory：這個 session 在 workspace `<main_root>` 的 branch `<branch>` 修改了 N 個檔案（例如 a、b），之後沒有存過 handoff card。不要重做或繼續任何工作。只呼叫一次 `memory_handoff`，mode="merge"，cwd="`<main_root>`"，goal="`<目前卡片的 goal 原文；沒有卡片時由 hook 留空，請寫一行>`"，completed 寫這次完成的事，next_steps 寫剩下的事。如果回報卡片太長，不要現在問使用者，用一行說明後結束。在出現新的 commit 之前，這則提醒不會再出現。

### 第 3 部分：依實際修改的 workspace 歸屬

**目前的架構**

- 每個 workspace 有自己的 `memory.db`（審查者引用 `store.rs:131-132`）。
- Stop 只開啟依啟動資料夾解析出來的那個 store（`cli.rs:389-392`）。
- **session cursor** 也存在那個 store 裡（審查者引用 `store_v3.rs:25`）。
- 啟動 workspace 以外的絕對路徑，會被 `normalize_workspace_file` 默默丟掉（`capture.rs:577-580`）。證據裡那個 session 的 snapshot 沒列到 session-memory 檔案，就是這個原因。

**最弱的地方**

- **兩件事共用同一個資料夾。**
  - 目前 `process_session` 的 `ws` 參數同時是「cursor 的主人」和「寫入目標」。
  - 拆開後，cursor 和 seeded 狀態留在啟動 store，一個 session 只有一個 cursor，絕不複製；記錄則依目標 workspace 分組寫入。
  - 如果直接換 store，會從 offset 0 重讀 transcript（最多 1 MiB），前半段會重複寫進第二個 workspace。
- **跨 store 的寫入不是原子的。**
  - 把啟動 store 的 cursor 放在最後 commit，目標 store 忙碌時最多只掉一批。
  - capsule 的寫入是冪等的（`store_v3.rs:72`），審查者指出 snapshot 也是（`store_capture.rs:66`），重跑沒有害處。
- **每多一個 workspace 都有成本，而 150 ms 根本沒有被強制執行。**
  - `HOOK_READ_TIMEOUT_MS=150` 和 `HOOK_STOP_TIMEOUT_MS=250` 只有定義，整個 repo 沒有任何地方使用（`config.rs:37-38`）。Stop 的常數其實是 250。
  - 實際的限制：
    - 每次 git spawn 20 ms（`config.rs:36`）。
    - SQLite 寫入的 busy timeout 是 150 ms（`config.rs:40`）。Write 模式開啟時最多重試 12 次，每次再 sleep 25 ms（`store.rs:608-617`），被鎖住時最壞約 2.1 秒。
    - harness 的 timeout 是 5 秒（審查者引用 `config.rs:482-501`）。
  - 每多一個目標 workspace：約 2 次 git spawn，加上一次 store 開啟。如果有 3 個被鎖住的 store，就會超過 5 秒被 harness 殺掉。被殺掉不等於 exit 0，也不會印出催寫。
- **歸屬目標要自己過安全檢查。**
  - exempt 檢查只跑在啟動資料夾（`cli.rs:313`）。forbidden root 是對啟動 workspace 提早返回（`capture.rs:192-194`）。
  - forbidden root 的檢查已經有三個具名函式（`capture.rs:731`、`cli.rs:464`、`mcp.rs:313`），外加 `cli_ops.rs:262` 的 inline 寫法。歸屬要呼叫其中一份，不要再寫一份。
  - 根據審查者，git 失敗或逾時時，`resolve_workspace` 會退回用路徑雜湊建立非 git workspace（`git.rs:293-306`）。路徑是檔案、已刪除的資料夾，或 WSL2 上 20 ms 逾時，都會產生垃圾 workspace 和新的 `memory.db`。
  - 歸屬只接受 `is_git == true` 的目標，而且從存在的上層資料夾解析，否則退回啟動 workspace。
- **commit 很難從指令判斷是在哪個 workspace。**
  - 構想說「修改或 commit 的 workspace」，但 commit 指令本身通常不帶路徑：開頭的 `cd X &&` 會被 sanitize 拿掉，而且假設 Claude 的 Bash 工具會沿用上一個呼叫的 cwd，`cd` 和 `git commit` 可能分在兩次呼叫。
  - 建議規則：commit 歸給同一批裡唯一被編輯的外部 workspace；沒有或有多個時，歸給啟動 workspace。從原始指令看得到 `git -C <dir>` 或 `cd <dir> && … git commit` 時，以那個資料夾為準。
  - 這是有明確上限的啟發式做法，不是精確歸屬。另一個做法列在 Alternatives。
- **prompt 和編輯對不起來。**
  - capsule 有 `turn_seq`，但 `edited_files` 沒有（`capture_parsers.rs:8-16`、`78-83`）。
  - 要做到「這一輪的 prompt 跟著這一輪的編輯走」，parser 要改成讓編輯也帶 `turn_seq`。這和 #5 有關。
  - 在那之前，退而求其次的規則：這一批 transcript 恰好只動到一個外部 workspace 時，這批的 capsule 跟過去；否則留在啟動 workspace。
- **改 `resolve_workspace` 會影響所有人。**
  - 審查者列出 5 個呼叫點（`cli.rs:330`、`374`、`389`、`mcp.rs:338`、`cli_ops.rs:22`），workspace id 是 git common dir 的雜湊。
  - 正確做法是不動它，在 `git.rs` 加一個只用檔案系統、往上找 `.git` 的 helper，每個不同的 root 只呼叫一次 `resolve_workspace`。
- **從 `$HOME` 啟動的 session 目前完全不擷取**（`capture.rs:192`）。歸屬會改變這一點，cursor 放哪裡要先決定。

### 和既有 issue #1–#5 的分界

| 部分 | 對應 issue | 分界 |
| --- | --- | --- |
| 第 1 部分：「這不是 prompt」（外層標籤、中斷訊息、通知、compaction 指令） | #2 寫入准入 | 本構想只負責「不是 prompt」的判斷，放在 `sanitize_capsule_with_count`。「不值得存」（stoplist）寫成一個具名檢查，放在現有長度檢查旁，由 #2 整個接手。 |
| 第 1 部分：capsule 顯示條件、排序與標示 | #3 token 預算與 capsule 雜訊 | 「何時顯示 capsule、取幾則、怎麼標示」歸 #3。內容過濾只在寫入端做一次，#3 不再做第二套。本構想的 capsule 工作建議併進 #3，不另開。 |
| 過時的 handoff card | #1 或 #3 | 標記或略過的規則在 render，由 #1 或 #3 承接。三個部分都沒處理這件事。 |
| 第 2 部分：goal 規則、`completed` 上限、drop list | #1 handoff 模組 | 本構想不修卡片大小，但 #1 定案前催寫不上線。 |
| 第 2 部分：Stop 回應 signature、agy 能力 | #5 adapter seam | trait 只改一次，催寫文字一次寫好、不分 harness，adapter 只負責包成自己的回應格式。 |
| 第 3 部分：跨 store 寫入、cursor 放哪裡 | #4 依概念拆 store | 歸屬只改「開哪個資料庫」，不改 store 內的 key，和 #4 相容。cursor 是否搬到全域表由 #4 決定。 |
| 第 3 部分：編輯帶 `turn_seq` | #5 | parser 輸出的形狀屬於 adapter seam。 |

### 詞彙與文件

- **新詞彙**，加進 `GLOSSARY.md`：
  - **Handoff nudge**（催寫）：一次性的 Stop hook 回應，要求模型寫 handoff card，不存成 **memory**。
  - **Launch workspace**（啟動 workspace）：從 hook 的 cwd 解析出來的 workspace。
  - **Touched workspace**（目標 workspace）：這批 transcript 實際編輯或 commit 的 workspace。
- **審查者指出現有詞條和程式碼不符**，要更正：
  - **Capsule**：詞彙表寫「短摘要」，程式碼存的是 prompt 原文，截到 160 字元（`config.rs:32`）。
  - **Catch-up**：詞彙表寫「session 結束時」，程式碼是每次 Stop 都跑（`capture.rs:204`）。
- 構想裡的「repo」在指記憶範圍時，照詞彙表應寫成「workspace」；「純問答 session」應定義為「沒有真正進展的 session」。

### 結構與觀測

- **檔案大小**：`mcp.rs` 正好 799 行（彙整者已確認），任何修改都會超過 800 行的軟上限；審查者指出 `capture.rs` 是 736 行。
  - 歸屬路由放進新的 `capture` 子模組，比照 `capture_parsers.rs` 的做法。
  - path 對 repo 的 helper 放在 `git.rs`。
  - `cli.rs` 只負責把催寫交給 adapter。
  - 避免動 `mcp.rs`，必要時先拆檔。
- **觀測**：Stop 的 `DiagEvent` 要加上這些欄位，全部用 `#[serde(default)]`，舊的 `doctor` 才讀得了：
  - `capsules_filtered`
  - `nudge`，值為 `fired`/`suppressed_marker`/`suppressed_target`/`satisfied`/`ignored`
  - `attributed`（目標 workspace id 和筆數）
  - 另外，`stop_hook_active` 短路目前什麼都不記，要補一筆 `post_nudge_stop`。
  - `ctx.ws_id` 目前固定是啟動 workspace（`cli.rs:390`）。歸屬上線後要另外記錄實際寫入的 workspace。
- **Schema**：根據審查者，`kind`、`origin`、`injections.trigger` 都是 CHECK enum，新增值需要重建整張表。
  - 催寫狀態改用 `session_cursors` 上的 nullable 欄位：`last_progress_at`、`last_progress_root`、`last_nudged_at`，用 `ALTER TABLE ADD COLUMN` 升到 v4。
  - 也可以先用 0o600 marker 檔，比照 `agy.rs:71-87`，不改 schema。
- **遷移**：已經被歸錯的記錄無法搬家，因為當初沒存檔案資訊，外部路徑也早就被丟掉了。讓它們自然淘汰，不回填。

### 理想最終結果

bootstrap 只放四樣東西：

- 一行 `[git]`：branch、dirty 路徑、最近 3 個 commit 標題。
- 一張 handoff card：由做完事的那個模型在有進展時寫成，歸在它實際修改的 workspace；如果之後過時，會被標記或略過。
- 最多 5 則 `[repo]` habit 和 gotcha。
- 只有在沒有卡片也沒有 activity 的 branch，才出現 capsule。

全程不跑額外模型，也不放原始的使用者 prompt。hook 的工作只有一次時間比對和一個 JSON 回應。

## Goals vs. Non-Goals

* **In-Scope Goals:**
  - 在 `sanitize_capsule_with_count` 裡，把外層標籤分成三種動作（拆殼留內容、整塊刪除、整則丟棄），加上一個具名的「低資訊 prompt」檢查（stoplist，要能處理中文）。讀取端套用同一個判斷，或在 `gc` 做一次冪等清理。
  - 決定 capsule 在 bootstrap 的去留（條件式顯示、`seen_count=1`、或移除，三選一）。保留的話，換成清楚的「過去 prompt」標示。
  - 決定過時 handoff card 的處理規則（見 Key Decisions）。
  - Claude 版的 Stop 催寫：
    - 條件是本 session 有真正的進展（成功的編輯工具呼叫，或 exit 0 的 `git commit`，從原始指令判斷）、之後沒有新卡片、而且還沒催過。
    - 每個 (session, workspace) 最多催一次，新的 commit 才重新啟動。
    - 用固定範本，帶上目標 `cwd`、branch 和目前 goal 原文。
    - 以 #1 處理完卡片大小為前置條件。
  - 依編輯路徑歸屬：
    - cursor 留在啟動 store，記錄依目標 workspace 分組寫入。
    - commit 依前面的啟發式規則歸屬。
    - 每次 Stop 最多一個外部 workspace。
    - 只接受 git workspace，每個目標都要通過 exempt、forbidden root、detached 檢查。
  - 在 diag 記錄過濾數、催寫結果、歸屬目標，每個部分先以 shadow 模式（只記 `would_*`）上線。
  - 更新 `GLOSSARY.md`：三個新詞，修正 Capsule 和 Catch-up。
  - 時間預算已定為 300 ms（owner）。用已經傳進 `try_run_hook` 的 `started` 做單一 deadline，超過就略過新的步驟。

* **Out-of-Scope Non-Goals:**
  - 任何額外模型：Ollama、付費 API、本機摘要模型。
  - Codex 的任何新行為。
  - 修改 `resolve_workspace` 本身，或改變 Start 時 bootstrap 依啟動資料夾的方式。
  - 把已經歸錯的舊記錄搬到正確的 workspace。
  - 在本構想裡修 handoff merge 的 goal 規則、`completed` 上限或 drop list（屬 #1），以及拆 store、搬 cursor（屬 #4）。
  - 把催寫存成一種 **memory**。它是一次性的 hook 回應，不是記錄。
  - 新增 PostToolUse hook，或在讀取時掃描所有 workspace 的 store。
  - 在 agy 實際驗證過以前，就對 agy 輸出催寫。

## Alternatives Weighed

以下標明是誰否決或建議的。「作者」指 owner 在任務中設定的限制；「審查者」是指出該鏡頭的建議，尚未經 owner 確認。

- **用 Ollama 或其他本機模型做 session 摘要**：作者否決，因為不是每台機器都有 Ollama。
- **用付費 API 做摘要**：作者否決，任務限制明定不使用付費 API。
- **提高最短長度或字數門檻**：審查者建議否決（zoom-out、comprehension、codebase-details）。"ok go ahead and merge it" 照樣通過，以空白切字對中文失效，"use option B" 反而被誤刪。
- **照抄現有 regex，把新標籤連內容一起刪掉**：審查者建議否決（多個鏡頭一致）。`<USER_REQUEST>` 和 `<command-args>` 裡就是使用者的話，這樣做會刪掉所有 agy prompt。
- **把 harness 專屬的標籤表搬進各 adapter**：審查者建議否決（structural）。adapter trait 只處理 hook 的輸入輸出，共用一張標籤表就夠了，別的 harness 的標籤被貼進來也不會造成問題。
- **把 prompt 和前一則模型提問配對存成 capsule**：審查者建議否決（inventive-catalyst）。需要新的 parser 狀態，字數會撞上 160 字元上限，模型文字也要過 redaction，成本大於好處。
- **用 Stop payload 的 `last_assistant_message` 取代 user prompt capsule**：未定（inventive-catalyst 提出）。資料已經算好、免費，但只有 Claude 有，內容常常是提問或長報告而不是摘要。留作後續實驗。
- **直接刪掉 capsule（不注入，之後也可能不寫入）**：zoom-out 和 design 建議採用，其他鏡頭傾向條件式顯示。交由 owner 拍板。
- **每次 Stop 都催寫**：審查者建議否決（design、zoom-out、implementation-readiness）。每個編輯回合都多一次模型回合，token 成本和干擾都太高。
- **只靠卡片過時處理、不做催寫**：zoom-out 認為應先做這一步，再看是否還需要催寫。它只能處理「舊」，不能讓卡片「變新」，所以列為先行步驟，不是取代。
- **過時卡片的三種判斷法**（審查者各自提出，交由 owner 選）：
  - `anchor_commit != head_sha` 時加標記（inventive-catalyst）：不需要額外的 git 呼叫。缺點是同一件工作先寫卡片、後 commit，下次啟動就會被標成過時；pull 或 checkout 也會觸發。
  - 超過 N 天就不注入（zoom-out）：最簡單，但和實際是否過時無關。
  - 沿用 `branch_activity_slot` 的邏輯（zoom-out、design）：auto branch snapshot 比卡片新、而且來自其他 session 時，就略過或標記卡片。這只看 session 活動，不看 HEAD。
- **在 commit 時用 PostToolUse hook 觸發**：審查者建議否決（inventive-catalyst）。每次 Bash 都要多 spawn 一個 process，而且只編輯不 commit 的 session 會漏掉。
- **讀取 `.git/logs/HEAD` 判斷 commit 落在哪個 workspace**：design 鏡頭提出。對每個候選 workspace 讀 reflog 尾端，和 session 開始時間比較，用標準函式庫讀檔，不 spawn process，能補上「commit 指令看不出路徑」的缺口。缺點是 pull、rebase、其他 session 的 commit 也會出現在 reflog。列為啟發式規則不夠用時的備案。
- **讀取時才做歸屬（lazy attribution）**：審查者建議否決（inventive-catalyst）。store 是每個 workspace 各一份，B 的 bootstrap 要掃所有 store 才找得到放在 A 的記錄。
- **修改 `resolve_workspace` 讓它依檔案路徑解析**：審查者建議否決（structural）。有 5 個呼叫點，換算法會把同一個 repo 拆成兩個資料庫。
- **依檔案逐一拆分歸屬**：審查者建議否決（zoom-out）。prompt 和編輯目前沒有對應關係，「每批最多一個外部 workspace」的規則就能涵蓋證據裡的情境。
- **最小版歸屬：這批編輯全部在啟動 workspace 以外時，就不寫 capsule、snapshot、habit**：zoom-out 提出，約 10 行，可以先止血；不夠時再做真正的路由。保留為候選。
- **在 MCP handoff 記錄 session id**：審查者建議暫緩（structural、implementation-readiness）。要改 `mcp.rs`，會超過 800 行，而 transcript 偵測或時間比對已經夠用。
- **在 `injections.trigger` 新增 `nudge` 值**：審查者建議否決（implementation-readiness）。CHECK enum 需要重建表，改記在 diag。

## Key Decisions & Staging for Next Steps

**Owner 已決定（2026-12-20）**

1. **capsule 在 bootstrap 裡條件式顯示**：沒有 handoff card，或 handoff card 比 capsule 舊時，才帶 capsule；平常只靠 handoff card。
2. **過時的 handoff card 用 commit 比對，照帶但加標註**：卡片寫下後，branch 上若又有新 commit，就註明「卡片之後又有 N 個 commit」，請 AI 自己去對照 git。不會略過，也就不會丟掉還沒做的事。
3. **habit 和 gotcha 先不跟著歸屬走**：但指令裡的 `cd X &&` 若指向啟動 workspace 以外的 repo，這類指令就不升格成 habit 或 gotcha。
4. **催寫頻率**：每個 (session, workspace) 只催一次；寫過之後又有新 commit，才再催一次。只改檔、沒有 commit，不會重催。
5. **hook 的時間預算放寬到 300 ms**，原本是 150 ms。
6. **催寫內容是「照抄 goal 做 merge」**：一段約 60 token 的固定提醒，加上 goal 原文。不附整張卡片，也不用 replace。

7. **#1 的 goal 規則**：merge 時 goal 不同，新的 goal 取代舊的；舊目標做完了就寫進 completed。這是催寫上線的前置條件。

**第 0 步：先驗證假設**（不寫程式，只收集樣本）

- Claude Code 的 Stop 是否接受 `{"decision":"block","reason":…}`，重新進入時是否帶 `stop_hook_active:true`。
- agy 的 Stop 能不能讓 agent 繼續，輸出格式是什麼。
- 從真實 transcript 取出各種標籤的原文：`<task-notification>`、slash command 的三個標籤、`<USER_REQUEST>`。
- compaction 指令那筆 capsule 的 `source_session` 是 PreCompact 還是 headless session。
- Claude Code 是否常用 heredoc 寫 commit message，Bash 工具是否沿用前一個呼叫的 cwd。
- Claude transcript 每一行是否都帶 `cwd`。

**第 1 步：capsule 過濾與顯示**（併入 #3，具名檢查交給 #2）

- 在 `sanitize_capsule_with_count` 實作三種動作和 stoplist，附 fixture 對照表。
- 讀取端套用同一個判斷，或在 `gc` 做冪等清理。
- 依 owner 決定改顯示條件和標示，在 diag 加 `capsules_filtered`。
- 不改 schema，可以單獨回滾。
- 同時更新 `GLOSSARY.md`。

**第 2 步：過時卡片處理**（#1 或 #3）

- 比對卡片的 `anchor_commit` 和目前的 HEAD，在 render 時加上「卡片之後又有 N 個 commit」的標註，不略過。約 5 行。

**第 3 步：#1 的卡片大小規則**（催寫的硬性前置條件）

- 「非空的新 goal 取代舊 goal」（owner 已決定）。
- `completed` 設上限，或在 MCP schema 補上 drop list。

**第 4 步：歸屬**

- 先以 shadow 模式記錄 `would_attribute`。
- 再上線：
  - 用 `git.rs` 新 helper 往上找 `.git`。
  - 只接受 git workspace。
  - 每個目標都要通過 exempt、forbidden 和 detached 檢查。
  - 次要 store 開啟時不做 busy 重試，也不跑維護。
  - cursor 留在啟動 store，最後才 commit。
  - 每次 Stop 最多一個外部 workspace。
  - commit 依啟發式規則歸屬。
- 進展欄位寫在 cursor 的 transaction 裡。
- 程式碼放在新的 `capture` 子模組。

**第 5 步：Claude 催寫**

- 先以 shadow 模式記 `would_nudge`，再上線。
- 和 #5 一起把 `render_stop_response` 改成接收一個可選的催寫內容。
- marker 先寫好，再輸出 block。
- 用固定範本，帶 `cwd`、branch 和 goal 原文。
- 用 transcript 偵測或時間比對確認寫了沒。
- 加上環境變數或 config 開關（`#[serde(default)]`）。

**第 6 步：agy 催寫**

- 等第 0 步驗證過 agy 的 Stop 能力再做。
- 在那之前，agy 的 Stop 維持回傳 `{}`。
- 如果 agy 不能被擋下，再評估透過下一次 PreInvocation 的 `injectSteps` 延後送出。
