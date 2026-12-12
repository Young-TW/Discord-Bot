use anyhow::{Context as _, Result};
use poise::serenity_prelude as serenity;
use serenity::{
    http::Typing, Context, CreateAllowedMentions, CreateMessage, FullEvent, GetMessages, Message,
    UserId,
};

use crate::{ai::ChatMessage, Data, Error};

const DISCORD_MESSAGE_LIMIT: usize = 2_000;
const EMPTY_MENTION_PROMPT: &str = "（你剛才被標注，但訊息沒有其他文字。請以角色身分自然地回應。）";
const AI_ERROR_REPLY: &str = "抱歉，我現在有點恍神，沒辦法好好回應……請稍後再試一次。";

pub async fn event_handler(
    framework: poise::FrameworkContext<'_, Data, Error>,
    event: &FullEvent,
) -> Result<(), Error> {
    let ctx = framework.serenity_context;
    let data = framework.user_data;

    if let FullEvent::Message { new_message } = event {
        let bot_id = ctx.cache.current_user().id;
        if new_message.author.bot
            || !new_message.mentions_user_id(bot_id)
            || !contains_bot_mention(&new_message.content, bot_id)
        {
            return Ok(());
        }

        if let Err(error) = respond_to_mention(ctx, data, new_message, bot_id).await {
            tracing::error!(
                error = ?error,
                channel_id = new_message.channel_id.get(),
                message_id = new_message.id.get(),
                "failed to respond to mention"
            );

            if let Err(send_error) = send_reply(ctx, new_message, AI_ERROR_REPLY).await {
                tracing::warn!(error = ?send_error, "failed to send AI error reply");
            }
        }
    }

    Ok(())
}

async fn respond_to_mention(
    ctx: &Context,
    data: &Data,
    message: &Message,
    bot_id: UserId,
) -> Result<()> {
    // Keep renewing Discord's typing indicator until this guard is dropped.
    let _typing = Typing::start(ctx.http.clone(), message.channel_id);

    let mut history = match load_history(ctx, data, message, bot_id).await {
        Ok(history) => history,
        Err(error) => {
            tracing::warn!(
                error = ?error,
                channel_id = message.channel_id.get(),
                "failed to load channel history; responding with current message only"
            );
            Vec::new()
        }
    };

    let prompt = strip_bot_mention(&message.content, bot_id);
    let prompt = if prompt.is_empty() {
        EMPTY_MENTION_PROMPT
    } else {
        prompt.as_str()
    };
    history.push(ChatMessage::user(author_name(message), prompt));

    let reply = data.ai.generate_reply(history).await?;
    send_reply(ctx, message, &reply).await?;
    Ok(())
}

async fn load_history(
    ctx: &Context,
    data: &Data,
    current_message: &Message,
    bot_id: UserId,
) -> Result<Vec<ChatMessage>> {
    if data.context_message_count == 0 {
        return Ok(Vec::new());
    }

    let builder = GetMessages::new()
        .before(current_message.id)
        .limit(data.context_message_count);
    let mut messages = current_message
        .channel_id
        .messages(&ctx.http, builder)
        .await
        .context("Discord message history request failed")?;
    messages.reverse();

    Ok(messages
        .into_iter()
        .filter_map(|message| {
            if message.author.id == bot_id {
                return nonempty(&message.content)
                    .map(|content| ChatMessage::assistant(content.to_owned()));
            }

            if message.author.bot {
                return None;
            }

            let content = message.content_safe(&ctx.cache);
            nonempty(&content).map(|content| ChatMessage::user(author_name(&message), content))
        })
        .collect())
}

async fn send_reply(ctx: &Context, message: &Message, content: &str) -> serenity::Result<()> {
    for (index, chunk) in split_message(content, DISCORD_MESSAGE_LIMIT)
        .into_iter()
        .enumerate()
    {
        let mut builder = CreateMessage::new().content(chunk).allowed_mentions(
            CreateAllowedMentions::new()
                .everyone(false)
                .all_users(false)
                .all_roles(false)
                .replied_user(false),
        );

        if index == 0 {
            builder = builder.reference_message(message);
        }

        message.channel_id.send_message(&ctx.http, builder).await?;
    }

    Ok(())
}

fn author_name(message: &Message) -> &str {
    message
        .member
        .as_ref()
        .and_then(|member| member.nick.as_deref())
        .or(message.author.global_name.as_deref())
        .unwrap_or(&message.author.name)
}

fn nonempty(content: &str) -> Option<&str> {
    let content = content.trim();
    (!content.is_empty()).then_some(content)
}

fn contains_bot_mention(content: &str, bot_id: UserId) -> bool {
    content.contains(&format!("<@{bot_id}>")) || content.contains(&format!("<@!{bot_id}>"))
}

fn strip_bot_mention(content: &str, bot_id: UserId) -> String {
    content
        .replace(&format!("<@{bot_id}>"), "")
        .replace(&format!("<@!{bot_id}>"), "")
        .trim()
        .to_owned()
}

fn split_message(content: &str, limit: usize) -> Vec<String> {
    assert!(limit > 0, "message chunk limit must be greater than zero");

    let mut chunks = Vec::new();
    let mut chunk = String::new();
    let mut chunk_len = 0;

    for character in content.chars() {
        if chunk_len == limit {
            chunks.push(std::mem::take(&mut chunk));
            chunk_len = 0;
        }

        chunk.push(character);
        chunk_len += 1;
    }

    if !chunk.is_empty() {
        chunks.push(chunk);
    }

    chunks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_only_explicit_bot_mention_tags() {
        let bot_id = UserId::new(42);
        assert!(contains_bot_mention("<@42> 你好", bot_id));
        assert!(contains_bot_mention("你好 <@!42>", bot_id));
        assert!(!contains_bot_mention("只是提到名字", bot_id));
        assert!(!contains_bot_mention("<@7> 找別人", bot_id));
    }

    #[test]
    fn strips_regular_and_legacy_bot_mentions() {
        let bot_id = UserId::new(42);
        assert_eq!(
            strip_bot_mention("<@42> 你好 <@!42>，最近好嗎？", bot_id),
            "你好 ，最近好嗎？"
        );
        assert_eq!(strip_bot_mention("只是提到名字", bot_id), "只是提到名字");
    }

    #[test]
    fn splits_long_messages_without_over_limit_chunks() {
        let chunks = split_message("abcdefghij", 4);
        assert_eq!(chunks, ["abcd", "efgh", "ij"]);
    }

    #[test]
    fn splits_unicode_at_character_boundaries() {
        let content = "你好🦀世界再見";
        let chunks = split_message(content, 3);
        assert_eq!(chunks, ["你好🦀", "世界再", "見"]);
        assert_eq!(chunks.concat(), content);
        assert!(chunks.iter().all(|chunk| chunk.chars().count() <= 3));
    }

    #[test]
    fn short_and_empty_messages_have_expected_chunks() {
        assert_eq!(split_message("你好", 4), ["你好"]);
        assert!(split_message("", 4).is_empty());
    }
}
