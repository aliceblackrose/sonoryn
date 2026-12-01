#[cfg(feature = "ffmpeg")]
use std::{process::Output, time::Duration};

use gloam_commands::prelude::*;
use gloamwire::model::UserId;
use sonoryn::media::AudioBackend;
#[cfg(feature = "ffmpeg")]
use tokio::process::Command;

use super::ui::{self, ReplyUi};

use crate::state::AppState;

#[cfg(feature = "ffmpeg")]
const TOOL_VERSION_LIMIT: usize = 120;

pub(crate) fn command_list() -> Vec<gloam_commands::SlashCommand<AppState>> {
    commands![ping, health, voice, help]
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

    let audio = match AudioBackend::configured() {
        Ok(AudioBackend::Native) => "Native Rust (experimental; media not probed)".to_owned(),
        #[cfg(feature = "ffmpeg")]
        Ok(AudioBackend::Ffmpeg) => format!("FFmpeg — {}", tool_health("ffmpeg", &["-version"]).await),
        #[cfg(not(feature = "ffmpeg"))]
        Ok(AudioBackend::Ffmpeg) => "FFmpeg not compiled in".to_owned(),
        Err(error) => error.to_string(),
    };

    let mut embed = ui::notice("System health", "Runtime dependency check");
    embed.fields = vec![
        ui::field("Gateway", "Online"),
        ui::field("Resolver", "Strawcore 0.1 (upstream not probed)"),
        ui::field("Audio backend", audio),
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
        ui::section("Listen", "`/play` · `/nowplaying`"),
        ui::section(
            "Playback",
            "`/pause` · `/resume` · `/skip` · `/previous` · `/stop` · `/seek` · `/volume`",
        ),
        ui::section(
            "Queue",
            "`/queue` · `/queue-page` · `/remove` · `/move` · `/shuffle` · `/loop` · `/history`",
        ),
        ui::section(
            "Voice and status",
            "`/join` · `/leave` · `/voice` · `/ping` · `/health`",
        ),
    ];
    ctx.reply_ephemeral_embed(embed).await?;
    Ok(())
}

#[cfg(feature = "ffmpeg")]
async fn tool_health(binary: &str, args: &[&str]) -> String {
    let output = match tokio::time::timeout(
        Duration::from_secs(5),
        Command::new(binary).args(args).kill_on_drop(true).output(),
    )
    .await
    {
        Ok(Ok(output)) => output,
        Ok(Err(error)) => return format!("unavailable ({})", compact(&error.to_string())),
        Err(_) => return "unavailable (timed out)".to_owned(),
    };

    if !output.status.success() {
        return format!("failed ({})", output.status);
    }

    first_output_line(&output).map_or_else(
        || "available".to_owned(),
        |version| format!("available — `{}`", escape_inline_code(&version)),
    )
}

#[cfg(feature = "ffmpeg")]
fn first_output_line(output: &Output) -> Option<String> {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    stdout
        .lines()
        .chain(stderr.lines())
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(compact)
}

#[cfg(feature = "ffmpeg")]
fn compact(value: &str) -> String {
    let mut chars = value.chars();
    let mut compacted: String = chars.by_ref().take(TOOL_VERSION_LIMIT).collect();
    if chars.next().is_some() {
        compacted.push('…');
    }
    compacted
}

#[cfg(feature = "ffmpeg")]
fn escape_inline_code(value: &str) -> String {
    value.replace('`', "ˋ").replace('@', "＠")
}

fn invoking_user_id(interaction: &gloamwire::model::Interaction) -> Option<UserId> {
    interaction
        .member
        .as_ref()
        .and_then(|member| member.user.as_ref())
        .map(|user| user.id)
        .or_else(|| interaction.user.as_ref().map(|user| user.id))
}
