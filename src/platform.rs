use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};

/// A stable account ID, namespaced by its community platform.
///
/// Platform adapters own the format of `id`; the conversation core treats it as opaque text.
#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
pub struct UserId {
    platform: String,
    id: String,
}

impl UserId {
    pub fn new(platform: impl Into<String>, id: impl Into<String>) -> Self {
        Self {
            platform: platform.into(),
            id: id.into(),
        }
    }

    pub fn platform(&self) -> &str {
        &self.platform
    }

    pub fn as_str(&self) -> &str {
        &self.id
    }
}

impl std::fmt::Display for UserId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}:{}", self.platform, self.id)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct User {
    pub id: UserId,
    pub username: String,
    pub display_name: String,
}

/// An image already downloaded and validated by a platform adapter.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IncomingImage {
    pub media_type: String,
    pub bytes: Vec<u8>,
}

/// A message already accepted by an adapter's platform-specific trigger rules.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IncomingMessage {
    pub author: User,
    pub content: String,
    pub conversation_id: String,
    pub message_id: String,
    pub images: Vec<IncomingImage>,
    /// Model-only context used when a call contains no user text.
    pub empty_prompt: String,
}

impl IncomingMessage {
    pub fn new(
        author: User,
        content: impl Into<String>,
        conversation_id: impl Into<String>,
        message_id: impl Into<String>,
    ) -> Self {
        Self {
            author,
            content: content.into(),
            conversation_id: conversation_id.into(),
            message_id: message_id.into(),
            images: Vec::new(),
            empty_prompt: "（使用者剛才呼叫你，但訊息沒有其他文字。請以角色身分自然地回應。）"
                .to_owned(),
        }
    }

    pub fn with_images(mut self, images: Vec<IncomingImage>) -> Self {
        self.images = images;
        self
    }

    pub fn with_empty_prompt(mut self, empty_prompt: impl Into<String>) -> Self {
        self.empty_prompt = empty_prompt.into();
        self
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum HistoryMessage {
    /// Text from a human participant; messages from other bots must be excluded by the adapter.
    User { author: User, content: String },
    /// Text authored by this bot, not by an arbitrary assistant or another bot account.
    Assistant(String),
}

#[derive(Clone, Copy, Debug)]
pub struct HistoryRequest {
    pub message_count: u8,
    pub timeout: Duration,
}

/// Dropping this guard must stop the adapter's typing indicator.
pub trait TypingIndicator: Send {}

/// Cumulative, platform-specific rendering of one streamed assistant reply.
///
/// An adapter can split messages, throttle edits, or buffer updates when its platform does not
/// support editing. `finish` must make the final content visible, even if it equals the last update.
#[async_trait]
pub trait StreamingReply: Send {
    async fn update(&mut self, content: &str) -> Result<()>;
    async fn finish(&mut self, content: &str) -> Result<()>;
}

/// Operations the conversation core needs for one accepted platform message.
///
/// Authentication, receiving events, mentions/replies, trigger filtering, and conversion into
/// [`IncomingMessage`] stay in the adapter because their semantics differ between platforms.
#[async_trait]
pub trait ConversationContext: Send + Sync {
    async fn start_typing(&self) -> Result<Box<dyn TypingIndicator>>;

    /// Loads at most `request.message_count` messages strictly before the triggering event.
    ///
    /// Results must be oldest-to-newest and must not repeat the incoming message. Apply the strict
    /// age cutoff `trigger_timestamp - message_timestamp < request.timeout`, exclude empty text
    /// and other bots, and map only this bot's messages to [`HistoryMessage::Assistant`]. Return an
    /// error when history is unavailable; the core will continue with the current message only.
    async fn load_history(&self, request: HistoryRequest) -> Result<Vec<HistoryMessage>>;
    async fn send_text(&self, content: &str) -> Result<()>;
    async fn start_reply(&self) -> Result<Box<dyn StreamingReply>>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_identity_is_namespaced_by_platform() {
        let discord = UserId::new("discord", "42");
        let matrix = UserId::new("matrix", "42");

        assert_ne!(discord, matrix);
        assert_eq!(discord.as_str(), "42");
        assert_eq!(matrix.platform(), "matrix");
        assert_eq!(matrix.to_string(), "matrix:42");
    }

    #[test]
    fn incoming_message_allows_adapter_specific_empty_prompt_context() {
        let author = User {
            id: UserId::new("example", "user-1"),
            username: "alice".to_owned(),
            display_name: "Alice".to_owned(),
        };
        let message = IncomingMessage::new(author, "", "room", "event")
            .with_empty_prompt("adapter-specific call context");

        assert_eq!(message.empty_prompt, "adapter-specific call context");
        assert_eq!(message.conversation_id, "room");
    }
}
