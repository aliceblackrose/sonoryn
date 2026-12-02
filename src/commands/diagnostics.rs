use gloam_commands::prelude::*;
use gloamwire::model::UserId;

use super::ui::{self, ReplyUi};

use crate::state::AppState;

pub(crate) fn command_list() -> Vec<gloam_commands::SlashCommand<AppState>> {
    commands![ping, health, voice, help, version]
}

#[command(description = "Show Sonoryn's version")]
pub(crate) async fn version(ctx: Context<AppState>) -> Result<()> {
    ctx.reply_status(format!("Sonoryn **{}** — native Rust audio.", env!("CARGO_PKG_VERSION"))).await?;
    Ok(())
}

#[command(description = "Check whether Sonoryn is online")]
pub(crate) async fn ping(ctx: Context<AppState>) -> Result<()> {
    ctx.reply_embed(ui::notice("Sonoryn is online", "Ready to play music."))
        .await?;
    Ok(())
}

#[command(description = "Check Sonoryn's runtime dependencies")]
pub(crate) async fn health(ctx: Context<AppState>) -> Result<()> {
    ctx.defer_ephemeral().await?;

    let mut embed = ui::notice("System health", "Runtime dependency check");
    embed.fields = vec![
        ui::field("Gateway", "Online"),
        ui::field("Resolver", "Strawcore 0.1 (upstream not probed)"),
        ui::field("Audio backend", "Native Rust (media not probed)"),
    ];
    ctx.reply_ephemeral_embed(embed).await?;
    Ok(())
}

#[command(
    description = "Show the voice channel Sonoryn currently sees you in",
    guild_only
)]
pub(crate) async fn voice(ctx: Context<AppState>) -> Result<()> {
    let interaction = ctx.interaction();
    let Some(guild_id) = interaction.guild_id else {
        ctx.reply_status("This command can only be used in a server.")
            .await?;
        return Ok(());
    };

    let Some(user_id) = invoking_user_id(interaction) else {
        ctx.reply_status("I could not determine the invoking user.")
            .await?;
        return Ok(());
    };

    let channel_id = {
        let cache = ctx.data().cache.read().await;
        cache
            .voice_state(guild_id, user_id)
            .and_then(|state| state.channel_id)
    };

    match channel_id {
        Some(channel_id) => {
            ctx.reply_status(format!(
                "Your cached voice channel is <#{}>.",
                channel_id.get()
            ))
            .await?;
        }
        None => {
            ctx.reply_status("I do not currently see you in a voice channel.")
                .await?;
        }
    }

    Ok(())
}

#[command(description = "Explore Sonoryn's music commands")]
pub(crate) async fn help(ctx: Context<AppState>) -> Result<()> {
    let mut embed = ui::notice(
        "Your music, in Discord",
        "Join a voice channel and use `/play` to search for a song or paste a URL.",
    );
    embed.fields = vec![
        ui::section("Listen", "`/play` · `/superplay` · `/nowplaying` · `/np`"),
        ui::section(
            "Playback",
            "`/pause` · `/resume` · `/skip` · `/voteskip` · `/previous` · `/stop` · `/seek` · `/volume` · `/autopause`",
        ),
        ui::section(
            "Queue",
            "`/queue` · `/queue-page` · `/remove` · `/clear` · `/move` · `/shuffle` · `/loop` · `/repeat` · `/history`",
        ),
        ui::section(
            "Voice and status",
            "`/join` · `/summon` · `/leave` · `/voice` · `/ping` · `/health` · `/version` · `/managesources`",
        ),
    ];
    ctx.reply_ephemeral_embed(embed).await?;
    Ok(())
}

fn invoking_user_id(interaction: &gloamwire::model::Interaction) -> Option<UserId> {
    interaction
        .member
        .as_ref()
        .and_then(|member| member.user.as_ref())
        .map(|user| user.id)
        .or_else(|| interaction.user.as_ref().map(|user| user.id))
}
