use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use futures_util::{pin_mut, TryStreamExt};
use poise::serenity_prelude as serenity;
use serenity::{
    http::Typing, Context, CreateAllowedMentions, CreateMessage, EditMessage, FullEvent,
    GetMessages, Message, UserId,
};

use crate::{ai::ChatMessage, Data, Error};

const DISCORD_MESSAGE_LIMIT: usize = 2_000;
const DISCORD_STREAM_EDIT_INTERVAL: Duration = Duration::from_secs(1);
const EMPTY_MESSAGE_PROMPT: &str = "（你剛才被標注，或對方使用 Discord 回覆功能回應你，但訊息沒有其他文字。請以角色身分自然地回應。）";
const AI_ERROR_REPLY: &str = "抱歉，我現在有點恍神，沒辦法好好回應……請稍後再試一次。";

pub async fn event_handler(
    framework: poise::FrameworkContext<'_, Data, Error>,
    event: &FullEvent,
) -> Result<(), Error> {
    let ctx = framework.serenity_context;
    let data = framework.user_data;

    if let FullEvent::Message { new_message } = event {
        let bot_id = ctx.cache.current_user().id;
        let explicitly_mentioned = new_message.mentions_user_id(bot_id)
            && contains_bot_mention(&new_message.content, bot_id);
        let replied_to_bot = is_reply_to_bot(
            new_message
                .referenced_message
                .as_deref()
                .map(|referenced| referenced.author.id),
            bot_id,
        );

        if !should_respond(new_message.author.bot, explicitly_mentioned, replied_to_bot) {
            return Ok(());
        }

        if let Err(error) = respond_to_message(ctx, data, new_message, bot_id).await {
            tracing::error!(
                error = ?error,
                channel_id = new_message.channel_id.get(),
                message_id = new_message.id.get(),
                "failed to respond to message"
            );

            if let Err(send_error) = send_reply(ctx, new_message, AI_ERROR_REPLY).await {
                tracing::warn!(error = ?send_error, "failed to send AI error reply");
            }
        }
    }

    Ok(())
}

async fn respond_to_message(
    ctx: &Context,
    data: &Data,
    message: &Message,
    bot_id: UserId,
) -> Result<()> {
    let prompt = strip_bot_mention(&message.content, bot_id);
    if should_filter_non_owner(message.author.id, data.bot_owner_id, &prompt) {
        match data.ai.should_use_unknown_reply(&prompt).await {
            Ok(true) => {
                let _typing = Typing::start(ctx.http.clone(), message.channel_id);
                let reply = data.ai.unknown_topic_reply(&prompt).await?;
                let reply = data.output_converter.to_taiwan_traditional(&reply)?;
                send_reply(ctx, message, &reply).await?;
                return Ok(());
            }
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(
                    error = ?error,
                    user_id = message.author.id.get(),
                    "failed to filter non-owner message; using normal reply flow"
                );
            }
        }
    }

    // Keep renewing Discord's typing indicator until the first text is sent.
    let mut typing = Some(Typing::start(ctx.http.clone(), message.channel_id));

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

    let should_update_memory = !prompt.is_empty();
    let prompt = if prompt.is_empty() {
        EMPTY_MESSAGE_PROMPT
    } else {
        prompt.as_str()
    };
    let target_id = message.author.id.get();
    let target_name = author_name(message);
    history.push(ChatMessage::identified_user(target_name, target_id, prompt));

    let user_memory = match data.user_memory.load(target_id, &message.author.name).await {
        Ok(memory) => memory,
        Err(error) => {
            tracing::warn!(
                error = ?error,
                user_id = message.author.id.get(),
                "failed to load user memory; responding without it"
            );
            String::new()
        }
    };

    let deltas = data
        .ai
        .stream_reply(history.clone(), nonempty(&user_memory))
        .await?;
    pin_mut!(deltas);

    let mut raw_reply = String::new();
    let mut streaming_reply: Option<StreamingReply<'_>> = None;

    while let Some(delta) = deltas.as_mut().try_next().await? {
        raw_reply.push_str(&delta);
        let reply = data.output_converter.to_taiwan_traditional(&raw_reply)?;
        if reply.trim().is_empty() {
            continue;
        }

        if let Some(streaming_reply) = streaming_reply.as_mut() {
            streaming_reply.update(&reply).await?;
        } else {
            let mut new_reply = StreamingReply::new(ctx, message);
            new_reply.update(&reply).await?;
            streaming_reply = Some(new_reply);
            typing.take();
        }
    }

    if let Some(streaming_reply) = streaming_reply.as_mut() {
        let reply = data.output_converter.to_taiwan_traditional(&raw_reply)?;
        streaming_reply.finish(&reply).await?;
    }
    typing.take();

    if should_update_memory {
        history.push(ChatMessage::assistant(raw_reply));
        if let Err(error) =
            update_user_memory(data, target_id, &message.author.name, target_name, &history).await
        {
            tracing::warn!(
                error = ?error,
                user_id = message.author.id.get(),
                "failed to update user memory"
            );
        }
    }

    Ok(())
}

