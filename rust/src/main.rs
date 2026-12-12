mod ai;
mod config;
mod handler;
mod memory;
mod output;

use anyhow::{Context, Result};
use poise::serenity_prelude as serenity;
use tracing_subscriber::EnvFilter;

use crate::{ai::AiClient, config::Config, memory::UserMemoryStore, output::OutputConverter};
use serenity::UserId;

type Error = anyhow::Error;
type PoiseContext<'a> = poise::Context<'a, Data, Error>;

pub struct Data {
    ai: AiClient,
    bot_owner_id: UserId,
    context_message_count: u8,
    context_message_timeout: std::time::Duration,
    output_converter: OutputConverter,
    user_memory: UserMemoryStore,
}

#[poise::command(slash_command)]
async fn ping(ctx: PoiseContext<'_>) -> Result<(), Error> {
    ctx.say("Pong!").await?;
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    match dotenvy::dotenv() {
        Ok(_) => {}
        Err(error) if error.not_found() => {}
        Err(error) => return Err(error).context("failed to load .env file"),
    }

    let config = Config::load()?;
    let data = Data {
        ai: AiClient::new(config.ai)?,
        bot_owner_id: UserId::new(config.bot_owner_id),
        context_message_count: config.context_message_count,
        context_message_timeout: config.context_message_timeout,
        output_converter: OutputConverter::default(),
        user_memory: UserMemoryStore::default(),
    };

    let framework = poise::Framework::builder()
        .options(poise::FrameworkOptions {
            commands: vec![ping()],
            // Mentions are handled as AI prompts by the event handler, not prefix commands.
            prefix_options: poise::PrefixFrameworkOptions {
                mention_as_prefix: false,
                ..Default::default()
            },
            event_handler: |framework, event| Box::pin(handler::event_handler(framework, event)),
            ..Default::default()
        })
        .setup(move |ctx, ready, framework| {
            Box::pin(async move {
                poise::builtins::register_globally(ctx, &framework.options().commands).await?;
                tracing::info!(
                    bot = %ready.user.name,
                    context_messages = data.context_message_count,
                    context_message_timeout_seconds = data.context_message_timeout.as_secs(),
                    "Discord roleplay bot is ready"
                );
                Ok(data)
            })
        })
        .build();

    let intents =
        serenity::GatewayIntents::non_privileged() | serenity::GatewayIntents::MESSAGE_CONTENT;
    let mut client = serenity::ClientBuilder::new(config.discord_token, intents)
        .framework(framework)
        .await
        .context("failed to create Discord client")?;

    client.start().await.context("Discord client stopped")
}
