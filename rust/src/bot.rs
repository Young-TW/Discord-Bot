use std::{collections::HashSet, time::Duration};

use anyhow::Result;
use futures_util::{pin_mut, TryStreamExt};

use crate::{
    ai::{AiClient, ChatMessage, PromptProfile},
    memory::UserMemoryStore,
    output::OutputConverter,
    platform::{
        ConversationContext, HistoryMessage, HistoryRequest, IncomingMessage, StreamingReply,
        UserId,
    },
};

const AI_ERROR_REPLY: &str = "抱歉，我現在有點恍神，沒辦法好好回應……請稍後再試一次。";

pub struct BotConfig {
    pub bot_owner_ids: HashSet<UserId>,
    pub context_message_count: u8,
    pub context_message_timeout: Duration,
}

/// Platform-neutral conversation orchestration shared by community adapters.
pub struct Bot {
    ai: AiClient,
    config: BotConfig,
    output_converter: OutputConverter,
    user_memory: UserMemoryStore,
}

impl Bot {
    pub fn new(ai: AiClient, config: BotConfig) -> Self {
        Self {
            ai,
            config,
            output_converter: OutputConverter::default(),
            user_memory: UserMemoryStore::default(),
        }
    }

    pub fn context_message_count(&self) -> u8 {
        self.config.context_message_count
    }

    pub fn context_message_timeout(&self) -> Duration {
        self.config.context_message_timeout
    }

    /// Handles one activated message, including one best-effort user-facing error fallback.
    pub async fn respond_to_message(
        &self,
        context: &dyn ConversationContext,
        message: IncomingMessage,
    ) {
        let conversation_id = message.conversation_id.clone();
        let message_id = message.message_id.clone();
        if let Err(error) = self.try_respond_to_message(context, message).await {
            tracing::error!(
                error = ?error,
                %conversation_id,
                %message_id,
                "failed to respond to message"
            );

            if let Err(send_error) = context.send_text(AI_ERROR_REPLY).await {
                tracing::warn!(error = ?send_error, "failed to send AI error reply");
            }
        }
    }

    async fn try_respond_to_message(
        &self,
        context: &dyn ConversationContext,
        message: IncomingMessage,
    ) -> Result<()> {
        let prompt = message.content.trim();
        let prompt_profile = PromptProfile::for_user(&message.author.id);
        if should_filter_non_owner(&message.author.id, &self.config.bot_owner_ids, prompt) {
            match self
                .ai
                .should_use_unknown_reply(prompt, &prompt_profile)
                .await
            {
                Ok(true) => {
                    let _typing = context.start_typing().await?;
                    let reply = self.ai.unknown_topic_reply(prompt, &prompt_profile).await?;
                    let reply = self.output_converter.to_taiwan_traditional(&reply)?;
                    context.send_text(&reply).await?;
                    return Ok(());
                }
                Ok(false) => {}
                Err(error) => {
                    tracing::warn!(
                        error = ?error,
                        user_id = %message.author.id,
                        "failed to filter non-owner message; using normal reply flow"
                    );
                }
            }
        }

        // Keep the platform indicator alive until the first text is sent.
        let mut typing = Some(context.start_typing().await?);

        let mut history = match self.load_history(context).await {
            Ok(history) => history,
            Err(error) => {
                tracing::warn!(
                    error = ?error,
                    conversation_id = %message.conversation_id,
                    "failed to load conversation history; responding with current message only"
                );
                Vec::new()
            }
        };

        let should_update_memory = !prompt.is_empty();
        let prompt = if prompt.is_empty() {
            message.empty_prompt.as_str()
        } else {
            prompt
        };
        let target_id = &message.author.id;
        let target_name = &message.author.display_name;
        history.push(ChatMessage::identified_user(
            target_name,
            target_id.clone(),
            prompt,
        ));

        let user_memory = match self
            .user_memory
            .load(target_id, &message.author.username)
            .await
        {
            Ok(memory) => memory,
            Err(error) => {
                tracing::warn!(
                    error = ?error,
                    user_id = %target_id,
                    "failed to load user memory; responding without it"
                );
                String::new()
            }
        };

        let deltas = self
            .ai
            .stream_reply(history.clone(), nonempty(&user_memory), &prompt_profile)
            .await?;
        pin_mut!(deltas);

        let mut raw_reply = String::new();
        let mut streaming_reply: Option<Box<dyn StreamingReply>> = None;

        while let Some(delta) = deltas.as_mut().try_next().await? {
            raw_reply.push_str(&delta);
            let reply = self.output_converter.to_taiwan_traditional(&raw_reply)?;
            if reply.trim().is_empty() {
                continue;
            }

            if let Some(streaming_reply) = streaming_reply.as_mut() {
                streaming_reply.update(&reply).await?;
            } else {
                let mut new_reply = context.start_reply().await?;
                new_reply.update(&reply).await?;
                streaming_reply = Some(new_reply);
                typing.take();
            }
        }

        if let Some(streaming_reply) = streaming_reply.as_mut() {
            let reply = self.output_converter.to_taiwan_traditional(&raw_reply)?;
            streaming_reply.finish(&reply).await?;
        }
        typing.take();

        if should_update_memory {
            history.push(ChatMessage::assistant(raw_reply));
            if let Err(error) = self
                .update_user_memory(target_id, &message.author.username, target_name, &history)
                .await
            {
                tracing::warn!(
                    error = ?error,
                    user_id = %target_id,
                    "failed to update user memory"
                );
            }
        }

        Ok(())
    }

    async fn load_history(&self, context: &dyn ConversationContext) -> Result<Vec<ChatMessage>> {
        if self.config.context_message_count == 0 {
            return Ok(Vec::new());
        }

        let history = context
            .load_history(HistoryRequest {
                message_count: self.config.context_message_count,
                timeout: self.config.context_message_timeout,
            })
            .await?;
        Ok(normalize_history(history))
    }

