use anyhow::bail;
use poise::{serenity_prelude as serenity, CreateReply};

use crate::{
    memory::{UserMemoryEntry, MAX_USER_MEMORY_CHARS},
    output::split_message,
    platform::UserId,
    PoiseContext,
};

const DISCORD_MESSAGE_LIMIT: usize = 2_000;

/// 讀取、建立、更新或刪除角色設定（僅限主人）
#[poise::command(
    slash_command,
    owners_only,
    subcommand_required,
    subcommands("persona_read", "persona_set", "persona_delete")
)]
pub async fn persona(_ctx: PoiseContext<'_>) -> Result<(), crate::Error> {
    Ok(())
}

/// 讀取目前生效的 persona.md
#[poise::command(slash_command, rename = "read")]
async fn persona_read(ctx: PoiseContext<'_>) -> Result<(), crate::Error> {
    let persona = ctx.data().persona.contents();
    if persona.trim().is_empty() {
        private_text(&ctx, "目前沒有角色設定。可使用 `/persona set` 建立。").await?;
        return Ok(());
    }

    ctx.send(
        private_reply("目前生效的角色設定：").attachment(serenity::CreateAttachment::bytes(
            persona.into_bytes(),
            "persona.md",
        )),
    )
    .await?;
    Ok(())
}

/// 建立或完整取代角色設定
#[poise::command(slash_command, rename = "set")]
async fn persona_set(
    ctx: PoiseContext<'_>,
    #[description = "完整的 Markdown 角色設定"] content: String,
) -> Result<(), crate::Error> {
    ctx.data().persona.save(&content).await?;
    private_text(&ctx, "已儲存角色設定，後續 AI 請求會立即使用新內容。").await?;
    Ok(())
}

/// 刪除角色設定檔並清除目前生效的角色設定
#[poise::command(slash_command, rename = "delete")]
async fn persona_delete(ctx: PoiseContext<'_>) -> Result<(), crate::Error> {
    let existed = ctx.data().persona.delete().await?;
    let response = if existed {
        "已刪除角色設定；後續 AI 請求將不使用自訂 persona。"
    } else {
        "目前沒有可刪除的角色設定；已確認生效中的 persona 為空白。"
    };
    private_text(&ctx, response).await?;
    Ok(())
}

/// 列出、讀取、建立、更新或刪除使用者記憶（僅限主人）
#[poise::command(
    slash_command,
    owners_only,
    subcommand_required,
    subcommands("memory_list", "memory_read", "memory_set", "memory_delete")
)]
pub async fn memory(_ctx: PoiseContext<'_>) -> Result<(), crate::Error> {
    Ok(())
}

/// 列出所有使用者記憶的帳號 ID 與檔名
#[poise::command(slash_command, rename = "list")]
async fn memory_list(ctx: PoiseContext<'_>) -> Result<(), crate::Error> {
    let memories = ctx.data().bot.user_memory().list().await?;
    if memories.is_empty() {
        private_text(&ctx, "目前沒有任何使用者記憶。").await?;
        return Ok(());
    }

    let mut listing = String::from("平台\t使用者 ID\t檔案\n");
    for memory in &memories {
        listing.push_str(&format!(
            "{}\t{}\t{}\n",
            single_line(memory.user_id.platform()),
            single_line(memory.user_id.as_str()),
            single_line(&memory.file_name)
        ));
    }

    ctx.send(
        private_reply(format!("共有 {} 份使用者記憶：", memories.len())).attachment(
            serenity::CreateAttachment::bytes(listing.into_bytes(), "memory-list.txt"),
        ),
    )
    .await?;
    Ok(())
}

/// 以純文字讀取記憶；未指定使用者時讀取全部
#[poise::command(slash_command, rename = "read")]
async fn memory_read(
    ctx: PoiseContext<'_>,
    #[description = "要讀取記憶的 Discord 使用者；省略代表全部"] user: Option<serenity::User>,
) -> Result<(), crate::Error> {
    let store = ctx.data().bot.user_memory();
    let Some(user) = user else {
        let memories = store.list().await?;
        private_text(&ctx, all_memories_text(&memories)).await?;
        return Ok(());
    };

    let user_id = discord_user_id(&user);
    let memory = {
        let _guard = store.lock(&user_id).await;
        store.load(&user_id, &user.name).await?
    };

    if memory.trim().is_empty() {
        private_text(&ctx, format!("Discord 使用者 {} 目前沒有記憶。", user.id)).await?;
        return Ok(());
    }

    private_text(
        &ctx,
        format!("Discord 使用者 {} 的記憶：\n\n{}", user.id, memory.trim()),
    )
    .await?;
    Ok(())
}

/// 建立或完整取代指定使用者的記憶
#[poise::command(slash_command, rename = "set")]
async fn memory_set(
    ctx: PoiseContext<'_>,
    #[description = "要儲存記憶的 Discord 使用者"] user: serenity::User,
    #[description = "完整的 Markdown 記憶內容，最多 8,000 個字元"] content: String,
) -> Result<(), crate::Error> {
    validate_memory(&content)?;
    let user_id = discord_user_id(&user);
    let store = ctx.data().bot.user_memory();
    {
        let _guard = store.lock(&user_id).await;
        store.save(&user_id, &user.name, &content).await?;
    }

    private_text(&ctx, format!("已儲存 Discord 使用者 {} 的記憶。", user.id)).await?;
    Ok(())
}

