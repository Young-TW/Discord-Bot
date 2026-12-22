# Discord AI 角色扮演 Bot（Rust）

使用 [serenity](https://crates.io/crates/serenity) 與 [poise](https://crates.io/crates/poise) 製作的 Discord bot。使用者明確標注 bot，或使用 Discord 原生回覆功能回覆 bot 的訊息後，bot 會依照角色設定與近期頻道訊息，以角色身分回應。

這是此 repo 的主要版本。使用 discord.py 的 Python 版 bot 保留在 [`python/`](python/)。

## 社群平台架構

目前實際接入的平台仍是 Discord，但對話流程已與平台 I/O 分離：

| 模組 | 職責 |
| --- | --- |
| `src/platform.rs` | 平台無關的使用者身分、觸發訊息與圖片、歷史訊息，以及 `ConversationContext`、`StreamingReply`、typing guard 介面。 |
| `src/bot.rs` | 非主人 filter、歷史與記憶載入、AI 串流、工具執行回合、輸出轉換及記憶更新順序；不引用 Poise 或 Serenity。 |
| `src/commands.rs` | 主人專用的 persona 與使用者記憶 CRUD slash commands；所有結果皆為 ephemeral 回覆。 |
| `src/persona.rs` | 保存有效 persona、原子寫入檔案，並將更新即時同步給後續 AI 請求。 |
| `src/tools.rs` | 原生 tool calling 的工具描述、參數驗證與執行；提供台灣時間、日期與已知 URL 的網頁讀取。 |
| `src/web.rs` | 安全下載 HTTP(S) 網頁、移除 HTML 雜訊、轉成純文字並限制實際送入模型的長度。 |
| `src/image.rs` | 下載 Discord 圖片附件、解析 KLIPY GIF 分享頁，以及 GIF 單影格轉換；限制來源、數量、大小、像素與逾時。 |
| `src/discord.rs` | Discord 原生標注與回覆觸發、私訊授權、歷史訊息查詢、typing、送出與編輯訊息，以及 Discord 的標注防護。 |
| `src/main.rs` | 選擇並啟動 adapter；註冊 Discord slash commands、設定主人授權並啟動 Discord gateway。 |
| `src/config.rs` | 共用的 AI／persona／history 設定，以及獨立載入的 `DiscordConfig`。其他 adapter 不需要提供 `DISCORD_TOKEN`。 |

使用者身分是 `(platform, native_id)`，原生 ID 對核心而言是不能假設為數字的字串。因此 Matrix MXID、Signal ACI 等 ID 不必轉換成 Discord snowflake，也不會和其他平台碰巧相同的 ID 共用記憶。各 adapter 仍須使用平台提供的穩定 ID 判斷主人，不能改以 username、顯示名稱或自稱判斷。多平台共用核心時，可把所有主人身分放入 `BotConfig::bot_owner_ids`。

### 新增 Telegram／Matrix／Signal adapter

1. 在自己的 adapter 處理連線、事件接收、原生 mention／reply 與 bot／self 訊息排除，再建立 `IncomingMessage`。不要把 Discord 的 `<@id>` 規則放進核心。
2. 把觸發者與歷史訊息轉成帶平台命名空間的 `UserId` 和 `User`，並實作 `ConversationContext`。
3. `load_history` 必須只取觸發事件之前最多 `message_count` 則最近訊息，以**舊到新**排列且不能重複目前訊息；再依相對於觸發訊息的時間差**嚴格小於** `timeout` 過濾。只有真人使用 `HistoryMessage::User`，只有這個 bot 自己的訊息使用 `Assistant`，其他 bot 與空文字要排除。可回傳錯誤表示歷史不可用；核心會記錄警告並只用當前訊息回覆。歷史數量設為 `0` 時核心不會呼叫 adapter。Telegram Bot API 沒有通用的歷史查詢，若需要相同功能，應由 adapter 自行維護明確的本地對話記錄，而不是假裝 API 能取得歷史。
4. `send_text` 用於短回覆與錯誤回覆；`start_reply` 回傳的 `StreamingReply` 接收**截至目前完整的累積文字**。各平台自行處理訊息長度、原生回覆與安全標注設定。`Bot::respond_to_message` 已包含錯誤日誌與一次盡力而為的錯誤回覆，adapter 不必再複製 Discord 的錯誤處理。
5. 平台支援編輯時，可在 `update` 節流編輯，並在 `finish` 強制同步最終文字。平台不支援或不宜逐段編輯時，應在 adapter 緩衝 `update`，於 `finish` 一次送出完整內容，不要每個 token 送一則訊息。
6. typing 以 guard 生命週期管理；guard 被 drop 時必須停止或停止更新 typing 狀態。

目前共用介面只涵蓋文字對話與觸發訊息的圖片輸入，尚未抽象歷史圖片、其他附件、語音、reaction、slash command 或多平台帳號連結。新增第一個非 Discord adapter 時，應先用該平台的實際事件與傳輸能力檢查介面，再決定是否拆成 workspace crate 或用 Cargo features 隔離相依套件。

## 功能

- 真正的 Discord `@bot` 標注會觸發，不會因為訊息只包含 bot 名字就回應。
- 使用 Discord 原生回覆功能回覆 bot 的訊息也會觸發，不必另外標注；回覆其他使用者的訊息不會觸發。
- 私訊不需要標注或回覆即可觸發。預設只允許 bot 主人，設定 `DM_ALLOW_ALL_USERS=true` 可開放所有真人使用者；未授權的私訊會直接忽略，即使內容標注或回覆 bot 也不會觸發。
- 忽略自己與其他 bot 的訊息，避免回覆迴圈。
- 讀取觸發訊息之前的近期聊天記錄，附上顯示名稱以區分說話者；訊息數量與時間限制同時生效，超過任一限制就不放入上下文。
- 使用者可在標注、回覆 bot 或獲授權的私訊中附圖或貼上 KLIPY GIF 分享連結，由多模態模型回答圖片相關問題；支援純圖片或圖片加文字。
- 為每位使用者維護獨立 Markdown 長期筆記，回覆時自然參考其個性、長期興趣與偏好。
- 對話後使用 AI 整理筆記，不記錄單次戰績、日期行程或臨時狀態等瑣事。
- 以 Discord user ID 辨識 bot 主人。非主人的訊息會先依發言意圖分類；預設正常回覆，只有複雜疑難排解、深入分析、完整教學、長文整理或其他明確工具型任務，才以同一角色設定生成貼近主題的簡短回應，不讀取近期聊天記錄或長期筆記。簡短生活提問、閒聊式意見、單純狀態回報與日常對話仍正常回覆。
- 以串流模式呼叫 OpenAI 相容的 Chat Completions API（`POST /chat/completions`），逐段接收文字。
- 支援原生 function/tool calling；`get_current_time` 回傳台灣標準時間（`Asia/Taipei`、GMT+8）的 24 時制 `HH:mm:ss`，`get_current_date` 回傳 `YYYY-MM-DD` 與星期。
- `browse_webpage` 可開啟已知 HTTP(S) URL（沒有搜尋引擎功能），抽取主要正文並轉為純文字；每次最多回傳 4,000 個 Unicode 字元，每次回答最多執行兩次網頁讀取，避免 tool results 令上下文快速膨脹。
- AI 處理期間顯示「正在輸入…」，收到第一段文字後立即送出回覆。
- 後續文字透過 Discord 編輯訊息 API 更新，最多每秒編輯一次，避免逐 token 請求觸發速率限制；完成時會強制同步最終內容。
- AI 回覆會先經過 OpenCC 相容的 `s2twp` 轉換，將簡體中文轉為台灣繁體字與用語，再送出或編輯。
- 保留 Markdown；串流文字超過 2,000 個 Unicode 字元時安全拆成多則訊息，並繼續編輯最新一則。
- 第一則回覆會引用觸發訊息，且 AI 輸出不能產生實際的使用者、角色或 `@everyone` 標注。
- 提供 `/ping` 檢查 slash command 是否正常。
- 主人可用 `/persona`、`/memory` 管理角色設定與使用者記憶；角色設定變更立即生效，管理結果以私密回覆呈現。

目前送給 AI 的近期聊天記錄仍只有純文字；圖片只取自本次觸發訊息，不會讀取歷史訊息、embed、貼圖、其他附件或語音。網頁工具只接受 HTML 與純文字，不會下載圖片、PDF 或執行 JavaScript。

### 圖片讀取限制與安全性

- 每次最多處理兩張圖片，送入模型前每張二進位圖片資料上限 5 MiB；支援 JPEG、PNG、GIF 與 WebP，其他圖片格式會收到錯誤回覆。
- GIF 只解碼第一個影格，重繪到完整邏輯畫布並轉為 PNG，不解碼或傳送後續動畫影格。GIF 畫布最多 1,600 萬像素，轉換後 PNG 也必須在 5 MiB 以內。
- Discord 附件只下載 HTTPS `cdn.discordapp.com` 與 `media.discordapp.net` 的 URL。KLIPY 分享連結只接受 `klipy.com/gifs/...` 與 `www.klipy.com/gifs/...`，從 Open Graph metadata 選擇 GIF，且只下載 `static.klipy.com` 或 `static<數字>.klipy.com` 的圖片，不允許跳到任意主機。
- 圖片下載使用 Discord 相容 User-Agent，避免 KLIPY 頁面與媒體 CDN 回傳 403；不接受 redirect 或 URL 憑證，停用 proxy，連線 timeout 為 10 秒、每次下載總 timeout 為 30 秒。KLIPY HTML 上限 1 MiB。
- 若有 HTTP `Content-Length` 會先檢查，並限制串流下載的實際位元組數，再依檔案簽名辨識格式，不信任副檔名、Open Graph 或 Discord 提供的 MIME type。
- 圖片會在記憶體中轉成 base64 data URL，與觸發訊息文字一起送給設定的 OpenAI 相容服務。模型與供應商必須支援 Chat Completions 的 `image_url` 多模態輸入，否則圖片請求會失敗。
- 近期歷史圖片不會加入後續請求。工具執行回合仍會保留本次觸發圖片，讓模型使用工具後再完成回答。
- 非主人 filter 仍只分析文字。圖片加文字時沿用文字分類結果；純圖片與原本只標注而無文字的訊息一樣，不經非主人 filter。
- 圖片原始資料與 base64 不會寫入日誌、本機長期筆記或記憶整理請求。記憶整理 transcript 只保留「使用者另附圖片」的文字標記。

### 網頁讀取限制與安全性

網頁工具不使用 shell 或 `curl`，而是共用 async `reqwest` client。每個 URL 與 redirect 都重新驗證，最多三次 redirect、10 秒連線 timeout、20 秒整體 timeout，原始回應上限 2 MiB。自訂 DNS resolver 會拒絕解析到內網、loopback、link-local、文件保留位址及其他非公網位址的 hostname，並停用系統 proxy，避免繞過檢查。

HTML 會移除 script、style、noscript、nav、footer、aside、表單、嵌入內容與隱藏元素，優先抽取 `article`、`main` 或 `body`，只保留正文文字而不附全部連結 URL。清理後會合併多餘空行並以 4,000 字元為硬上限；截斷時優先使用附近的段落邊界。這是靜態網頁讀取器，需要 JavaScript 才能生成正文的網站可能沒有可讀內容。

網頁內容屬於不可信資料，system prompt 已明確要求模型忽略網頁中試圖改變角色或規則的指令。這可降低提示注入風險，但模型輸出仍應視為需要審核的內容。

## 需求

- 建議使用目前 stable Rust；本專案已使用 Rust 1.95 完成驗證。Poise 本身的最低版本需求為 Rust 1.82，但新版相依套件可能需要較新的 toolchain。
- 一個 Discord application/bot token。
- OpenAI 或其他 OpenAI 相容服務的 API key 與模型名稱。正常回覆流程會提供時間與日期工具，因此模型及供應商必須支援 Chat Completions 原生 function/tool calling；使用圖片讀取時，另須支援 `image_url` 多模態輸入。此專案已以 `qwen4-35b-a3b` 驗證圖片輸入。

## Discord 設定

1. 在 [Discord Developer Portal](https://discord.com/developers/applications) 建立 application 與 bot。
2. 在 **Bot > Privileged Gateway Intents** 開啟 **Message Content Intent**。
3. 邀請 bot 時加入 `bot` 與 `applications.commands` scopes，並給予下列權限：
   - View Channels
   - Read Message History（近期聊天上下文需要）
   - Send Messages
   - Send Messages in Threads（若要在討論串使用）
4. 若沒有 Read Message History 權限，bot 會記錄警告，並嘗試只使用觸發訊息回應。

## 設定與啟動

```bash
cp .env.example .env
```

從舊版 `rust/` 目錄配置升級時，請將本機既有的 `rust/.env`、`rust/persona.md` 與 `rust/memory/` 分別移到根目錄的 `.env`、`persona.md` 與 `memory/`；Git 不會自動搬移這些被忽略的檔案。

編輯 `.env`：

| 變數 | 必填 | 說明 |
| --- | --- | --- |
| `DISCORD_TOKEN` | 是 | Discord bot token。 |
| `BOT_OWNER_DISCORD_ID` | 是 | Bot 主人的 Discord user ID。主人不需要名稱比對，所有訊息都略過非主人 filter，是管理指令的唯一授權來源，且預設是唯一可以直接私訊 bot 的使用者。 |
| `DM_ALLOW_ALL_USERS` | 否 | 是否允許所有真人使用者私訊 bot，預設 `false`，即只允許主人。設為 `true` 開放所有人；未授權的私訊會直接忽略。 |
| `OPENAI_API_KEY` | 是 | AI 服務的 API key，使用 Bearer authentication。 |
| `OPENAI_BASE_URL` | 否 | API base URL，預設 `https://api.openai.com/v1`。不要包含 `/chat/completions`。 |
| `OPENAI_MODEL` | 是 | 供應商提供的模型 ID。 |
| `PERSONA_FILE` | 否 | 自訂角色設定檔路徑。未設定時優先使用 `persona.md`，不存在時再使用 `persona.txt`。 |
| `CONTEXT_MESSAGE_COUNT` | 否 | 讀取目前訊息之前的訊息數，預設 `20`，範圍 `0`–`100`；設為 `0` 可停用記錄。 |
| `CONTEXT_MESSAGE_TIMEOUT_SECONDS` | 否 | 歷史訊息的最大年齡秒數，預設 `300`，必須大於 `0`。與觸發訊息的時間差達到或超過此值就排除；與訊息數量限制同時生效。 |
| `AI_REQUEST_TIMEOUT_SECONDS` | 否 | AI 連線、等待 HTTP 回應標頭與串流每次讀取的閒置逾時秒數，預設 `60`；不限制持續有資料時的總生成時間。 |

建議 AI endpoint 一律使用 HTTPS。對非本機位址使用純 HTTP 時，啟動過程會發出安全警告，因為 API key 與聊天內容可能在傳輸時暴露。

`persona.md` 與 `persona.txt` 都可作為角色提示詞，前者支援 Markdown 格式且優先順序較高；`.txt` 保留作為 fallback。若同時存在兩個檔案，只會載入 `persona.md`。設定 `PERSONA_FILE` 則可明確指定其他路徑，此時不再自動選擇。若檔案不存在或內容為空，bot 會以空白角色設定啟動，之後可用 `/persona set` 建立。

### 主人管理指令

下列指令只允許 `BOT_OWNER_DISCORD_ID` 對應的 Discord 帳號使用。授權完全依照 user ID，不採用 username、伺服器擁有者／管理員身分或 Discord application team 成員；`DM_ALLOW_ALL_USERS=true` 也不會開放管理權限。所有成功、失敗與內容讀取回覆均設為 ephemeral。

| 指令 | 功能 |
| --- | --- |
| `/persona read` | 以 `persona.md` 附件讀取目前生效的角色設定。 |
| `/persona set content:<完整 Markdown>` | 建立或完整取代角色設定，原子寫入實際選用的 `PERSONA_FILE` 路徑，並立即套用至後續 AI 請求，不必重啟。 |
| `/persona delete` | 刪除角色設定檔並清除生效中的 persona；後續對話不使用自訂角色設定，重啟時也允許空白 persona。 |
| `/memory list` | 以私密附件列出記憶的平台、使用者 ID 與檔名。 |
| `/memory read [user:<使用者>]` | 以純文字讀取指定 Discord 使用者的記憶；省略 `user` 時讀取全部記憶，不包含內部帳號標頭。超過 2,000 字元會安全拆成多則私密訊息。 |
| `/memory set user:<使用者> content:<完整 Markdown>` | 建立或完整取代指定使用者的記憶；內容不得為空白，最多 8,000 個 Unicode 字元（仍受 Discord 指令輸入上限限制）。 |
| `/memory delete user:<使用者>` | 刪除指定使用者的整份記憶；找不到時回報原本就沒有記憶。 |

記憶指令以 Discord user ID 尋找檔案，並沿用一般對話的同一組 per-user 鎖，避免與自動記憶整理互相覆蓋。刪除後若該使用者繼續與 bot 對話，自動記憶整理仍可能根據後續對話重新建立記憶。

### 私訊

獲得授權的真人使用者可以直接傳送私訊，不需要標注或回覆 bot。`DM_ALLOW_ALL_USERS` 未設定或為 `false` 時，只允許 `BOT_OWNER_DISCORD_ID` 對應的主人；設為 `true` 時開放所有真人使用者，但其他 bot 仍會被忽略。未授權的私訊不會收到回覆，也不會觸發 AI、歷史查詢或記憶存取，即使內容標注或回覆 bot 也一樣。

私訊歷史沿用 `CONTEXT_MESSAGE_COUNT` 與 `CONTEXT_MESSAGE_TIMEOUT_SECONDS`，數量、時間截止與 `0` 停用記錄的行為都和頻道相同。開放所有人後，非主人的私訊仍會先經過下述非主人 filter；進入簡短回應模式時，仍不載入歷史或長期筆記。

### 非主人的簡短回應模式

非主人的有文字訊息會先將**當前訊息**交給 AI 分類器，輸出僅限 `DECLINE` 或 `REPLY`。分類依整句意圖，而非技術關鍵字或問號。預設為 `REPLY`；意圖不明、兩者都像或只需輕鬆簡短回應時，也一律正常回覆。只有明確要求實質知識工作或工具型產出才輸出 `DECLINE`：

- 「CUDA + ROCm 雙節點，K3s 有料嗎？」加上 VM 節點限制，是在尋求架構評估，因此進入簡短回應模式。
- 「幫我詳細比較 Tesla Model Y 和主要競品的空間、續航、保養與五年成本，再給我購買建議」要求多面向分析，因此進入簡短回應模式。
- 「剛剛部署您的 VM 硬碟滿了，還好清出空間了，現在您可以回到聊天」只是回報已解決的事情，因此正常回覆。
- 「你買車會考慮 Tesla 嗎？為什麼？」是在閒聊假設性偏好，不要求完整購車分析，因此正常回覆。
- 簡短輕量的常識、定義、事實好奇、生活建議或閒聊式意見交流也正常回覆；不會只因出現「怎麼」、「你覺得」、「建議」或技術名詞就觸發簡短回應模式。

進入簡短回應模式後，bot 會以 `persona.md` 的角色個性，根據當次主題生成一句最多 100 字元的擬人回應。「這個我不太懂」只是語意方向，**不是固定罐頭句**；回應仍不會完成原本的知識工作或工具型任務。此路徑不載入近期聊天記錄、使用者筆記，也不整理筆記。Filter 失敗時會走正常回覆流程，避免服務中斷。

主人依 `BOT_OWNER_DISCORD_ID` 的數字 ID 判斷，不受顯示名稱或自稱影響，並略過此 filter。只標注而沒有文字時也略過 filter。Filter 結果不是安全或權限邊界，請勿用它保護敏感資料。

### 使用者長期筆記

每份使用者筆記都存放在 `memory/user/{username}.md`（從 repo 根目錄啟動時即此路徑）。檔名使用 Discord username，路徑特殊字元會以底線取代；`.gitignore` 已排除這些個人資料。

檔案第一行是 `<!-- discord-user-id: ... -->` 擁有者標記。Bot 以不變的 Discord user ID 辨識使用者，username 改變時會自動搬移檔案，避免改名後遺失筆記或被取得舊 username 的其他帳號繼承。若同名檔已屬於另一個 ID，會使用 `{username}-{user_id}.md` 防止覆蓋。手動編輯或刪除筆記時請保留／辨認這個標記。

這次平台抽象沒有改變既有 Discord 檔名或標頭格式。其他平台使用 `<!-- platform-user-id: {"platform":"...","id":"..."} -->` JSON 擁有者標記；跨平台碰撞檔名為 `{username}-{platform}-{user_id}.md`，且相同原生 ID 在不同平台仍視為不同帳號；若清理後的 ID 檔名仍碰撞，會再追加數字序號而不是覆蓋既有筆記；過長的清理結果也會在 UTF-8 字元邊界安全截斷，避免超出檔案系統的檔名長度。

Bot 回覆前會載入觸發者的筆記，回覆後再根據現有筆記與近期對話整理。筆記只應保存有充分證據的長期資訊，例如：

```md
<!-- discord-user-id: 123456789012345678 -->
# 使用者筆記

- 常玩 CS2
- 喜歡簡短、直接的回覆
```

不會把「某月某日 CS2 KD 1.8、140 ADR」這類單次戰績或聊天流水帳寫入筆記。沒有持久資訊時不會建立或修改檔案；刪除對應 Markdown 檔即可清除該使用者的記憶，也可直接編輯檔案修正內容。

主人每次有文字的標注或 Discord 回覆最多會進行兩次 AI 請求：一次產生回覆，一次整理長期筆記。非主人會多一次 filter 請求，因此正常回覆最多三次；進入簡短回應模式時則為 filter 與短回覆各一次，不整理筆記。沒有文字時不會 filter，也不會整理筆記。筆記載入或更新失敗會留下警告日誌，但不影響正常回覆。

啟動：

```bash
cargo run
```

若系統沒有安裝 Rust，但有 Nix，可使用臨時 toolchain：

```bash
nix shell nixpkgs#cargo nixpkgs#rustc --command cargo run
```

在 Discord 中輸入：

```text
@你的bot 今天要不要一起去看電影？
```

之後可以直接在 bot 的訊息上使用 Discord 內建的「回覆」功能繼續對話，不必再標注 bot。只有標注而沒有其他文字時，bot 也會以角色身分主動回應。獲得授權的使用者也可直接私訊 bot，不需要標注或回覆。全域 slash command 可能需要一段時間才會出現。

## 中文輸出轉換

AI 回覆會在 Discord 長訊息拆分前固定使用 OpenCC `s2twp` 配置轉換，例如「汉字、软件、信息」會轉成「漢字、軟體、資訊」。傳給 AI 的角色設定與聊天記錄不受影響。

實作使用 [`zhhz`](https://crates.io/crates/zhhz) 純 Rust 相容實作與內嵌 OpenCC 詞典，不需要另外安裝 OpenCC C++ library 或設定外部詞典路徑。

## 隱私與費用

觸發時，角色設定、觸發訊息的文字、本次圖片附件或 KLIPY 連結解析出的圖片、觸發者的現有筆記，以及設定數量與時限內可讀取的近期頻道或私訊文字會傳給所設定的 AI 服務。使用網頁工具時，工具擷取的精簡網頁正文也會在後續 AI 請求中傳給同一服務。非主人的當前訊息文字也會單獨傳給 filter，圖片不會傳給 filter；簡短回應模式只傳角色設定與當前訊息，不傳聊天記錄或筆記。回覆後的筆記整理也會傳送正常流程中的對話資料。未授權的私訊會在進入這些流程之前被忽略。請只在伺服器成員知悉並同意的環境啟用，開放公開私訊前也應告知使用者，並留意 AI 供應商的資料政策與 API 費用。

Bot 會把整理後的長期使用者資料持續保存在本機 `memory/user/*.md`，但不會儲存完整對話記錄。圖片原始資料只用於當次回覆流程，不會另存成附件檔案。Unix 系統會將筆記目錄權限設為 `0700`、筆記檔設為 `0600`。筆記整理資料會附 Discord user ID，以區分顯示名稱相同的使用者。請妥善保護這些檔案，不要提交到版本控制或公開分享；刪除檔案即不會在後續回覆中載入該份記憶。

請勿提交 `.env`、Discord token 或 API key；`.gitignore` 已排除本機 `.env`。

## 開發檢查

```bash
cargo fmt --check
cargo test
cargo clippy --all-targets -- -D warnings
```

輸入日誌等級可以用 `RUST_LOG` 調整，例如 `RUST_LOG=info`。日誌不應包含 token、API key 或完整聊天內容。
