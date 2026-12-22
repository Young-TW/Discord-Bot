use std::{collections::HashSet, time::Duration};

use anyhow::{bail, Result};
use futures_util::{pin_mut, TryStreamExt};

use crate::{
    ai::{AiClient, ChatMessage, PromptProfile, ReplyEvent},
    memory::UserMemoryStore,
    output::OutputConverter,
    platform::{
        ConversationContext, HistoryMessage, HistoryRequest, IncomingMessage, StreamingReply,
        UserId,
    },
    tools::{ToolRegistry, BROWSE_WEBPAGE},
};

const AI_ERROR_REPLY: &str = "抱歉，我現在有點恍神，沒辦法好好回應……請稍後再試一次。";
const MAX_TOOL_CALLS_PER_REPLY: usize = 4;
const MAX_WEB_BROWSE_CALLS_PER_REPLY: usize = 2;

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
    tools: ToolRegistry,
}

impl Bot {
    pub fn new(ai: AiClient, config: BotConfig) -> Result<Self> {
        Ok(Self {
            ai,
            config,
            output_converter: OutputConverter::default(),
            user_memory: UserMemoryStore::default(),
            tools: ToolRegistry::new()?,
        })
    }

    pub fn context_message_count(&self) -> u8 {
        self.config.context_message_count
    }

    pub fn context_message_timeout(&self) -> Duration {
        self.config.context_message_timeout
    }

