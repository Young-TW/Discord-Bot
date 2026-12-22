mod ai;
mod bot;
mod commands;
mod config;
mod discord;
mod image;
mod memory;
mod output;
mod persona;
mod platform;
mod tools;
mod web;

use anyhow::{Context, Result};
use poise::serenity_prelude as serenity;
use tracing_subscriber::EnvFilter;

use crate::{
    ai::AiClient,
    bot::{Bot, BotConfig},
    config::{Config, DiscordConfig},
    persona::PersonaStore,
    platform::UserId,
};

type Error = anyhow::Error;
type PoiseContext<'a> = poise::Context<'a, Data, Error>;

struct Data {
    bot: Bot,
    persona: PersonaStore,
    bot_owner_id: u64,
    dm_allow_all_users: bool,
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

    let discord = DiscordConfig::load()?;
    let config = Config::load()?;
    let persona = PersonaStore::new(config.persona_path.clone(), config.ai.persona.clone());
    let data = Data {
        bot: Bot::new(
            AiClient::with_shared_persona(config.ai, persona.shared_contents())?,
            BotConfig {
                bot_owner_ids: std::collections::HashSet::from([UserId::new(
                    "discord",
                    discord.bot_owner_id.to_string(),
                )]),
                context_message_count: config.context_message_count,
                context_message_timeout: config.context_message_timeout,
            },
        )?,
        persona,
        bot_owner_id: discord.bot_owner_id,
        dm_allow_all_users: discord.dm_allow_all_users,
    };

    let framework = poise::Framework::builder()
        .options(poise::FrameworkOptions {
            commands: vec![ping(), commands::persona(), commands::memory()],
            owners: std::collections::HashSet::from([serenity::UserId::new(discord.bot_owner_id)]),
            // BOT_OWNER_DISCORD_ID is the only authorization source for management commands.
            initialize_owners: false,
            // Mentions are handled as AI prompts by the event handler, not prefix commands.
            prefix_options: poise::PrefixFrameworkOptions {
                mention_as_prefix: false,
                ..Default::default()
            },
            event_handler: |framework, event| Box::pin(discord::event_handler(framework, event)),
            ..Default::default()
        })
        .setup(move |ctx, ready, framework| {
            Box::pin(async move {
                poise::builtins::register_globally(ctx, &framework.options().commands).await?;
                tracing::info!(
                    bot = %ready.user.name,
                    context_messages = data.bot.context_message_count(),
                    context_message_timeout_seconds = data.bot.context_message_timeout().as_secs(),
                    dm_allow_all_users = data.dm_allow_all_users,
                    "Discord roleplay bot is ready"
                );
                Ok(data)
            })
        })
        .build();

    let intents =
        serenity::GatewayIntents::non_privileged() | serenity::GatewayIntents::MESSAGE_CONTENT;
    let mut client = serenity::ClientBuilder::new(discord.token, intents)
        .framework(framework)
        .await
        .context("failed to create Discord client")?;

    client.start().await.context("Discord client stopped")
}
