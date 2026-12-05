use super::interaction::{Context, Result};

use super::ui::{self, ReplyUi};

pub(crate) async fn ping(ctx: Context) -> Result<()> {
    ctx.reply_embed(ui::notice("Sonoryn is online", "Ready to play music."))
        .await?;
    Ok(())
}

pub(crate) async fn health(ctx: Context) -> Result<()> {
    ctx.defer_ephemeral().await?;

    let mut embed = ui::notice("System health", "Runtime dependency check");
    embed.fields = vec![
        ui::field("Gateway", "Online"),
        ui::field("Resolver", "Native SoundCloud (upstream not probed)"),
        ui::field("Audio backend", "Native Rust (media not probed)"),
    ];
    ctx.reply_ephemeral_embed(embed).await?;
    Ok(())
}

pub(crate) async fn voice(ctx: Context) -> Result<()> {
    let interaction = ctx.interaction();
    let Some(guild_id) = interaction.guild_id else {
        ctx.reply_status("This command can only be used in a server.")
            .await?;
        return Ok(());
    };

    let Some(user_id) = interaction.user_id() else {
        ctx.reply_status("I could not determine the invoking user.")
            .await?;
        return Ok(());
    };

    let channel_id = {
        let cache = ctx.data().cache.read().await;
        cache.channel(guild_id, user_id)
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

pub(crate) async fn help(ctx: Context) -> Result<()> {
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
