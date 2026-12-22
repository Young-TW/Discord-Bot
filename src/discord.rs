use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use async_trait::async_trait;
use poise::serenity_prelude as serenity;
use serenity::{
    http::Typing, Context, CreateAllowedMentions, CreateMessage, EditMessage, FullEvent,
    GetMessages, Message, UserId,
};

use crate::{
    output::split_message,
    platform::{
        ConversationContext, HistoryMessage, HistoryRequest, IncomingMessage,
        StreamingReply as PlatformStreamingReply, TypingIndicator, User as PlatformUser,
        UserId as PlatformUserId,
    },
    Data, Error,
};

const DISCORD_PLATFORM: &str = "discord";
const DISCORD_MESSAGE_LIMIT: usize = 2_000;
const DISCORD_STREAM_EDIT_INTERVAL: Duration = Duration::from_secs(1);
const EMPTY_MESSAGE_PROMPT: &str = "（你剛才被標注，或對方使用 Discord 回覆功能回應你，但訊息沒有其他文字。請以角色身分自然地回應。）";
const EMPTY_DM_PROMPT: &str =
    "（使用者透過 Discord 私訊聯絡你，但訊息沒有其他文字。請以角色身分自然地回應。）";
const EMPTY_IMAGE_PROMPT: &str =
    "（使用者呼叫你並附上圖片，但沒有其他文字。請觀察實際提供的圖片，以角色身分自然地回應。）";
const IMAGE_INPUT_ERROR_REPLY: &str = "抱歉，我沒辦法讀取你附上的圖片或 GIF 連結。目前附件支援 JPEG、PNG、GIF 與 WebP，也支援 KLIPY GIF 分享連結；每次最多兩張，每張上限 5 MiB。";

pub async fn event_handler(
    framework: poise::FrameworkContext<'_, Data, Error>,
    event: &FullEvent,
) -> Result<(), Error> {
    let ctx = framework.serenity_context;

    if let FullEvent::Message { new_message } = event {
        let bot_id = ctx.cache.current_user().id;
        let is_dm = new_message.guild_id.is_none();
        let explicitly_mentioned = new_message.mentions_user_id(bot_id)
            && contains_bot_mention(&new_message.content, bot_id);
        let replied_to_bot = is_reply_to_bot(
            new_message
                .referenced_message
                .as_deref()
                .map(|referenced| referenced.author.id),
            bot_id,
        );
        let author = platform_user(new_message);

        if !should_respond(
            new_message.author.bot,
            is_dm,
            new_message.author.id.get() == framework.user_data.bot_owner_id,
            framework.user_data.dm_allow_all_users,
            explicitly_mentioned,
            replied_to_bot,
        ) {
            return Ok(());
        }

        let context = DiscordConversation::new(ctx, new_message, bot_id);
        let images = match crate::image::download_message_images(
            &new_message.attachments,
            &new_message.content,
        )
        .await
        {
            Ok(images) => images,
            Err(error) => {
                tracing::warn!(
                    error = ?error,
                    conversation_id = %new_message.channel_id,
                    message_id = %new_message.id,
                    "failed to download message images"
                );
                context.send_text(IMAGE_INPUT_ERROR_REPLY).await?;
                return Ok(());
            }
        };
        let has_images = !images.is_empty();
        let message = IncomingMessage::new(
            author,
            strip_bot_mention(&new_message.content, bot_id),
            new_message.channel_id.to_string(),
            new_message.id.to_string(),
        )
        .with_images(images)
        .with_empty_prompt(if has_images {
            EMPTY_IMAGE_PROMPT
        } else if is_dm {
            EMPTY_DM_PROMPT
        } else {
            EMPTY_MESSAGE_PROMPT
        });

        framework
            .user_data
            .bot
            .respond_to_message(&context, message)
            .await;
    }

    Ok(())
}

struct DiscordConversation {
    ctx: Context,
    source: Message,
    bot_id: UserId,
}

impl DiscordConversation {
    fn new(ctx: &Context, source: &Message, bot_id: UserId) -> Self {
        Self {
            ctx: ctx.clone(),
            source: source.clone(),
            bot_id,
        }
    }

    async fn load_history(&self, request: HistoryRequest) -> Result<Vec<HistoryMessage>> {
        if request.message_count == 0 {
            return Ok(Vec::new());
        }

        let builder = GetMessages::new()
            .before(self.source.id)
            .limit(request.message_count);
        let mut messages = self
            .source
            .channel_id
            .messages(&self.ctx.http, builder)
            .await
            .context("Discord message history request failed")?;
        messages.reverse();

        Ok(messages
            .into_iter()
            .filter(|message| {
                is_within_context_timeout(
                    &message.timestamp,
                    &self.source.timestamp,
                    request.timeout,
                )
            })
            .filter_map(|message| {
                if message.author.id == self.bot_id {
                    return nonempty(&message.content)
                        .map(|content| HistoryMessage::Assistant(content.to_owned()));
                }

                if message.author.bot {
                    return None;
                }

                let content = message.content_safe(&self.ctx.cache);
                nonempty(&content).map(|content| HistoryMessage::User {
                    author: platform_user(&message),
                    content: content.to_owned(),
                })
            })
            .collect())
    }

