use anyhow::{anyhow, bail, Context, Result};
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

    pub async fn generate_reply(&self, history: Vec<ChatMessage>) -> Result<String> {
        let mut messages = Vec::with_capacity(history.len() + 1);
        messages.push(ChatMessage {
            role: Role::System,
            content: self.system_prompt(),
        });
        messages.extend(history);

        let request = ChatCompletionRequest {
            model: &self.model,
            messages: &messages,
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

        let completion = response
            .json::<ChatCompletionResponse>()
            .await
            .context("failed to decode AI API response")?;

        completion
            .choices
            .into_iter()
            .next()
            .and_then(|choice| choice.message.content)
            .map(|content| content.trim().to_owned())
            .filter(|content| !content.is_empty())
            .ok_or_else(|| anyhow!("AI API returned no text content"))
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
}

#[derive(Debug, Deserialize)]
struct ChatCompletionResponse {
    choices: Vec<Choice>,
}

#[derive(Debug, Deserialize)]
struct Choice {
    message: ResponseMessage,
}

#[derive(Debug, Deserialize)]
struct ResponseMessage {
    content: Option<String>,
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
    fn response_accepts_regular_chat_completion_content() {
        let response: ChatCompletionResponse = serde_json::from_str(
            r#"{"choices":[{"message":{"role":"assistant","content":"你好"}}]}"#,
        )
        .unwrap();

        assert_eq!(response.choices[0].message.content.as_deref(), Some("你好"));
    }

    #[test]
    fn response_accepts_null_content() {
        let response: ChatCompletionResponse = serde_json::from_str(
            r#"{"choices":[{"message":{"role":"assistant","content":null}}]}"#,
        )
        .unwrap();

        assert_eq!(response.choices[0].message.content, None);
    }
}
