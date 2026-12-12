# Discord AI 角色扮演 Bot（Rust）

使用 [serenity](https://crates.io/crates/serenity) 與 [poise](https://crates.io/crates/poise) 製作的 Discord bot。使用者明確標注 bot，或使用 Discord 原生回覆功能回覆 bot 的訊息後，bot 會依照角色設定與近期頻道訊息，以角色身分回應。

這個目錄是獨立的 Rust 專案，不需要執行或修改上層目錄的 Python bot。

## 功能

- 真正的 Discord `@bot` 標注會觸發，不會因為訊息只包含 bot 名字就回應。
- 使用 Discord 原生回覆功能回覆 bot 的訊息也會觸發，不必另外標注；回覆其他使用者的訊息不會觸發。
- 忽略自己與其他 bot 的訊息，避免回覆迴圈。
- 讀取觸發訊息之前的近期聊天記錄，附上顯示名稱以區分說話者；訊息數量與時間限制同時生效，超過任一限制就不放入上下文。
- 為每位使用者維護獨立 Markdown 長期筆記，回覆時自然參考其個性、長期興趣與偏好。
- 對話後使用 AI 整理筆記，不記錄單次戰績、日期行程或臨時狀態等瑣事。
- 以 Discord user ID 辨識 bot 主人。非主人的訊息會先依發言意圖分類；索取技術資料、分析或建議時，以同一角色設定生成貼近主題的簡短回應，不讀取近期聊天記錄或長期筆記。單純狀態回報與日常對話仍正常回覆。
- 以串流模式呼叫 OpenAI 相容的 Chat Completions API（`POST /chat/completions`），逐段接收文字。
- AI 處理期間顯示「正在輸入…」，收到第一段文字後立即送出回覆。
- 後續文字透過 Discord 編輯訊息 API 更新，最多每秒編輯一次，避免逐 token 請求觸發速率限制；完成時會強制同步最終內容。
- AI 回覆會先經過 OpenCC 相容的 `s2twp` 轉換，將簡體中文轉為台灣繁體字與用語，再送出或編輯。
- 保留 Markdown；串流文字超過 2,000 個 Unicode 字元時安全拆成多則訊息，並繼續編輯最新一則。
- 第一則回覆會引用觸發訊息，且 AI 輸出不能產生實際的使用者、角色或 `@everyone` 標注。
- 提供 `/ping` 檢查 slash command 是否正常。

目前只傳送文字與純文字聊天記錄給 AI，不處理圖片、附件或語音。

## 需求

- 建議使用目前 stable Rust；本專案已使用 Rust 1.95 完成驗證。Poise 本身的最低版本需求為 Rust 1.82，但新版相依套件可能需要較新的 toolchain。
- 一個 Discord application/bot token。
- OpenAI 或其他 OpenAI 相容服務的 API key 與模型名稱。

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
cd rust
cp .env.example .env
```

編輯 `.env`：

| 變數 | 必填 | 說明 |
| --- | --- | --- |
| `DISCORD_TOKEN` | 是 | Discord bot token。 |
| `BOT_OWNER_DISCORD_ID` | 是 | Bot 主人的 Discord user ID。主人不需要名稱比對，且所有訊息都略過非主人 filter。 |
| `OPENAI_API_KEY` | 是 | AI 服務的 API key，使用 Bearer authentication。 |
| `OPENAI_BASE_URL` | 否 | API base URL，預設 `https://api.openai.com/v1`。不要包含 `/chat/completions`。 |
| `OPENAI_MODEL` | 是 | 供應商提供的模型 ID。 |
| `PERSONA_FILE` | 否 | 自訂角色設定檔路徑。未設定時優先使用 `persona.md`，不存在時再使用 `persona.txt`。 |
| `CONTEXT_MESSAGE_COUNT` | 否 | 讀取目前訊息之前的訊息數，預設 `20`，範圍 `0`–`100`；設為 `0` 可停用記錄。 |
| `CONTEXT_MESSAGE_TIMEOUT_SECONDS` | 否 | 歷史訊息的最大年齡秒數，預設 `300`，必須大於 `0`。與觸發訊息的時間差達到或超過此值就排除；與訊息數量限制同時生效。 |
| `AI_REQUEST_TIMEOUT_SECONDS` | 否 | AI 連線、等待 HTTP 回應標頭與串流每次讀取的閒置逾時秒數，預設 `60`；不限制持續有資料時的總生成時間。 |

建議 AI endpoint 一律使用 HTTPS。對非本機位址使用純 HTTP 時，啟動過程會發出安全警告，因為 API key 與聊天內容可能在傳輸時暴露。

`persona.md` 與 `persona.txt` 都可作為角色提示詞，前者支援 Markdown 格式且優先順序較高；`.txt` 保留作為 fallback。若同時存在兩個檔案，只會載入 `persona.md`。設定 `PERSONA_FILE` 則可明確指定其他路徑，此時不再自動選擇。角色設定只在啟動時載入，修改後需要重新啟動 bot。

### 非主人的簡短回應模式

非主人的有文字訊息會先將**當前訊息**交給 AI 分類器，輸出僅限 `DECLINE` 或 `REPLY`。分類依整句意圖，而非技術關鍵字或問號：

- 「CUDA + ROCm 雙節點，K3s 有料嗎？」加上 VM 節點限制，是在尋求架構評估，因此進入簡短回應模式。
- 「剛剛部署您的 VM 硬碟滿了，還好清出空間了，現在您可以回到聊天」只是回報已解決的事情，因此正常回覆。

進入簡短回應模式後，bot 會以 `persona.md` 的角色個性，根據當次主題生成一句最多 100 字元的擬人回應。「這個我不太懂」只是語意方向，**不是固定罐頭句**；回應仍不會展開技術解答。此路徑不載入近期聊天記錄、使用者筆記，也不整理筆記。Filter 失敗時會走正常回覆流程，避免服務中斷。

主人依 `BOT_OWNER_DISCORD_ID` 的數字 ID 判斷，不受顯示名稱或自稱影響，並略過此 filter。只標注而沒有文字時也略過 filter。Filter 結果不是安全或權限邊界，請勿用它保護敏感資料。

### 使用者長期筆記

每份使用者筆記都存放在 `memory/user/{username}.md`（從 `rust` 目錄啟動時即 `rust/memory/user/`）。檔名使用 Discord username，路徑特殊字元會以底線取代；`rust/.gitignore` 已排除這些個人資料。

檔案第一行是 `<!-- discord-user-id: ... -->` 擁有者標記。Bot 以不變的 Discord user ID 辨識使用者，username 改變時會自動搬移檔案，避免改名後遺失筆記或被取得舊 username 的其他帳號繼承。若同名檔已屬於另一個 ID，會使用 `{username}-{user_id}.md` 防止覆蓋。手動編輯或刪除筆記時請保留／辨認這個標記。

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

之後可以直接在 bot 的訊息上使用 Discord 內建的「回覆」功能繼續對話，不必再標注 bot。只有標注而沒有其他文字時，bot 也會以角色身分主動回應。全域 slash command 可能需要一段時間才會出現。

## 中文輸出轉換

AI 回覆會在 Discord 長訊息拆分前固定使用 OpenCC `s2twp` 配置轉換，例如「汉字、软件、信息」會轉成「漢字、軟體、資訊」。傳給 AI 的角色設定與聊天記錄不受影響。

實作使用 [`zhhz`](https://crates.io/crates/zhhz) 純 Rust 相容實作與內嵌 OpenCC 詞典，不需要另外安裝 OpenCC C++ library 或設定外部詞典路徑。

## 隱私與費用

觸發時，角色設定、觸發訊息、觸發者的現有筆記，以及設定數量與時限內可讀取的近期頻道文字會傳給所設定的 AI 服務。非主人的當前訊息也會單獨傳給 filter；簡短回應模式只傳角色設定與當前訊息，不傳聊天記錄或筆記。回覆後的筆記整理也會傳送正常流程中的對話資料。請只在伺服器成員知悉並同意的環境啟用，並留意 AI 供應商的資料政策與 API 費用。

Bot 會把整理後的長期使用者資料持續保存在本機 `memory/user/*.md`，但不會儲存完整對話記錄。Unix 系統會將筆記目錄權限設為 `0700`、筆記檔設為 `0600`。筆記整理資料會附 Discord user ID，以區分顯示名稱相同的使用者。請妥善保護這些檔案，不要提交到版本控制或公開分享；刪除檔案即不會在後續回覆中載入該份記憶。

請勿提交 `.env`、Discord token 或 API key；`rust/.gitignore` 已排除本機 `.env`。

## 開發檢查

```bash
cargo fmt --check
cargo test
cargo clippy --all-targets -- -D warnings
```

輸入日誌等級可以用 `RUST_LOG` 調整，例如 `RUST_LOG=info`。日誌不應包含 token、API key 或完整聊天內容。
