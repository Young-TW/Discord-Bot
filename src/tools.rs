use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use time::OffsetDateTime;

use crate::web::WebBrowser;

pub const GET_CURRENT_TIME: &str = "get_current_time";
pub const GET_CURRENT_DATE: &str = "get_current_date";
pub const BROWSE_WEBPAGE: &str = "browse_webpage";
const TIME_ZONE: &str = "Asia/Taipei";
const UTC_OFFSET: &str = "+08:00";

#[derive(Clone, Debug, Serialize)]
pub struct ToolDefinition {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub function: FunctionDefinition,
}

#[derive(Clone, Debug, Serialize)]
pub struct FunctionDefinition {
    pub name: &'static str,
    pub description: &'static str,
    pub parameters: Value,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct ToolCall {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub function: FunctionCall,
}

impl ToolCall {
    pub fn function(id: String, name: String, arguments: String) -> Self {
        Self {
            id,
            kind: "function".to_owned(),
            function: FunctionCall { name, arguments },
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct FunctionCall {
    pub name: String,
    pub arguments: String,
}

pub struct ToolRegistry {
    browser: WebBrowser,
}

impl ToolRegistry {
    pub fn new() -> Result<Self> {
        Ok(Self {
            browser: WebBrowser::new()?,
        })
    }

    pub fn definitions(&self) -> Vec<ToolDefinition> {
        vec![
            no_argument_tool(
                GET_CURRENT_TIME,
                "Get the current time in Taiwan. Use this instead of guessing when asked about the current time. Returns 24-hour HH:mm:ss in Asia/Taipei (GMT+8).",
            ),
            no_argument_tool(
                GET_CURRENT_DATE,
                "Get the current calendar date in Taiwan. Use this instead of guessing when asked about today's date or day of the week. Returns YYYY-MM-DD and weekday in Asia/Taipei (GMT+8).",
            ),
            ToolDefinition {
                kind: "function",
                function: FunctionDefinition {
                    name: BROWSE_WEBPAGE,
                    description: "Open an exact known HTTP(S) URL, not a search engine. Returns cleaned main page text, truncated to a fixed length limit. Use only when you need to read that page.",
                    parameters: json!({
                        "type": "object",
                        "properties": {
                            "url": {
                                "type": "string",
                                "description": "Exact webpage URL to open"
                            }
                        },
                        "required": ["url"],
                        "additionalProperties": false
                    }),
                },
            },
        ]
    }

    pub async fn execute(&self, call: &ToolCall) -> Result<String> {
        if call.kind != "function" {
            bail!("unsupported tool call type: {}", call.kind);
        }

        let now = OffsetDateTime::now_utc().to_offset(taiwan_offset());
        let result = match call.function.name.as_str() {
            GET_CURRENT_TIME => {
                ensure_no_arguments(&call.function.arguments)?;
                current_time(now)
            }
            GET_CURRENT_DATE => {
                ensure_no_arguments(&call.function.arguments)?;
                current_date(now)
            }
            BROWSE_WEBPAGE => {
                let arguments: BrowseWebpageArguments =
                    serde_json::from_str(&call.function.arguments)
                        .context("browse_webpage arguments must be valid")?;
                let page = self.browser.browse(&arguments.url).await?;
                serde_json::to_value(page).context("failed to encode webpage result")?
            }
            name => bail!("unknown tool: {name}"),
        };
        serde_json::to_string(&result).context("failed to encode tool result")
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BrowseWebpageArguments {
    url: String,
}

fn no_argument_tool(name: &'static str, description: &'static str) -> ToolDefinition {
    ToolDefinition {
        kind: "function",
        function: FunctionDefinition {
            name,
            description,
            parameters: json!({
                "type": "object",
                "properties": {},
                "required": [],
                "additionalProperties": false
            }),
        },
    }
}

fn ensure_no_arguments(arguments: &str) -> Result<()> {
    let arguments: Value =
        serde_json::from_str(arguments).context("tool arguments must be valid JSON")?;
    let Some(arguments) = arguments.as_object() else {
        bail!("tool arguments must be a JSON object");
    };
    if !arguments.is_empty() {
        bail!("this tool does not accept arguments");
    }
    Ok(())
}

fn taiwan_offset() -> time::UtcOffset {
    time::UtcOffset::from_hms(8, 0, 0).expect("GMT+8 is a valid UTC offset")
}

fn current_time(now: OffsetDateTime) -> Value {
    json!({
        "time": format!("{:02}:{:02}:{:02}", now.hour(), now.minute(), now.second()),
        "timezone": TIME_ZONE,
        "utc_offset": UTC_OFFSET,
    })
}

fn current_date(now: OffsetDateTime) -> Value {
    json!({
        "date": format!("{:04}-{:02}-{:02}", now.year(), now.month() as u8, now.day()),
        "weekday": now.weekday().to_string(),
        "timezone": TIME_ZONE,
        "utc_offset": UTC_OFFSET,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // 2024-01-01 16:05:09 UTC is already midnight the next day in Taiwan.
    fn taiwan_test_time() -> OffsetDateTime {
        OffsetDateTime::from_unix_timestamp(1_704_125_109)
            .unwrap()
            .to_offset(taiwan_offset())
    }

    #[test]
    fn time_uses_taiwan_midnight_and_24_hour_format() {
        assert_eq!(
            current_time(taiwan_test_time()),
            json!({
                "time": "00:05:09",
                "timezone": "Asia/Taipei",
                "utc_offset": "+08:00",
            })
        );
    }

    #[test]
    fn date_uses_the_calendar_day_in_taiwan() {
        assert_eq!(
            current_date(taiwan_test_time()),
            json!({
                "date": "2024-01-02",
                "weekday": "Tuesday",
                "timezone": "Asia/Taipei",
                "utc_offset": "+08:00",
            })
        );
    }

    #[test]
    fn tools_have_explicit_schemas_and_browser_requires_only_a_url() {
        let definitions = ToolRegistry::new().unwrap().definitions();
        assert_eq!(definitions.len(), 3);
        for definition in &definitions {
            assert_eq!(definition.kind, "function");
            assert_eq!(definition.function.parameters["type"], "object");
            assert_eq!(
                definition.function.parameters["additionalProperties"],
                false
            );
        }

        let browser = definitions
            .iter()
            .find(|definition| definition.function.name == BROWSE_WEBPAGE)
            .unwrap();
        assert_eq!(browser.function.parameters["required"], json!(["url"]));
        assert!(browser.function.parameters["properties"]["url"].is_object());
        assert!(browser.function.parameters["properties"]["timezone"].is_null());
    }

    #[tokio::test]
    async fn time_tools_only_accept_function_calls_with_empty_object_arguments() {
        let registry = ToolRegistry::new().unwrap();
        let valid = ToolCall::function(
            "call-1".to_owned(),
            GET_CURRENT_TIME.to_owned(),
            "{}".to_owned(),
        );
        assert!(registry.execute(&valid).await.is_ok());

        for arguments in ["", "null", "{\"timezone\":\"UTC\"}", "not JSON"] {
            let call = ToolCall::function(
                "call-2".to_owned(),
                GET_CURRENT_TIME.to_owned(),
                arguments.to_owned(),
            );
            assert!(
                registry.execute(&call).await.is_err(),
                "accepted {arguments:?}"
            );
        }

        let mut wrong_type = valid;
        wrong_type.kind = "unsupported".to_owned();
        assert!(registry.execute(&wrong_type).await.is_err());
    }

    #[tokio::test]
    async fn browser_rejects_invalid_arguments_before_fetching() {
        let registry = ToolRegistry::new().unwrap();
        for arguments in [
            "",
            "null",
            "{}",
            "{\"url\":42}",
            "{\"url\":\"https://example.com\",\"query\":\"extra\"}",
            "not JSON",
        ] {
            let call = ToolCall::function(
                "call-browse".to_owned(),
                BROWSE_WEBPAGE.to_owned(),
                arguments.to_owned(),
            );
            assert!(
                registry.execute(&call).await.is_err(),
                "accepted {arguments:?}"
            );
        }

        let non_web_url = ToolCall::function(
            "call-browse".to_owned(),
            BROWSE_WEBPAGE.to_owned(),
            "{\"url\":\"file:///etc/passwd\"}".to_owned(),
        );
        assert!(registry.execute(&non_web_url).await.is_err());
    }

    #[tokio::test]
    async fn unknown_tools_are_rejected() {
        let call = ToolCall::function(
            "call-1".to_owned(),
            "delete_everything".to_owned(),
            "{}".to_owned(),
        );
        assert!(ToolRegistry::new().unwrap().execute(&call).await.is_err());
    }
}
