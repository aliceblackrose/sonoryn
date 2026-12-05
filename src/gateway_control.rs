use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

use talos::{
    ChannelId, GuildId, UserId,
    gateway::voice::{VoiceControl, VoiceError, VoiceJoin, VoiceResult},
};
use tokio::sync::{oneshot, watch};

pub(crate) struct VoiceGateway {
    pub(crate) control: watch::Receiver<Option<VoiceControl>>,
    pub(crate) sequence: Arc<AtomicU64>,
}

impl VoiceGateway {
    pub(crate) fn join(
        &self,
        guild: GuildId,
        channel: ChannelId,
        bot: UserId,
    ) -> VoiceResult<VoiceJoin> {
        let control = self.control.borrow();
        let control = control.as_ref().ok_or(VoiceError::QueueClosed)?;
        let join = VoiceJoin::new(
            guild,
            channel,
            bot,
            Some(self.sequence.load(Ordering::Acquire)),
        );
        control.join(guild, channel, false, true)?;
        Ok(join)
    }

    pub(crate) fn leave(&self, guild: GuildId) -> VoiceResult<()> {
        let control = self.control.borrow();
        control
            .as_ref()
            .ok_or(VoiceError::QueueClosed)?
            .leave(guild)
    }
}

pub(crate) enum GatewayControl {
    JoinVoice {
        guild_id: GuildId,
        channel_id: ChannelId,
        response: oneshot::Sender<VoiceJoinResult>,
    },
    LeaveVoice {
        guild_id: GuildId,
        channel_id: ChannelId,
        response: oneshot::Sender<VoiceLeaveResult>,
    },
    Playback {
        guild_id: GuildId,
        channel_id: ChannelId,
        action: PlaybackAction,
        response: oneshot::Sender<PlaybackControlResult>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PlaybackAction {
    CheckContext,
    Wake,
    Previous,
    Skip,
    Seek { position_millis: u64 },
    Volume { percent: u8 },
    Pause,
    Resume,
    Stop,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PlaybackControlResult {
    Accepted,
    NotConnected,
    WrongVoiceChannel { channel_id: ChannelId },
    NothingPlaying,
    AlreadyPaused,
    AlreadyPlaying,
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum VoiceJoinResult {
    Joined { channel_id: ChannelId },
    AlreadyConnected { channel_id: ChannelId },
    InProgress { channel_id: ChannelId },
    Cancelled,
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum VoiceLeaveResult {
    Left { channel_id: ChannelId },
    CancelledJoin { channel_id: ChannelId },
    NotConnected,
    Failed(String),
}