    async fn update_user_memory(
        &self,
        target_id: &UserId,
        username: &str,
        target_name: &str,
        history: &[ChatMessage],
    ) -> Result<()> {
        // Reload while holding this user's lock so simultaneous triggers cannot overwrite each other.
        let _guard = self.user_memory.lock(target_id).await;
        let current_memory = self.user_memory.load(target_id, username).await?;
        if let Some(updated_memory) = self
            .ai
            .update_user_memory(target_id, target_name, history, &current_memory)
            .await?
        {
            self.user_memory
                .save(target_id, username, &updated_memory)
                .await?;
        }
        Ok(())
    }
}

fn normalize_history(history: Vec<HistoryMessage>) -> Vec<ChatMessage> {
    history
        .into_iter()
        .filter_map(|message| match message {
            HistoryMessage::User { author, content } => nonempty(&content).map(|content| {
                ChatMessage::identified_user(&author.display_name, author.id, content)
            }),
            HistoryMessage::Assistant(content) => {
                nonempty(&content).map(|content| ChatMessage::assistant(content.to_owned()))
            }
        })
        .collect()
}

fn nonempty(content: &str) -> Option<&str> {
    let content = content.trim();
    (!content.is_empty()).then_some(content)
}

fn should_filter_non_owner(author_id: &UserId, owner_ids: &HashSet<UserId>, prompt: &str) -> bool {
    !owner_ids.contains(author_id) && !prompt.trim().is_empty()
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use async_trait::async_trait;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    use super::*;
    use crate::{
        config::AiConfig,
        platform::{TypingIndicator, User},
    };

    #[derive(Default)]
    struct TestConversation {
        sent: Mutex<Vec<String>>,
    }

    struct TestTyping;

    impl TypingIndicator for TestTyping {}

    #[async_trait]
    impl ConversationContext for TestConversation {
        async fn start_typing(&self) -> Result<Box<dyn TypingIndicator>> {
            Ok(Box::new(TestTyping))
        }

        async fn load_history(&self, _request: HistoryRequest) -> Result<Vec<HistoryMessage>> {
            unreachable!("history is disabled in this test")
        }

        async fn send_text(&self, content: &str) -> Result<()> {
            self.sent.lock().unwrap().push(content.to_owned());
            Ok(())
        }

        async fn start_reply(&self) -> Result<Box<dyn StreamingReply>> {
            unreachable!("the failed AI response must not start a streamed reply")
        }
    }

    #[test]
    fn only_nonempty_non_owner_messages_use_the_message_filter() {
        let owner_id = UserId::new("discord", "42");
        let owner_ids = HashSet::from([owner_id.clone()]);
        assert!(!should_filter_non_owner(
            &owner_id,
            &owner_ids,
            "K3s 有料嗎？"
        ));
        assert!(should_filter_non_owner(
            &UserId::new("discord", "7"),
            &owner_ids,
            "K3s 有料嗎？"
        ));
        assert!(!should_filter_non_owner(
            &UserId::new("discord", "7"),
            &owner_ids,
            "  \n "
        ));
    }

    #[test]
    fn same_native_id_on_another_platform_is_not_the_owner() {
        assert!(should_filter_non_owner(
            &UserId::new("telegram", "42"),
            &HashSet::from([UserId::new("discord", "42")]),
            "你好"
        ));
    }

    #[test]
    fn history_normalization_preserves_namespaced_speakers_and_skips_empty_text() {
        let author = User {
            id: UserId::new("matrix", "@alice:example.org"),
            username: "@alice:example.org".to_owned(),
            display_name: "Alice".to_owned(),
        };
        let history = normalize_history(vec![
            HistoryMessage::User {
                author: author.clone(),
                content: " 你好 ".to_owned(),
            },
            HistoryMessage::Assistant(" 收到 ".to_owned()),
            HistoryMessage::User {
                author,
                content: "  ".to_owned(),
            },
        ]);

        assert_eq!(history.len(), 2);
        assert_eq!(
            history[0].author_id.as_ref().unwrap(),
            &UserId::new("matrix", "@alice:example.org")
        );
        assert_eq!(history[0].content, "Alice: 你好");
        assert_eq!(history[1].content, "收到");
    }

    #[tokio::test]
    async fn response_failures_use_the_shared_platform_error_fallback() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 4096];
            assert!(stream.read(&mut request).await.unwrap() > 0);
            stream
                .write_all(
                    b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
        });

        let user_id = UserId::new("test", "user-1");
        let bot = Bot {
            ai: AiClient::new(AiConfig {
                api_key: "test-key".to_owned(),
                base_url: format!("http://{address}"),
                model: "test-model".to_owned(),
                persona: "test persona".to_owned(),
                request_timeout: Duration::from_secs(1),
            })
            .unwrap(),
            config: BotConfig {
                bot_owner_ids: HashSet::from([user_id.clone()]),
                context_message_count: 0,
                context_message_timeout: Duration::from_secs(300),
            },
            output_converter: OutputConverter::default(),
            user_memory: UserMemoryStore::new(
                std::env::temp_dir()
                    .join("opencode")
                    .join(format!("bot-fallback-test-{}", std::process::id())),
            ),
        };
        let context = TestConversation::default();
        let message = IncomingMessage::new(
            User {
                id: user_id,
                username: "test-user".to_owned(),
                display_name: "Test User".to_owned(),
            },
            "你好",
            "room-1",
            "event-1",
        );

        bot.respond_to_message(&context, message).await;

        assert_eq!(
            context.sent.into_inner().unwrap(),
            vec![AI_ERROR_REPLY.to_owned()]
        );
        server.await.unwrap();
    }
}