/// 刪除指定使用者的整份記憶
#[poise::command(slash_command, rename = "delete")]
async fn memory_delete(
    ctx: PoiseContext<'_>,
    #[description = "要刪除記憶的 Discord 使用者"] user: serenity::User,
) -> Result<(), crate::Error> {
    let user_id = discord_user_id(&user);
    let store = ctx.data().bot.user_memory();
    let deleted = {
        let _guard = store.lock(&user_id).await;
        store.delete(&user_id, &user.name).await?
    };

    let response = if deleted {
        format!("已刪除 Discord 使用者 {} 的記憶。", user.id)
    } else {
        format!("Discord 使用者 {} 原本就沒有記憶。", user.id)
    };
    private_text(&ctx, response).await?;
    Ok(())
}

fn discord_user_id(user: &serenity::User) -> UserId {
    UserId::new("discord", user.id.to_string())
}

fn validate_memory(memory: &str) -> Result<(), crate::Error> {
    if memory.trim().is_empty() {
        bail!("記憶內容不能為空白；若要清除，請使用 delete");
    }
    if memory.chars().count() > MAX_USER_MEMORY_CHARS {
        bail!("記憶內容不能超過 {MAX_USER_MEMORY_CHARS} 個字元");
    }
    Ok(())
}

fn all_memories_text(memories: &[UserMemoryEntry]) -> String {
    let count = memories
        .iter()
        .filter(|entry| !entry.memory.trim().is_empty())
        .count();
    if count == 0 {
        return "目前沒有任何使用者記憶。".to_owned();
    }

    let mut output = format!("共有 {count} 份使用者記憶：");
    for entry in memories
        .iter()
        .filter(|entry| !entry.memory.trim().is_empty())
    {
        output.push_str(&format!(
            "\n\n平台：{}\n使用者 ID：{}\n檔案：{}\n{}",
            single_line(entry.user_id.platform()),
            single_line(entry.user_id.as_str()),
            single_line(&entry.file_name),
            entry.memory.trim()
        ));
    }
    output
}

async fn private_text(
    ctx: &PoiseContext<'_>,
    content: impl Into<String>,
) -> Result<(), serenity::Error> {
    let content = content.into();
    for chunk in split_message(&content, DISCORD_MESSAGE_LIMIT) {
        ctx.send(private_reply(chunk)).await?;
    }
    Ok(())
}

fn private_reply(content: impl Into<String>) -> CreateReply {
    CreateReply::default()
        .content(content)
        .ephemeral(true)
        .allowed_mentions(
            serenity::CreateAllowedMentions::new()
                .everyone(false)
                .all_users(false)
                .all_roles(false)
                .replied_user(false),
        )
}

fn single_line(value: &str) -> String {
    value.replace(['\t', '\r', '\n'], " ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admin_command_groups_are_owner_only_and_require_subcommands() {
        for command in [persona(), memory()] {
            assert!(command.owners_only);
            assert!(command.subcommand_required);
        }
    }

    #[test]
    fn memory_read_user_parameter_is_optional() {
        let command = memory();
        let read = command
            .subcommands
            .iter()
            .find(|subcommand| subcommand.name == "read")
            .unwrap();
        assert_eq!(read.parameters.len(), 1);
        assert!(!read.parameters[0].required);
    }

    #[test]
    fn memory_read_all_formats_every_nonempty_memory_as_text() {
        let memories = vec![
            UserMemoryEntry {
                user_id: UserId::new("discord", "42"),
                file_name: "alice.md".to_owned(),
                memory: "- 喜歡貓\n".to_owned(),
            },
            UserMemoryEntry {
                user_id: UserId::new("discord", "7"),
                file_name: "bob.md".to_owned(),
                memory: format!("- 偏好：{}\n", "長".repeat(DISCORD_MESSAGE_LIMIT)),
            },
            UserMemoryEntry {
                user_id: UserId::new("discord", "9"),
                file_name: "empty.md".to_owned(),
                memory: "  \n".to_owned(),
            },
        ];

        let output = all_memories_text(&memories);
        assert!(output.starts_with("共有 2 份使用者記憶："));
        assert!(output.contains("使用者 ID：42\n檔案：alice.md\n- 喜歡貓"));
        assert!(output.contains("使用者 ID：7\n檔案：bob.md"));
        assert!(!output.contains("empty.md"));
        assert_eq!(all_memories_text(&[]), "目前沒有任何使用者記憶。");

        let chunks = split_message(&output, DISCORD_MESSAGE_LIMIT);
        assert!(chunks.len() > 1);
        assert!(chunks
            .iter()
            .all(|chunk| chunk.chars().count() <= DISCORD_MESSAGE_LIMIT));
        assert_eq!(chunks.concat(), output);
    }

    #[test]
    fn memory_input_rejects_blank_and_overlong_content() {
        assert!(validate_memory(" \n ").is_err());
        assert!(validate_memory(&"記".repeat(MAX_USER_MEMORY_CHARS + 1)).is_err());
        assert!(validate_memory(&"記".repeat(MAX_USER_MEMORY_CHARS)).is_ok());
    }

    #[test]
    fn memory_list_fields_cannot_inject_extra_rows_or_columns() {
        assert_eq!(single_line("a\tb\r\nc"), "a b  c");
    }
}