    async fn send_text(&self, content: &str) -> serenity::Result<()> {
        for (index, chunk) in split_message(content, DISCORD_MESSAGE_LIMIT)
            .into_iter()
            .enumerate()
        {
            let mut builder = CreateMessage::new()
                .content(chunk)
                .allowed_mentions(no_allowed_mentions());

            if index == 0 {
                builder = builder.reference_message(&self.source);
            }

            self.source
                .channel_id
                .send_message(&self.ctx.http, builder)
                .await?;
        }

        Ok(())
    }
}

#[async_trait]
impl ConversationContext for DiscordConversation {
    async fn start_typing(&self) -> Result<Box<dyn TypingIndicator>> {
        Ok(Box::new(DiscordTyping {
            _typing: Typing::start(self.ctx.http.clone(), self.source.channel_id),
        }))
    }

    async fn load_history(&self, request: HistoryRequest) -> Result<Vec<HistoryMessage>> {
        self.load_history(request).await
    }

    async fn send_text(&self, content: &str) -> Result<()> {
        DiscordConversation::send_text(self, content).await?;
        Ok(())
    }

    async fn start_reply(&self) -> Result<Box<dyn PlatformStreamingReply>> {
        Ok(Box::new(DiscordStreamingReply::new(
            self.ctx.clone(),
            self.source.clone(),
        )))
    }
}

struct DiscordTyping {
    _typing: Typing,
}

impl TypingIndicator for DiscordTyping {}

struct DiscordStreamingReply {
    ctx: Context,
    source: Message,
    messages: Vec<Message>,
    last_update: Option<Instant>,
}

impl DiscordStreamingReply {
    fn new(ctx: Context, source: Message) -> Self {
        Self {
            ctx,
            source,
            messages: Vec::new(),
            last_update: None,
        }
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
                builder = builder.reference_message(&self.source);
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

#[async_trait]
impl PlatformStreamingReply for DiscordStreamingReply {
    async fn update(&mut self, content: &str) -> Result<()> {
        self.sync(content, false).await?;
        Ok(())
    }

    async fn finish(&mut self, content: &str) -> Result<()> {
        self.sync(content, true).await?;
        Ok(())
    }
}

fn no_allowed_mentions() -> CreateAllowedMentions {
    CreateAllowedMentions::new()
        .everyone(false)
        .all_users(false)
        .all_roles(false)
        .replied_user(false)
}

fn platform_user(message: &Message) -> PlatformUser {
    PlatformUser {
        id: PlatformUserId::new(DISCORD_PLATFORM, message.author.id.to_string()),
        username: message.author.name.clone(),
        display_name: author_name(message).to_owned(),
    }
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

fn should_respond(
    author_is_bot: bool,
    is_dm: bool,
    author_is_owner: bool,
    dm_allow_all_users: bool,
    explicitly_mentioned: bool,
    replied_to_bot: bool,
) -> bool {
    if author_is_bot {
        return false;
    }

    if is_dm {
        return author_is_owner || dm_allow_all_users;
    }

    explicitly_mentioned || replied_to_bot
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn responds_to_guild_mentions_and_replies_to_bot_but_not_other_messages() {
        assert!(should_respond(false, false, false, false, true, false));
        assert!(should_respond(false, false, false, false, false, true));
        assert!(should_respond(false, false, true, false, true, true));
        assert!(!should_respond(false, false, false, false, false, false));
        assert!(!should_respond(false, false, true, true, false, false));
        assert!(!should_respond(true, false, true, true, true, true));
    }

    #[test]
    fn direct_messages_default_to_the_owner_without_requiring_a_mention_or_reply() {
        assert!(should_respond(false, true, true, false, false, false));
        assert!(!should_respond(false, true, false, false, false, false));
    }

    #[test]
    fn direct_messages_reject_unauthorized_users_even_when_they_mention_or_reply_to_the_bot() {
        assert!(!should_respond(false, true, false, false, true, false));
        assert!(!should_respond(false, true, false, false, false, true));
        assert!(!should_respond(false, true, false, false, true, true));
    }

    #[test]
    fn direct_messages_can_allow_all_human_users_but_never_bots() {
        assert!(should_respond(false, true, false, true, false, false));
        assert!(!should_respond(true, true, true, true, false, false));
        assert!(!should_respond(true, true, false, true, true, true));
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
}
