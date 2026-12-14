use std::{env, fs, path::PathBuf, time::Duration};

use anyhow::{bail, Context, Result};

pub const DEFAULT_OPENAI_BASE_URL: &str = "https://api.openai.com/v1";

pub struct Config {
    pub ai: AiConfig,
    pub persona_path: PathBuf,
    pub context_message_count: u8,
    pub context_message_timeout: Duration,
}

pub struct DiscordConfig {
    pub token: String,
    pub bot_owner_id: u64,
    pub dm_allow_all_users: bool,
}

pub struct AiConfig {
    pub api_key: String,
    pub base_url: String,
    pub model: String,
    pub persona: String,
    pub request_timeout: Duration,
}

impl DiscordConfig {
    pub fn load() -> Result<Self> {
        let token = required_env("DISCORD_TOKEN")?;
        let bot_owner_id = required_env("BOT_OWNER_DISCORD_ID")?
            .parse::<u64>()
            .context("BOT_OWNER_DISCORD_ID must be a valid Discord user ID")?;
        if bot_owner_id == 0 {
            bail!("BOT_OWNER_DISCORD_ID must be greater than 0");
        }
        let dm_allow_all_users = parse_env("DM_ALLOW_ALL_USERS", false)?;
        Ok(Self {
            token,
            bot_owner_id,
            dm_allow_all_users,
        })
    }
}

impl Config {
    pub fn load() -> Result<Self> {
        let api_key = required_env("OPENAI_API_KEY")?;
        let model = required_env("OPENAI_MODEL")?;
        let base_url =
            env::var("OPENAI_BASE_URL").unwrap_or_else(|_| DEFAULT_OPENAI_BASE_URL.to_owned());
        let base_url = base_url.trim().trim_end_matches('/').to_owned();

        if base_url.is_empty() {
            bail!("OPENAI_BASE_URL must not be empty");
        }

        let persona_path = match env::var("PERSONA_FILE") {
            Ok(path) if path.trim().is_empty() => bail!("PERSONA_FILE must not be empty"),
            Ok(path) => PathBuf::from(path),
            Err(env::VarError::NotPresent) => default_persona_path(),
            Err(error) => return Err(error).context("failed to read PERSONA_FILE"),
        };
        let persona = match fs::read_to_string(&persona_path) {
            Ok(persona) => persona.trim().to_owned(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("failed to read persona file {}", persona_path.display())
                });
            }
        };

        let context_message_count = parse_env("CONTEXT_MESSAGE_COUNT", 20_u8)?;
        if context_message_count > 100 {
            bail!("CONTEXT_MESSAGE_COUNT must be between 0 and 100");
        }

        let context_message_timeout_seconds =
            parse_env("CONTEXT_MESSAGE_TIMEOUT_SECONDS", 300_u64)?;
        if context_message_timeout_seconds == 0 {
            bail!("CONTEXT_MESSAGE_TIMEOUT_SECONDS must be greater than 0");
        }

        let timeout_seconds = parse_env("AI_REQUEST_TIMEOUT_SECONDS", 60_u64)?;
        if timeout_seconds == 0 {
            bail!("AI_REQUEST_TIMEOUT_SECONDS must be greater than 0");
        }

        Ok(Self {
            persona_path,
            ai: AiConfig {
                api_key,
                base_url,
                model,
                persona,
                request_timeout: Duration::from_secs(timeout_seconds),
            },
            context_message_count,
            context_message_timeout: Duration::from_secs(context_message_timeout_seconds),
        })
    }
}

fn default_persona_path() -> PathBuf {
    preferred_persona_path(
        PathBuf::from("persona.md").is_file(),
        PathBuf::from("persona.txt").is_file(),
    )
}

fn preferred_persona_path(markdown_exists: bool, text_exists: bool) -> PathBuf {
    if markdown_exists || !text_exists {
        PathBuf::from("persona.md")
    } else {
        PathBuf::from("persona.txt")
    }
}

fn required_env(name: &str) -> Result<String> {
    let value = env::var(name)
        .with_context(|| format!("missing required environment variable {name}"))?
        .trim()
        .to_owned();

    if value.is_empty() {
        bail!("{name} must not be empty");
    }

    Ok(value)
}

fn parse_env<T>(name: &str, default: T) -> Result<T>
where
    T: std::str::FromStr,
    T::Err: std::error::Error + Send + Sync + 'static,
{
    parse_env_value(name, env::var(name), default)
}

fn parse_env_value<T>(name: &str, value: Result<String, env::VarError>, default: T) -> Result<T>
where
    T: std::str::FromStr,
    T::Err: std::error::Error + Send + Sync + 'static,
{
    match value {
        Ok(value) => value
            .parse()
            .with_context(|| format!("invalid value for {name}")),
        Err(env::VarError::NotPresent) => Ok(default),
        Err(error) => Err(error).with_context(|| format!("failed to read {name}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefers_markdown_persona_and_falls_back_to_text() {
        assert_eq!(
            preferred_persona_path(true, true),
            PathBuf::from("persona.md"),
            "Markdown must win when both formats are available"
        );
        assert_eq!(
            preferred_persona_path(false, true),
            PathBuf::from("persona.txt")
        );
        assert_eq!(
            preferred_persona_path(false, false),
            PathBuf::from("persona.md"),
            "A deleted or first-time persona should be recreated as Markdown"
        );
    }

    #[test]
    fn direct_messages_default_to_owner_only_and_support_explicit_access_values() {
        assert!(
            !parse_env_value("DM_ALLOW_ALL_USERS", Err(env::VarError::NotPresent), false).unwrap()
        );
        assert!(parse_env_value("DM_ALLOW_ALL_USERS", Ok("true".to_owned()), false).unwrap());
        assert!(!parse_env_value("DM_ALLOW_ALL_USERS", Ok("false".to_owned()), false).unwrap());
    }

    #[test]
    fn invalid_direct_message_access_values_are_rejected() {
        let error = parse_env_value::<bool>("DM_ALLOW_ALL_USERS", Ok("everyone".to_owned()), false)
            .unwrap_err();

        assert_eq!(error.to_string(), "invalid value for DM_ALLOW_ALL_USERS");
    }
}