    pub fn user_memory(&self) -> &UserMemoryStore {
        &self.user_memory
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
        history.push(ChatMessage::identified_user_with_images(
            target_name,
            target_id.clone(),
            prompt,
            message.images,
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

        let tools = self.tools.definitions();
        let mut working_history = history.clone();
        let mut raw_reply = String::new();
        let mut streaming_reply: Option<Box<dyn StreamingReply>> = None;
        let mut tool_call_count = 0;
        let mut web_browse_call_count = 0;

        loop {
            let deltas = self
                .ai
                .stream_reply(
                    working_history.clone(),
                    nonempty(&user_memory),
                    &prompt_profile,
                    &tools,
                )
                .await?;
            pin_mut!(deltas);
            let mut pending_tool_calls = None;

            while let Some(event) = deltas.as_mut().try_next().await? {
                match event {
                    ReplyEvent::TextDelta(delta) => {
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
                    ReplyEvent::ToolCalls(tool_calls) => {
                        pending_tool_calls = Some(tool_calls);
                    }
                }
            }

            let Some(tool_calls) = pending_tool_calls else {
                break;
            };
            if !raw_reply.trim().is_empty() {
                bail!("AI returned both text and tool calls in one reply");
            }

            tool_call_count += tool_calls.len();
            if tool_call_count > MAX_TOOL_CALLS_PER_REPLY {
                bail!("AI exceeded the tool call limit for one reply");
            }

            working_history.push(ChatMessage::assistant_tool_calls(tool_calls.clone()));
            for call in tool_calls {
                if call.function.name == BROWSE_WEBPAGE {
                    web_browse_call_count += 1;
                    if web_browse_call_count > MAX_WEB_BROWSE_CALLS_PER_REPLY {
                        tracing::warn!(
                            conversation_id = %message.conversation_id,
                            "AI exceeded the webpage browsing limit for one reply"
                        );
                        let result = serde_json::json!({
                            "error": "webpage browsing limit reached for this reply"
                        })
                        .to_string();
                        working_history.push(ChatMessage::tool_result(call.id, result));
                        continue;
                    }
                }

                tracing::info!(
                    tool = %call.function.name,
                    conversation_id = %message.conversation_id,
                    "executing AI tool"
                );
                let result = match self.tools.execute(&call).await {
                    Ok(result) => result,
                    Err(error) => {
                        tracing::warn!(
                            error = ?error,
                            tool = %call.function.name,
                            "AI tool execution failed"
                        );
                        serde_json::json!({ "error": error.to_string() }).to_string()
                    }
                };
                working_history.push(ChatMessage::tool_result(call.id, result));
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
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
    };

    use super::*;
    use crate::{
        config::AiConfig,
        platform::{IncomingImage, TypingIndicator, User},
    };

    #[derive(Default)]
    struct TestConversation {
        sent: Mutex<Vec<String>>,
        replies: Arc<Mutex<Vec<String>>>,
    }

    struct TestTyping;

    impl TypingIndicator for TestTyping {}

    struct TestStreamingReply {
        replies: Arc<Mutex<Vec<String>>>,
    }

    impl TestStreamingReply {
        fn record(&mut self, content: &str) {
            *self.replies.lock().unwrap() = vec![content.to_owned()];
        }
    }

    #[async_trait]
    impl StreamingReply for TestStreamingReply {
        async fn update(&mut self, content: &str) -> Result<()> {
            self.record(content);
            Ok(())
        }

        async fn finish(&mut self, content: &str) -> Result<()> {
            self.record(content);
            Ok(())
        }
    }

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
            Ok(Box::new(TestStreamingReply {
                replies: Arc::clone(&self.replies),
            }))
        }
    }

    async fn read_json_request(stream: &mut TcpStream) -> serde_json::Value {
        let mut request = Vec::new();
        let (header_end, content_length) = loop {
            if let Some(header_end) = request
                .windows(4)
                .position(|window| window == b"\r\n\r\n")
                .map(|position| position + 4)
            {
                let headers = String::from_utf8(request[..header_end].to_vec()).unwrap();
                let content_length = headers
                    .lines()
                    .filter_map(|line| line.split_once(':'))
                    .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                    .map(|(_, value)| value.trim().parse::<usize>().unwrap())
                    .unwrap();
                break (header_end, content_length);
            }

            let mut chunk = [0; 4096];
            let count = stream.read(&mut chunk).await.unwrap();
            assert!(count > 0, "connection closed before request headers");
            request.extend_from_slice(&chunk[..count]);
        };

        while request.len() < header_end + content_length {
            let mut chunk = [0; 4096];
            let count = stream.read(&mut chunk).await.unwrap();
            assert!(count > 0, "connection closed before request body");
            request.extend_from_slice(&chunk[..count]);
        }
        serde_json::from_slice(&request[header_end..header_end + content_length]).unwrap()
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
        assert_eq!(history[0].content.as_text(), Some("Alice: 你好"));
        assert_eq!(history[1].content.as_text(), Some("收到"));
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
            tools: ToolRegistry::new().unwrap(),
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

    #[tokio::test]
    async fn image_only_messages_use_the_image_prompt_and_multimodal_request() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let request = read_json_request(&mut stream).await;
            stream
                .write_all(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {\"choices\":[{\"delta\":{\"content\":\"看到了。\"}}]}\n\ndata: [DONE]\n\n"
                        .as_bytes(),
                )
                .await
                .unwrap();
            request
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
                    .join(format!("bot-image-test-{}", std::process::id())),
            ),
            tools: ToolRegistry::new().unwrap(),
        };
        let context = TestConversation::default();
        let message = IncomingMessage::new(
            User {
                id: user_id,
                username: "test-user".to_owned(),
                display_name: "Test User".to_owned(),
            },
            "",
            "room-1",
            "event-1",
        )
        .with_empty_prompt("請描述這張圖片。")
        .with_images(vec![IncomingImage {
            media_type: "image/png".to_owned(),
            bytes: vec![0, 1, 2, 253],
        }]);

        bot.respond_to_message(&context, message).await;

        let request = server.await.unwrap();
        let messages = request["messages"].as_array().unwrap();
        let user_message = messages
            .iter()
            .rev()
            .find(|message| message["role"] == "user")
            .unwrap();
        assert_eq!(
            user_message["content"],
            serde_json::json!([
                {
                    "type": "image_url",
                    "image_url": {"url": "data:image/png;base64,AAEC/Q=="}
                },
                {"type": "text", "text": "Test User: 請描述這張圖片。"}
            ])
        );
        assert_eq!(
            context.replies.lock().unwrap().clone(),
            vec!["看到了。".to_owned()]
        );
        assert!(context.sent.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn tool_calls_are_executed_and_returned_before_the_final_reply() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let tool_chunk = serde_json::json!({
                "choices": [{
                    "delta": {
                        "content": null,
                        "tool_calls": [{
                            "index": 0,
                            "id": "call-time",
                            "type": "function",
                            "function": {
                                "name": "get_current_time",
                                "arguments": "{}"
                            }
                        }]
                    },
                    "finish_reason": "tool_calls"
                }]
            });
            let final_chunk = serde_json::json!({
                "choices": [{"delta": {"content": "現在是台灣時間午夜。"}}]
            });
            let responses = [
                format!("data: {tool_chunk}\n\ndata: [DONE]\n\n"),
                format!("data: {final_chunk}\n\ndata: [DONE]\n\n"),
            ];
            let mut requests = Vec::new();

            for response in responses {
                let (mut stream, _) = listener.accept().await.unwrap();
                requests.push(read_json_request(&mut stream).await);
                let headers = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    response.len()
                );
                stream.write_all(headers.as_bytes()).await.unwrap();
                stream.write_all(response.as_bytes()).await.unwrap();
            }
            requests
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
                    .join(format!("bot-tool-test-{}", std::process::id())),
            ),
            tools: ToolRegistry::new().unwrap(),
        };
        let context = TestConversation::default();
        let message = IncomingMessage::new(
            User {
                id: user_id,
                username: "test-user".to_owned(),
                display_name: "Test User".to_owned(),
            },
            // Avoid the separate memory-update request in this two-response test.
            "",
            "room-1",
            "event-1",
        );

        bot.respond_to_message(&context, message).await;

        let requests = server.await.unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0]["tool_choice"], "auto");
        assert_eq!(
            requests[0]["tools"][0]["function"]["name"],
            "get_current_time"
        );

        let messages = requests[1]["messages"].as_array().unwrap();
        let assistant = messages
            .iter()
            .find(|message| message["role"] == "assistant")
            .unwrap();
        assert_eq!(assistant["tool_calls"][0]["id"], "call-time");
        assert_eq!(
            assistant["tool_calls"][0]["function"]["name"],
            "get_current_time"
        );

        let tool_message = messages
            .iter()
            .find(|message| message["role"] == "tool")
            .unwrap();
        assert_eq!(tool_message["tool_call_id"], "call-time");
        let result: serde_json::Value =
            serde_json::from_str(tool_message["content"].as_str().unwrap()).unwrap();
        assert_eq!(result["timezone"], "Asia/Taipei");
        assert_eq!(result["utc_offset"], "+08:00");
        let time = result["time"].as_str().unwrap();
        assert_eq!(time.len(), 8);
        assert_eq!(&time[2..3], ":");
        assert_eq!(&time[5..6], ":");
        assert!(time[..2].parse::<u8>().unwrap() < 24);

        assert!(context.sent.lock().unwrap().is_empty());
        assert_eq!(
            context.replies.lock().unwrap().clone(),
            vec!["現在是臺灣時間午夜。".to_owned()]
        );
    }
}
