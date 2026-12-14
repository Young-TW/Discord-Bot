# Discord-Bots

Discord bots for my Discord server.

此目錄保留使用 discord.py 的 Python 版 bots。此 repo 的主要版本為根目錄的 [Rust 版](../README.md)。

## 啟動

從 repo 根目錄執行：

```bash
cd python
uv sync --locked
uv run python src/bot.py
```

`src/bot.py` 會從啟動時的工作目錄讀取 `setting.json`；依上述方式啟動時，請將設定放在 `python/setting.json`。