async fn update_user_memory(
    data: &Data,
    target_id: u64,
    username: &str,
    target_name: &str,
    history: &[ChatMessage],
) -> Result<()> {
    // Reload while holding this user's lock so simultaneous mentions do not overwrite each other.
    let _guard = data.user_memory.lock(target_id).await;
    let current_memory = data.user_memory.load(target_id, username).await?;
    if let Some(updated_memory) = data
        .ai
        .update_user_memory(target_id, target_name, history, &current_memory)
        .await?
    {
        data.user_memory
            .save(target_id, username, &updated_memory)
            .await?;
    }
    Ok(())
}

struct StreamingReply<'a> {
    ctx: &'a Context,
    source: &'a Message,
    messages: Vec<Message>,
    last_update: Option<Instant>,
}

impl<'a> StreamingReply<'a> {
    fn new(ctx: &'a Context, source: &'a Message) -> Self {
        Self {
            ctx,
            source,
            messages: Vec::new(),
            last_update: None,
        }
    }

    async fn update(&mut self, content: &str) -> serenity::Result<()> {
        self.sync(content, false).await
    }

    async fn finish(&mut self, content: &str) -> serenity::Result<()> {
        self.sync(content, true).await
    }

    async fn sync(&mut self, content: &str, force: bool) -> serenity::Result<()> {
        let chunks = split_message(content.trim(), DISCORD_MESSAGE_LIMIT);
        let changed = self.messages.len() != chunks.len()
            || self
                .messages
                .iter()
                .zip(&chunks)
                .any(|(message, chunk)| message.content != *chunk);

        if !changed {
            return Ok(());
        }
        if !force
            && self
                .last_update
                .is_some_and(|last_update| last_update.elapsed() < DISCORD_STREAM_EDIT_INTERVAL)
        {
            return Ok(());
        }

        for (index, chunk) in chunks.into_iter().enumerate() {
            if let Some(message) = self.messages.get_mut(index) {
                if message.content != chunk {
                    message
                        .edit(
                            &self.ctx.http,
                            EditMessage::new()
                                .content(chunk)
                                .allowed_mentions(no_allowed_mentions()),
                        )
                        .await?;
                }
                continue;
            }

            let mut builder = CreateMessage::new()
                .content(chunk)
                .allowed_mentions(no_allowed_mentions());
            if index == 0 {
                builder = builder.reference_message(self.source);
            }
            let message = self
                .source
                .channel_id
                .send_message(&self.ctx.http, builder)
                .await?;
            self.messages.push(message);
        }

        self.last_update = Some(Instant::now());
        Ok(())
    }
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
        .filter(|message| {
            is_within_context_timeout(
                &message.timestamp,
                &current_message.timestamp,
                data.context_message_timeout,
            )
        })
        .filter_map(|message| {
            if message.author.id == bot_id {
                return nonempty(&message.content)
                    .map(|content| ChatMessage::assistant(content.to_owned()));
            }

            if message.author.bot {
                return None;
            }

            let content = message.content_safe(&ctx.cache);
            nonempty(&content).map(|content| {
                ChatMessage::identified_user(
                    author_name(&message),
                    message.author.id.get(),
                    content,
                )
            })
        })
        .collect())
}

