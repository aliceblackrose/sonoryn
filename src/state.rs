use std::{collections::HashMap, sync::Arc};

use serde::Deserialize;
use sonoryn::{
    media::{SoundCloudResolver, TrackResolver},
    player::PlayerManager,
};
use talos::{ChannelId, GuildId, UserId, gateway::voice::VoiceState};
use tokio::sync::{RwLock, mpsc};

use crate::{gateway_control::GatewayControl, history::HistoryManager};

#[derive(Clone)]
pub(crate) struct AppState {
    pub(crate) cache: Arc<RwLock<VoiceCache>>,
    pub(crate) gateway_control: mpsc::Sender<GatewayControl>,
    pub(crate) player_manager: Arc<RwLock<PlayerManager>>,
    pub(crate) history_manager: Arc<RwLock<HistoryManager>>,
    pub(crate) resolver: Arc<dyn TrackResolver>,
}

impl AppState {
    pub(crate) fn new(
        gateway_control: mpsc::Sender<GatewayControl>,
    ) -> Result<Self, reqwest::Error> {
        Ok(Self {
            cache: Arc::new(RwLock::new(VoiceCache::default())),
            gateway_control,
            player_manager: Arc::new(RwLock::new(PlayerManager::new())),
            history_manager: Arc::new(RwLock::new(HistoryManager::new())),
            resolver: Arc::new(SoundCloudResolver::new()?),
        })
    }
}

#[derive(Deserialize)]
pub(crate) struct GuildVoiceSnapshot {
    pub(crate) id: GuildId,
    #[serde(default)]
    pub(crate) voice_states: Vec<VoiceState>,
}

#[derive(Default)]
pub(crate) struct VoiceCache(HashMap<GuildId, HashMap<UserId, ChannelId>>);

impl VoiceCache {
    pub(crate) fn channel(&self, guild: GuildId, user: UserId) -> Option<ChannelId> {
        self.0.get(&guild)?.get(&user).copied()
    }

    pub(crate) fn load_guild(&mut self, snapshot: &GuildVoiceSnapshot) {
        self.0.insert(
            snapshot.id,
            snapshot
                .voice_states
                .iter()
                .filter_map(|state| Some((state.user_id, state.channel_id?)))
                .collect(),
        );
    }

    pub(crate) fn remove_guild(&mut self, guild: GuildId) {
        self.0.remove(&guild);
    }

    pub(crate) fn update(&mut self, state: VoiceState) {
        let Some(guild) = state.guild_id else { return };
        if let Some(channel) = state.channel_id {
            self.0
                .entry(guild)
                .or_default()
                .insert(state.user_id, channel);
        } else if let Some(channels) = self.0.get_mut(&guild) {
            channels.remove(&state.user_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn voice_cache_tracks_snapshot_moves_and_leaves() {
        let mut cache = VoiceCache::default();
        let guild = GuildId::new(1).unwrap();
        let user = UserId::new(2).unwrap();
        let first = ChannelId::new(3).unwrap();
        let second = ChannelId::new(4).unwrap();
        let snapshot = serde_json::from_value(json!({
            "id": guild,
            "voice_states": [{"user_id": user, "channel_id": first}]
        }))
        .unwrap();
        cache.load_guild(&snapshot);
        assert_eq!(cache.channel(guild, user), Some(first));

        cache.update(
            serde_json::from_value(json!({
                "guild_id": guild, "user_id": user, "channel_id": second
            }))
            .unwrap(),
        );
        assert_eq!(cache.channel(guild, user), Some(second));

        cache.update(
            serde_json::from_value(json!({
                "guild_id": guild, "user_id": user, "channel_id": null
            }))
            .unwrap(),
        );
        assert_eq!(cache.channel(guild, user), None);

        cache.load_guild(&snapshot);
        cache.remove_guild(guild);
        assert_eq!(cache.channel(guild, user), None);
    }
}
