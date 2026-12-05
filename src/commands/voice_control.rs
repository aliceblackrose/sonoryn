use super::interaction::{Context, Result};
use tokio::sync::oneshot;

use super::ui::ReplyUi;

use crate::gateway_control::{GatewayControl, VoiceJoinResult, VoiceLeaveResult};

pub(crate) async fn join(ctx: Context) -> Result<()> {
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
    let Some(channel_id) = channel_id else {
        ctx.reply_status("Join a voice channel first, then run `/join`.")
            .await?;
        return Ok(());
    };

    ctx.defer_ephemeral().await?;
    let (response, result) = oneshot::channel();
    if ctx
        .data()
        .gateway_control
        .send(GatewayControl::JoinVoice {
            guild_id,
            channel_id,
            response,
        })
        .await
        .is_err()
    {
        ctx.reply_status("The Gateway control loop is unavailable.")
            .await?;
        return Ok(());
    }

    let message = match result.await {
        Ok(VoiceJoinResult::Joined { channel_id }) => {
            format!(
                "Connected to <#{}> with DAVE/E2EE enabled.",
                channel_id.get()
            )
        }
        Ok(VoiceJoinResult::AlreadyConnected { channel_id }) => {
            format!("I am already connected to <#{}>.", channel_id.get())
        }
        Ok(VoiceJoinResult::InProgress { channel_id }) => {
            format!(
                "A voice join for <#{}> is already in progress.",
                channel_id.get()
            )
        }
        Ok(VoiceJoinResult::Cancelled) => "The voice join was cancelled.".to_owned(),
        Ok(VoiceJoinResult::Failed(error)) => error,
        Err(_) => "The voice join task ended before returning a result.".to_owned(),
    };
    ctx.reply_status(message).await?;
    Ok(())
}

pub(crate) async fn leave(ctx: Context) -> Result<()> {
    let Some(guild_id) = ctx.interaction().guild_id else {
        ctx.reply_status("This command can only be used in a server.")
            .await?;
        return Ok(());
    };

    let Some(user_id) = ctx.interaction().user_id() else {
        ctx.reply_status("I could not determine the invoking user.")
            .await?;
        return Ok(());
    };
    let channel_id = {
        let cache = ctx.data().cache.read().await;
        cache.channel(guild_id, user_id)
    };
    let Some(channel_id) = channel_id else {
        ctx.reply_status("Join my voice channel before disconnecting me.")
            .await?;
        return Ok(());
    };

    ctx.defer_ephemeral().await?;
    let (response, result) = oneshot::channel();
    if ctx
        .data()
        .gateway_control
        .send(GatewayControl::LeaveVoice {
            guild_id,
            channel_id,
            response,
        })
        .await
        .is_err()
    {
        ctx.reply_status("The Gateway control loop is unavailable.")
            .await?;
        return Ok(());
    }

    let message = match result.await {
        Ok(VoiceLeaveResult::Left { channel_id }) => {
            format!("Disconnected from <#{}>.", channel_id.get())
        }
        Ok(VoiceLeaveResult::CancelledJoin { channel_id }) => {
            format!("Cancelled the pending join for <#{}>.", channel_id.get())
        }
        Ok(VoiceLeaveResult::NotConnected) => "I am not connected to voice here.".to_owned(),
        Ok(VoiceLeaveResult::Failed(error)) => error,
        Err(_) => "The voice leave task ended before returning a result.".to_owned(),
    };
    ctx.reply_status(message).await?;
    Ok(())
}
