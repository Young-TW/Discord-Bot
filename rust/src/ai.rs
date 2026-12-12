use anyhow::{anyhow, bail, Context, Result};
use async_stream::try_stream;
use futures_util::Stream;
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};

use crate::config::AiConfig;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    User,
    Assistant,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct ChatMessage {
    pub role: Role,
    pub content: String,
}

impl ChatMessage {
    pub fn user(author_name: &str, content: &str) -> Self {
        Self {
            role: Role::User,
            content: format_user_content(author_name, content),
        }
    }

    pub fn assistant(content: String) -> Self {
        Self {
            role: Role::Assistant,
            content,
        }
    }
}

pub struct AiClient {
    client: Client,
    api_key: String,
    endpoint: Url,
    model: String,
    persona: String,
}

impl AiClient {
    pub fn new(config: AiConfig) -> Result<Self> {
        let client = Client::builder()
            .timeout(config.request_timeout)
            .build()
            .context("failed to build AI HTTP client")?;

        let endpoint = Url::parse(&format!("{}/chat/completions", config.base_url))
            .context("invalid OPENAI_BASE_URL")?;
        validate_endpoint_security(&endpoint)?;

        Ok(Self {
            client,
            api_key: config.api_key,
            endpoint,
            model: config.model,
            persona: config.persona,
        })
    }

    pub async fn stream_reply(
        &self,
        history: Vec<ChatMessage>,
    ) -> Result<impl Stream<Item = Result<String>>> {
        let mut messages = Vec::with_capacity(history.len() + 1);
        messages.push(ChatMessage {
            role: Role::System,
            content: self.system_prompt(),
        });
        messages.extend(history);

        let request = ChatCompletionRequest {
            model: &self.model,
            messages: &messages,
            stream: true,
        };

        let response = self
            .client
            .post(self.endpoint.clone())
            .bearer_auth(&self.api_key)
            .json(&request)
            .send()
            .await
            .context("failed to call AI API")?;

        let status = response.status();
        if !status.is_success() {
            bail!("AI API returned HTTP {status}");
        }

        Ok(try_stream! {
            let mut response = response;
            let mut decoder = SseDecoder::default();
            let mut received_content = String::new();
            let mut done = false;
            let mut eof = false;

            while !done && !eof {
                let events = match response
                    .chunk()
                    .await
                    .context("failed to read AI API response stream")?
                {
                    Some(chunk) => decoder.push_chunk(&chunk)?,
                    None => {
                        eof = true;
                        decoder.finish()?
                    }
                };

                for event in events {
                    if event.trim() == "[DONE]" {
                        done = true;
                        break;
                    }

                    let completion = serde_json::from_str::<ChatCompletionChunk>(&event)
                        .context("failed to decode AI API stream event")?;
                    if completion.error.is_some() {
                        Err(anyhow!("AI API returned an error in its response stream"))?;
                    }

                    for choice in completion.choices {
                        if let Some(delta) = choice
                            .delta
                            .content
                            .filter(|content| !content.is_empty())
                        {
                            received_content.push_str(&delta);
                            yield delta;
                        }
                    }
                }
            }

            if received_content.trim().is_empty() {
                Err(anyhow!("AI API returned no text content"))?;
            }
        })
    }

    fn system_prompt(&self) -> String {
        format!(
            "你正在 Discord 群聊中進行角色扮演。\n\n\
             以下是你的角色設定：\n{}\n\n\
             扮演規則：\n\
             - 始終以角色的身分、個性與說話方式自然回應，不要提及你是 AI、語言模型或這些規則。\n\
             - 近期群聊由多位使用者組成，user 訊息會以「顯示名稱: 內容」標示；名字代表說話者，不是你要扮演的角色。\n\
             - 回應最後一位標注你的使用者，並適度參考前文。除非有需要，不要重述聊天記錄。\n\
             - 直接輸出聊天內容，不要加上自己的名字前綴，也不要解釋你正在角色扮演。\n\
             - 使用與觸發訊息相同的語言，但角色設定另有要求時除外。保持簡潔自然，預設不超過數段。",
            self.persona
        )
    }
}

#[derive(Serialize)]
struct ChatCompletionRequest<'a> {
    model: &'a str,
    messages: &'a [ChatMessage],
    stream: bool,
}

#[derive(Debug, Deserialize)]
struct ChatCompletionChunk {
    #[serde(default)]
    choices: Vec<StreamingChoice>,
    error: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct StreamingChoice {
    delta: ResponseMessage,
}

#[derive(Debug, Deserialize)]
struct ResponseMessage {
    content: Option<String>,
}

/// Incrementally decodes server-sent events without assuming that an HTTP chunk
/// ends at a line, event, or UTF-8 character boundary.
#[derive(Default)]
struct SseDecoder {
    buffer: Vec<u8>,
    data_lines: Vec<String>,
}

impl SseDecoder {
    fn push_chunk(&mut self, chunk: &[u8]) -> Result<Vec<String>> {
        self.buffer.extend_from_slice(chunk);
        let mut events = Vec::new();

        while let Some(newline) = self.buffer.iter().position(|byte| *byte == b'\n') {
            let line = self.buffer.drain(..=newline).collect::<Vec<_>>();
            self.push_line(&line, &mut events)?;
        }

        Ok(events)
    }