fn is_within_context_timeout(
    message_timestamp: &serenity::Timestamp,
    current_message_timestamp: &serenity::Timestamp,
    timeout: Duration,
) -> bool {
    let age_seconds = current_message_timestamp
        .unix_timestamp()
        .saturating_sub(message_timestamp.unix_timestamp());

    u64::try_from(age_seconds).is_ok_and(|age_seconds| age_seconds < timeout.as_secs())
}

async fn send_reply(ctx: &Context, message: &Message, content: &str) -> serenity::Result<()> {
    for (index, chunk) in split_message(content, DISCORD_MESSAGE_LIMIT)
        .into_iter()
        .enumerate()
    {
        let mut builder = CreateMessage::new()
            .content(chunk)
            .allowed_mentions(no_allowed_mentions());

        if index == 0 {
            builder = builder.reference_message(message);
        }

        message.channel_id.send_message(&ctx.http, builder).await?;
    }

    Ok(())
}

fn no_allowed_mentions() -> CreateAllowedMentions {
    CreateAllowedMentions::new()
        .everyone(false)
        .all_users(false)
        .all_roles(false)
        .replied_user(false)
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

fn should_respond(author_is_bot: bool, explicitly_mentioned: bool, replied_to_bot: bool) -> bool {
    !author_is_bot && (explicitly_mentioned || replied_to_bot)
}

fn should_filter_non_owner(author_id: UserId, owner_id: UserId, prompt: &str) -> bool {
    author_id != owner_id && !prompt.trim().is_empty()
}

fn is_reply_to_bot(referenced_author_id: Option<UserId>, bot_id: UserId) -> bool {
    referenced_author_id == Some(bot_id)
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
    fn responds_to_mentions_and_replies_to_bot_but_not_other_messages() {
        assert!(should_respond(false, true, false));
        assert!(should_respond(false, false, true));
        assert!(should_respond(false, true, true));
        assert!(!should_respond(false, false, false));
        assert!(!should_respond(true, true, true));
    }

    #[test]
    fn only_nonempty_non_owner_messages_use_the_message_filter() {
        let owner_id = UserId::new(42);
        assert!(!should_filter_non_owner(owner_id, owner_id, "K3s 有料嗎？"));
        assert!(should_filter_non_owner(
            UserId::new(7),
            owner_id,
            "K3s 有料嗎？"
        ));
        assert!(!should_filter_non_owner(UserId::new(7), owner_id, "  \n "));
    }

    #[test]
    fn recognizes_only_replies_to_the_current_bot() {
        let bot_id = UserId::new(42);
        assert!(is_reply_to_bot(Some(bot_id), bot_id));
        assert!(!is_reply_to_bot(Some(UserId::new(7)), bot_id));
        assert!(!is_reply_to_bot(None, bot_id));
    }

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
    fn context_timeout_excludes_messages_at_or_beyond_the_limit() {
        let current_timestamp = serenity::Timestamp::from_unix_timestamp(1_000).unwrap();
        let timeout = Duration::from_secs(300);
        let timestamp = |seconds| serenity::Timestamp::from_unix_timestamp(seconds).unwrap();

        assert!(is_within_context_timeout(
            &timestamp(701),
            &current_timestamp,
            timeout
        ));
        assert!(is_within_context_timeout(
            &current_timestamp,
            &current_timestamp,
            timeout
        ));
        assert!(!is_within_context_timeout(
            &timestamp(700),
            &current_timestamp,
            timeout
        ));
        assert!(!is_within_context_timeout(
            &timestamp(699),
            &current_timestamp,
            timeout
        ));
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
    fn converted_replies_still_split_at_character_boundaries() {
        let converter = crate::output::OutputConverter::default();
        let converted = converter
            .to_taiwan_traditional("汉字🦀软件信息再见")
            .unwrap();
        assert_eq!(converted, "漢字🦀軟體資訊再見");

        let chunks = split_message(&converted, 3);
        assert_eq!(chunks, ["漢字🦀", "軟體資", "訊再見"]);
        assert_eq!(chunks.concat(), converted);
        assert!(chunks.iter().all(|chunk| chunk.chars().count() <= 3));
    }

    #[test]
    fn short_and_empty_messages_have_expected_chunks() {
        assert_eq!(split_message("你好", 4), ["你好"]);
        assert!(split_message("", 4).is_empty());
    }
}