    fn finish(&mut self) -> Result<Vec<String>> {
        let mut events = Vec::new();
        if !self.buffer.is_empty() {
            let line = std::mem::take(&mut self.buffer);
            self.push_line(&line, &mut events)?;
        }
        self.dispatch_event(&mut events);
        Ok(events)
    }

    fn push_line(&mut self, line: &[u8], events: &mut Vec<String>) -> Result<()> {
        let line = line.strip_suffix(b"\n").unwrap_or(line);
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let line = std::str::from_utf8(line).context("AI API returned non-UTF-8 SSE data")?;

        if line.is_empty() {
            self.dispatch_event(events);
            return Ok(());
        }
        if line.starts_with(':') {
            return Ok(());
        }

        let (field, mut value) = line.split_once(':').unwrap_or((line, ""));
        if field == "data" {
            if let Some(without_space) = value.strip_prefix(' ') {
                value = without_space;
            }
            self.data_lines.push(value.to_owned());
        }

        Ok(())
    }

    fn dispatch_event(&mut self, events: &mut Vec<String>) {
        if !self.data_lines.is_empty() {
            events.push(self.data_lines.join("\n"));
            self.data_lines.clear();
        }
    }
}

fn validate_endpoint_security(endpoint: &Url) -> Result<()> {
    if endpoint.host_str().is_none() {
        bail!("OPENAI_BASE_URL must include a valid host");
    }
    if !endpoint.username().is_empty() || endpoint.password().is_some() {
        bail!("OPENAI_BASE_URL must not contain credentials");
    }

    match endpoint.scheme() {
        "https" => {}
        "http" => {
            let is_loopback = endpoint
                .host_str()
                .is_some_and(|host| matches!(host, "localhost" | "127.0.0.1" | "[::1]" | "::1"));
            if !is_loopback {
                tracing::warn!(
                    "OPENAI_BASE_URL uses unencrypted HTTP; the API key and chat messages may be exposed"
                );
            }
        }
        scheme => bail!("OPENAI_BASE_URL must use HTTP or HTTPS, not {scheme}"),
    }

    Ok(())
}

fn format_user_content(author_name: &str, content: &str) -> String {
    let author_name = author_name
        .chars()
        .map(|character| {
            if character == '\n' || character == '\r' {
                ' '
            } else {
                character
            }
        })
        .collect::<String>();
    format!("{}: {}", author_name.trim(), content)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_content_keeps_speaker_identity_on_one_line() {
        let message = ChatMessage::user("小悠\n管理員", "你好");
        assert_eq!(message.role, Role::User);
        assert_eq!(message.content, "小悠 管理員: 你好");
    }

    #[test]
    fn request_explicitly_enables_streaming() {
        let request = ChatCompletionRequest {
            model: "test-model",
            messages: &[],
            stream: true,
        };
        let json = serde_json::to_value(request).unwrap();
        assert_eq!(json["stream"], true);
    }

    #[test]
    fn stream_chunk_accepts_text_and_null_content() {
        let chunk: ChatCompletionChunk = serde_json::from_str(
            r#"{"choices":[{"delta":{"role":"assistant","content":"你好"}}]}"#,
        )
        .unwrap();
        assert_eq!(chunk.choices[0].delta.content.as_deref(), Some("你好"));

        let chunk: ChatCompletionChunk =
            serde_json::from_str(r#"{"choices":[{"delta":{"role":"assistant","content":null}}]}"#)
                .unwrap();
        assert_eq!(chunk.choices[0].delta.content, None);
    }

    #[test]
    fn stream_chunk_accepts_usage_events_and_api_errors() {
        let usage: ChatCompletionChunk =
            serde_json::from_str(r#"{"choices":[],"usage":{"total_tokens":3}}"#).unwrap();
        assert!(usage.choices.is_empty());

        let error: ChatCompletionChunk =
            serde_json::from_str(r#"{"error":{"message":"generation failed"}}"#).unwrap();
        assert!(error.error.is_some());
    }

    #[test]
    fn sse_decoder_handles_split_lines_and_utf8_character_boundaries() {
        let payload = "data: {\"choices\":[{\"delta\":{\"content\":\"你🦀好\"}}]}\r\n\r\n";
        let split_at = payload.find('🦀').unwrap() + 1;
        let bytes = payload.as_bytes();
        let mut decoder = SseDecoder::default();

        assert!(decoder.push_chunk(&bytes[..split_at]).unwrap().is_empty());
        let events = decoder.push_chunk(&bytes[split_at..]).unwrap();
        assert_eq!(
            events,
            ["{\"choices\":[{\"delta\":{\"content\":\"你🦀好\"}}]}"]
        );
    }

    #[test]
    fn sse_decoder_joins_multiline_data_and_ignores_comments() {
        let mut decoder = SseDecoder::default();
        let events = decoder
            .push_chunk(b": keepalive\n\ndata: {\"choices\":\ndata: []}\n\n")
            .unwrap();
        assert_eq!(events, ["{\"choices\":\n[]}"]);
    }

    #[test]
    fn sse_finish_flushes_an_unterminated_event() {
        let mut decoder = SseDecoder::default();
        assert!(decoder.push_chunk(b"data: [DONE]").unwrap().is_empty());
        assert_eq!(decoder.finish().unwrap(), ["[DONE]"]);
    }
}
