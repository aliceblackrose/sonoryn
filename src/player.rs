use std::collections::{HashMap, HashSet, VecDeque};

use gloamwire::model::{GuildId, UserId};
use rand::seq::SliceRandom;
use serde::{Deserialize, Serialize};

use crate::media::{RequestedBy, ResolvedTrack, Track, TrackId, TrackRequest};

/// Maximum outstanding tracks per guild, including the active track.
pub const MAX_GUILD_TRACKS: usize = 250;
/// Maximum outstanding tracks across all guilds.
pub const MAX_TOTAL_TRACKS: usize = 10_000;
/// Shared user-facing message when either admission limit is reached.
pub const QUEUE_CAPACITY_MESSAGE: &str =
    "The music queue is at capacity. Remove tracks or wait for playback to finish.";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum LoopMode {
    #[default]
    Off,
    Track,
    Queue,
}

/// Read-only copy of one guild's playback state.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlayerSnapshot {
    pub now_playing: Option<Track>,
    pub queue: Vec<Track>,
}

impl PlayerSnapshot {
    #[must_use]
    pub fn is_idle(&self) -> bool {
        self.now_playing.is_none() && self.queue.is_empty()
    }

    #[must_use]
    pub fn queued_len(&self) -> usize {
        self.queue.len()
    }
}

#[derive(Debug, Default)]
struct GuildPlayer {
    now_playing: Option<Track>,
    queue: VecDeque<Track>,
    loop_mode: LoopMode,
    skip_votes: HashSet<UserId>,
}

impl GuildPlayer {
    fn snapshot(&self) -> PlayerSnapshot {
        PlayerSnapshot {
            now_playing: self.now_playing.clone(),
            queue: self.queue.iter().cloned().collect(),
        }
    }

    fn into_snapshot(self) -> PlayerSnapshot {
        PlayerSnapshot {
            now_playing: self.now_playing,
            queue: self.queue.into_iter().collect(),
        }
    }
}

/// Durable settings are separate from the queue so stopping playback preserves them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GuildSettings {
    pub autopause: bool,
    pub allowed_domains: Vec<String>,
    pub blocked_domains: Vec<String>,
}

impl Default for GuildSettings {
    fn default() -> Self {
        Self {
            autopause: false,
            allowed_domains: vec!["youtube.com".to_owned(), "youtu.be".to_owned()],
            blocked_domains: Vec::new(),
        }
    }
}

impl GuildSettings {
    /// Check the public request URL (free text searches use YouTube).
    #[must_use]
    pub fn allows(&self, input: &str) -> bool {
        let input = input.trim();
        if !input.contains("://") {
            return self.allows("https://youtube.com");
        }
        let parsed = reqwest::Url::parse(input);
        let domain = match &parsed {
            Ok(url) if matches!(url.scheme(), "http" | "https") => {
                let Some(host) = url.host_str() else {
                    return false;
                };
                host
            }
            Ok(_) => return false,
            Err(_) => return false,
        };
        let domain = domain.trim_end_matches('.');
        let matches = |rule: &String| {
            domain == rule || domain.strip_suffix(rule.as_str()).is_some_and(|prefix| prefix.ends_with('.'))
        };
        !self.blocked_domains.iter().any(matches)
            && (self.allowed_domains.is_empty() || self.allowed_domains.iter().any(matches))
    }
}

/// Parse a bounded semicolon-separated domain list. Empty means no rules.
pub fn parse_domains(input: &str) -> Result<Vec<String>, &'static str> {
    let mut domains = Vec::new();
    for raw in input.split(';').map(str::trim).filter(|raw| !raw.is_empty()) {
        let domain = raw.to_ascii_lowercase();
        let domain = domain.trim_end_matches('.');
        if domain.len() > 253
            || !domain.contains('.')
            || domain.split('.').any(|label| {
                label.is_empty()
                    || label.len() > 63
                    || label.starts_with('-')
                    || label.ends_with('-')
                    || !label.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            })
        {
            return Err("Use plain domain names separated by semicolons.");
        }
        if !domains.iter().any(|value| value == domain) {
            domains.push(domain.to_owned());
        }
        if domains.len() > 20 {
            return Err("Use at most 20 domains per list.");
        }
    }
    domains.sort_unstable();
    Ok(domains)
}

/// Owns isolated playback state for every guild known to Sonoryn.
///
/// The manager deliberately contains no Discord transport or resolver handles.
/// Player workers can mutate this state without coupling queue semantics to the
/// Gateway task, command framework, or media backend.
#[derive(Debug, Default)]
pub struct PlayerManager {
    players: HashMap<GuildId, GuildPlayer>,
    settings: HashMap<GuildId, GuildSettings>,
    next_track_id: u64,
}

impl PlayerManager {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn settings(&self, guild_id: GuildId) -> GuildSettings {
        self.settings.get(&guild_id).cloned().unwrap_or_default()
    }

    pub fn set_settings(&mut self, guild_id: GuildId, settings: GuildSettings) {
        if settings == GuildSettings::default() {
            self.settings.remove(&guild_id);
        } else {
            self.settings.insert(guild_id, settings);
        }
    }

    #[must_use]
    pub fn autopause(&self, guild_id: GuildId) -> bool {
        self.settings.get(&guild_id).is_some_and(|settings| settings.autopause)
    }

    /// Returns a detached snapshot so callers do not need to retain a manager lock
    /// while rendering responses or performing I/O.
    #[must_use]
    pub fn snapshot(&self, guild_id: GuildId) -> PlayerSnapshot {
        self.players
            .get(&guild_id)
            .map(GuildPlayer::snapshot)
            .unwrap_or_default()
    }

    #[must_use]
    pub fn loop_mode(&self, guild_id: GuildId) -> LoopMode {
        self.players
            .get(&guild_id)
            .map(|player| player.loop_mode)
            .unwrap_or_default()
    }

    pub fn set_loop_mode(&mut self, guild_id: GuildId, mode: LoopMode) -> LoopMode {
        let player = self.players.entry(guild_id).or_default();
        let previous = player.loop_mode;
        player.loop_mode = mode;
        previous
    }

    /// Checks capacity for an entire batch, counting active tracks as well.
    ///
    /// Call under the same exclusive manager lock as the subsequent mutations.
    /// Existing restored queues are never truncated, but cannot grow past the
    /// limits. Moving or looping an existing track does not consume capacity.
    #[must_use]
    pub fn can_enqueue(&self, guild_id: GuildId, additional: usize) -> bool {
        let outstanding = |player: &GuildPlayer| {
            player
                .queue
                .len()
                .saturating_add(usize::from(player.now_playing.is_some()))
        };
        let guild_count = self.players.get(&guild_id).map_or(0, outstanding);
        let total = self
            .players
            .values()
            .map(outstanding)
            .fold(0usize, usize::saturating_add);
        additional <= MAX_GUILD_TRACKS.saturating_sub(guild_count)
            && additional <= MAX_TOTAL_TRACKS.saturating_sub(total)
    }

    /// Converts resolver output into a durable track and appends it to the guild
    /// FIFO. Track IDs are process-local but unique for the lifetime of this
    /// manager, including across guilds.
    pub fn enqueue_resolved(
        &mut self,
        guild_id: GuildId,
        request: TrackRequest,
        requested_by: RequestedBy,
        resolved: ResolvedTrack,
    ) -> (Track, usize) {
        let track = Track::from_resolved(self.allocate_track_id(), request, requested_by, resolved);
        let position = self.enqueue(guild_id, track.clone());
        (track, position)
    }

    /// Appends a track to the guild FIFO and returns its one-based queue position.
    pub fn enqueue(&mut self, guild_id: GuildId, track: Track) -> usize {
        self.reserve_track_id(track.id);
        let player = self.players.entry(guild_id).or_default();
        player.queue.push_back(track);
        player.queue.len()
    }

    /// Replays a history entry with a new queue identity.
    pub fn enqueue_replay(&mut self, guild_id: GuildId, mut track: Track) -> usize {
        self.reserve_track_id(track.id);
        track.id = self.allocate_track_id();
        self.enqueue(guild_id, track)
    }

    /// Clear upcoming tracks without changing the active track or loop mode.
    pub fn clear_queued(&mut self, guild_id: GuildId) -> usize {
        let Some(player) = self.players.get_mut(&guild_id) else {
            return 0;
        };
        let count = player.queue.len();
        player.queue.clear();
        count
    }

    /// Record one vote per eligible listener, pruning listeners who have left.
    pub fn vote_skip(
        &mut self,
        guild_id: GuildId,
        voter: UserId,
        eligible: &HashSet<UserId>,
    ) -> Option<(TrackId, usize, usize)> {
        let player = self.players.get_mut(&guild_id)?;
        let track_id = player.now_playing.as_ref()?.id;
        if !eligible.contains(&voter) {
            return None;
        }
        player.skip_votes.retain(|user| eligible.contains(user));
        player.skip_votes.insert(voter);
        let required = eligible.len() / 2 + 1;
        Some((track_id, player.skip_votes.len(), required))
    }

    /// Verify that an approved vote still belongs to the active track.
    #[must_use]
    pub fn skip_vote_ready(&self, guild_id: GuildId, track_id: TrackId, required: usize) -> bool {
        self.players.get(&guild_id).is_some_and(|player| {
            player.now_playing.as_ref().is_some_and(|track| track.id == track_id)
                && required > 0
                && player.skip_votes.len() >= required
        })
    }

    /// Promote an existing queued track without touching the current track.
    pub fn prioritize_queued(&mut self, guild_id: GuildId, track_id: TrackId) -> bool {
        let Some(player) = self.players.get_mut(&guild_id) else {
            return false;
        };
        let Some(index) = player.queue.iter().position(|track| track.id == track_id) else {
            return false;
        };
        let track = player.queue.remove(index).expect("queue index was checked");
        player.queue.push_front(track);
        true
    }

    /// Remove an inclusive range of upcoming tracks, with no partial mutation
    /// if either bound is invalid.
    pub fn remove_range(&mut self, guild_id: GuildId, from: usize, until: usize) -> Option<usize> {
        let player = self.players.get_mut(&guild_id)?;
        if from > until || until >= player.queue.len() {
            return None;
        }
        Some(player.queue.drain(from..=until).count())
    }

    /// Discard queued tracks before the desired one-based position.
    pub fn discard_before(&mut self, guild_id: GuildId, position: usize) -> bool {
        let Some(player) = self.players.get_mut(&guild_id) else {
            return false;
        };
        if position == 0 || position > player.queue.len() {
            return false;
        }
        player.queue.drain(..position - 1);
        true
    }

    /// Removes one queued track by zero-based index without touching the active track.
    pub fn remove_queued(&mut self, guild_id: GuildId, index: usize) -> Option<Track> {
        self.players.get_mut(&guild_id)?.queue.remove(index)
    }

    /// Moves one queued track between zero-based indices and returns the moved track.
    ///
    /// Invalid source or destination indices leave the queue unchanged.
    pub fn move_queued(
        &mut self,
        guild_id: GuildId,
        from_index: usize,
        to_index: usize,
    ) -> Option<Track> {
        let player = self.players.get_mut(&guild_id)?;
        if from_index >= player.queue.len() || to_index >= player.queue.len() {
            return None;
        }
        if from_index == to_index {
            return player.queue.get(from_index).cloned();
        }

        let track = player.queue.remove(from_index)?;
        let moved = track.clone();
        player.queue.insert(to_index, track);
        Some(moved)
    }

    /// Randomizes only the queued tracks and returns the number of tracks shuffled.
    ///
    /// The active track is intentionally excluded from the shuffle.
    pub fn shuffle_queued(&mut self, guild_id: GuildId) -> usize {
        let Some(player) = self.players.get_mut(&guild_id) else {
            return 0;
        };
        let count = player.queue.len();
        if count < 2 {
            return count;
        }

        player.queue.make_contiguous().shuffle(&mut rand::rng());
        count
    }

    /// Promotes the next queued track to `now_playing` when the player is idle.
    ///
    /// A clone is returned for a playback worker while the authoritative track
    /// remains visible through snapshots.
    pub fn start_next(&mut self, guild_id: GuildId) -> Option<Track> {
        let player = self.players.get_mut(&guild_id)?;
        if player.now_playing.is_some() {
            return None;
        }

        let track = player.queue.pop_front()?;
        player.skip_votes.clear();
        player.now_playing = Some(track.clone());
        Some(track)
    }

    /// Clears the current track only when the completing worker still owns it.
    ///
    /// Matching by `TrackId` prevents a stale decoder task from clearing a newer
    /// track after a skip or rapid transition.
    pub fn finish_current(&mut self, guild_id: GuildId, track_id: TrackId) -> bool {
        let Some(player) = self.players.get_mut(&guild_id) else {
            return false;
        };
        let matches = player
            .now_playing
            .as_ref()
            .is_some_and(|track| track.id == track_id);
        if matches {
            player.now_playing = None;
            player.skip_votes.clear();
        }
        matches
    }

    /// Completes the current track while applying the guild's loop policy.
    ///
    /// Natural completion uses this path. Manual skip and decoder failures use
    /// `finish_current` so a broken or intentionally skipped track cannot become
    /// an accidental infinite loop.
    pub fn complete_current(&mut self, guild_id: GuildId, track_id: TrackId) -> bool {
        let Some(player) = self.players.get_mut(&guild_id) else {
            return false;
        };
        let matches = player
            .now_playing
            .as_ref()
            .is_some_and(|track| track.id == track_id);
        if !matches {
            return false;
        }

        let track = player
            .now_playing
            .take()
            .expect("current track was checked above");
        player.skip_votes.clear();
        match player.loop_mode {
            LoopMode::Off => {}
            LoopMode::Track => player.queue.push_front(track),
            LoopMode::Queue => player.queue.push_back(track),
        }
        true
    }

    /// Removes all playback state for a guild and returns what was removed.
    pub fn clear(&mut self, guild_id: GuildId) -> PlayerSnapshot {
        self.players
            .remove(&guild_id)
            .map(GuildPlayer::into_snapshot)
            .unwrap_or_default()
    }

    /// Guilds with durable queue or repeat state.
    pub fn guild_ids(&self) -> impl Iterator<Item = GuildId> + '_ {
        self.players.keys().chain(self.settings.keys()).copied()
    }

    /// Restore a detached snapshot without changing track IDs or queue order.
    pub fn restore(&mut self, guild_id: GuildId, snapshot: PlayerSnapshot, mode: LoopMode) {
        for track in snapshot.now_playing.iter().chain(&snapshot.queue) {
            self.reserve_track_id(track.id);
        }
        self.players.insert(
            guild_id,
            GuildPlayer {
                now_playing: snapshot.now_playing,
                queue: snapshot.queue.into(),
                loop_mode: mode,
                skip_votes: HashSet::new(),
            },
        );
    }

    /// History can contain IDs newer than the active queue.
    pub fn reserve_track_id(&mut self, id: TrackId) {
        self.next_track_id = self.next_track_id.max(id.get());
    }

    fn allocate_track_id(&mut self) -> TrackId {
        loop {
            self.next_track_id = self.next_track_id.wrapping_add(1);
            if self.next_track_id != 0 {
                return TrackId::new(self.next_track_id);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use gloamwire::model::{GuildId, UserId};

    use super::{LoopMode, MAX_GUILD_TRACKS, MAX_TOTAL_TRACKS, PlayerManager};
    use crate::media::{
        RequestedBy, ResolvedTrack, Track, TrackId, TrackMetadata, TrackRequest, TrackSource,
    };

    fn resolved(id: u64, title: &str) -> ResolvedTrack {
        ResolvedTrack {
            source: TrackSource::YouTube,
            metadata: TrackMetadata {
                title: title.to_owned(),
                artist: Some("Artist".to_owned()),
                duration: Some(Duration::from_secs(60 + id)),
                artwork_url: None,
                webpage_url: format!("https://example.test/{id}"),
            },
            locator: format!("https://example.test/{id}"),
        }
    }

    fn track(id: u64, title: &str) -> Track {
        Track::from_resolved(
            TrackId::new(id),
            TrackRequest::new(title).expect("request"),
            RequestedBy::new(UserId::new(7)),
            resolved(id, title),
        )
    }

    #[test]
    fn source_rules_use_domain_boundaries_and_deny_precedence() {
        use super::{GuildSettings, parse_domains};

        let settings = GuildSettings {
            blocked_domains: parse_domains("music.youtube.com").unwrap(),
            ..GuildSettings::default()
        };
        assert!(settings.allows("a song"));
        assert!(settings.allows("https://www.youtube.com/watch?v=1"));
        assert!(!settings.allows("https://music.youtube.com/watch?v=1"));
        assert!(!settings.allows("https://notyoutube.com/watch?v=1"));
        assert!(!settings.allows("https://youtube.com.evil.test/watch?v=1"));
        assert!(parse_domains("https://youtube.com").is_err());
    }

    #[test]
    fn settings_survive_queue_clear() {
        let guild = GuildId::new(42);
        let mut players = PlayerManager::new();
        let settings = super::GuildSettings {
            autopause: true,
            ..super::GuildSettings::default()
        };
        players.set_settings(guild, settings.clone());
        players.clear(guild);
        assert_eq!(players.settings(guild), settings);
    }

    #[test]
    fn priority_and_range_edits_preserve_the_current_track() {
        let guild = GuildId::new(42);
        let mut players = PlayerManager::new();
        for id in 1..=4 {
            players.enqueue(guild, track(id, "song"));
        }
        players.start_next(guild);
        assert!(players.prioritize_queued(guild, TrackId::new(4)));
        assert_eq!(players.snapshot(guild).queue[0].id, TrackId::new(4));
        assert_eq!(players.remove_range(guild, 1, 3), None);
        assert_eq!(players.remove_range(guild, 1, 2), Some(2));
        assert_eq!(players.snapshot(guild).now_playing.unwrap().id, TrackId::new(1));
        assert_eq!(players.snapshot(guild).queue[0].id, TrackId::new(4));
        assert!(!players.discard_before(guild, 2));
        assert!(players.discard_before(guild, 1));
    }

    #[test]
    fn clear_preserves_current_track_and_loop_mode() {
        let guild = GuildId::new(42);
        let mut players = PlayerManager::new();
        players.enqueue(guild, track(1, "current"));
        players.enqueue(guild, track(2, "next"));
        players.start_next(guild);
        players.set_loop_mode(guild, LoopMode::Track);
        assert_eq!(players.clear_queued(guild), 1);
        assert_eq!(players.snapshot(guild).now_playing.unwrap().id, TrackId::new(1));
        assert_eq!(players.loop_mode(guild), LoopMode::Track);
        assert_eq!(players.clear_queued(guild), 0);
    }

    #[test]
    fn skip_votes_are_unique_and_reset_on_track_completion() {
        let guild = GuildId::new(42);
        let mut players = PlayerManager::new();
        players.enqueue(guild, track(1, "current"));
        players.start_next(guild);
        players.set_loop_mode(guild, LoopMode::Track);
        let first = UserId::new(1);
        let second = UserId::new(2);
        let third = UserId::new(3);
        let eligible = [first, second, third].into_iter().collect();
        assert_eq!(players.vote_skip(guild, first, &eligible), Some((TrackId::new(1), 1, 2)));
        assert_eq!(players.vote_skip(guild, first, &eligible), Some((TrackId::new(1), 1, 2)));
        assert_eq!(players.vote_skip(guild, second, &eligible), Some((TrackId::new(1), 2, 2)));
        assert!(players.skip_vote_ready(guild, TrackId::new(1), 2));
        players.complete_current(guild, TrackId::new(1));
        players.start_next(guild);
        assert!(!players.skip_vote_ready(guild, TrackId::new(1), 2));
    }

    #[test]
    fn queue_is_fifo_and_snapshots_are_detached() {
        let guild_id = GuildId::new(42);
        let mut players = PlayerManager::new();

        assert_eq!(players.enqueue(guild_id, track(1, "first")), 1);
        assert_eq!(players.enqueue(guild_id, track(2, "second")), 2);

        let before = players.snapshot(guild_id);
        assert_eq!(before.queue[0].id, TrackId::new(1));
        assert_eq!(before.queue[1].id, TrackId::new(2));

        let started = players.start_next(guild_id).expect("next track");
        assert_eq!(started.id, TrackId::new(1));

        let after = players.snapshot(guild_id);
        assert_eq!(
            after.now_playing.as_ref().map(|track| track.id),
            Some(TrackId::new(1))
        );
        assert_eq!(after.queue.len(), 1);
        assert_eq!(before.queue.len(), 2);
    }

    #[test]
    fn resolved_tracks_receive_unique_process_local_ids() {
        let mut players = PlayerManager::new();
        let requested_by = RequestedBy::new(UserId::new(7));

        let (first, first_position) = players.enqueue_resolved(
            GuildId::new(1),
            TrackRequest::new("first").expect("request"),
            requested_by,
            resolved(1, "first"),
        );
        let (second, second_position) = players.enqueue_resolved(
            GuildId::new(2),
            TrackRequest::new("second").expect("request"),
            requested_by,
            resolved(2, "second"),
        );

        assert_eq!(first.id, TrackId::new(1));
        assert_eq!(second.id, TrackId::new(2));
        assert_eq!(first_position, 1);
        assert_eq!(second_position, 1);
    }

    #[test]
    fn replaying_history_does_not_duplicate_a_queued_track_id() {
        let guild_id = GuildId::new(42);
        let mut players = PlayerManager::new();
        let previous = track(5, "song");
        players.enqueue(guild_id, previous.clone());
        players.enqueue_replay(guild_id, previous);
        let queue = players.snapshot(guild_id).queue;
        assert_eq!(queue[0].id, TrackId::new(5));
        assert_eq!(queue[1].id, TrackId::new(6));
    }

    #[test]
    fn current_track_can_only_be_finished_by_matching_worker() {
        let guild_id = GuildId::new(42);
        let mut players = PlayerManager::new();
        players.enqueue(guild_id, track(1, "first"));
        players.start_next(guild_id).expect("next track");

        assert!(!players.finish_current(guild_id, TrackId::new(99)));
        assert!(players.snapshot(guild_id).now_playing.is_some());

        assert!(players.finish_current(guild_id, TrackId::new(1)));
        assert!(players.snapshot(guild_id).is_idle());
    }

    #[test]
    fn natural_completion_respects_loop_modes() {
        let guild_id = GuildId::new(42);
        let mut players = PlayerManager::new();
        players.enqueue(guild_id, track(1, "first"));
        players.enqueue(guild_id, track(2, "second"));
        players.start_next(guild_id).expect("current track");

        assert_eq!(players.loop_mode(guild_id), LoopMode::Off);
        players.set_loop_mode(guild_id, LoopMode::Track);
        assert!(players.complete_current(guild_id, TrackId::new(1)));
        assert_eq!(
            players.start_next(guild_id).expect("looped track").id,
            TrackId::new(1)
        );

        players.set_loop_mode(guild_id, LoopMode::Queue);
        assert!(players.complete_current(guild_id, TrackId::new(1)));
        let snapshot = players.snapshot(guild_id);
        assert_eq!(
            snapshot
                .queue
                .iter()
                .map(|track| track.id)
                .collect::<Vec<_>>(),
            [TrackId::new(2), TrackId::new(1)]
        );
    }

    #[test]
    fn manual_finish_bypasses_loop_policy() {
        let guild_id = GuildId::new(42);
        let mut players = PlayerManager::new();
        players.enqueue(guild_id, track(1, "first"));
        players.start_next(guild_id).expect("current track");
        players.set_loop_mode(guild_id, LoopMode::Track);

        assert!(players.finish_current(guild_id, TrackId::new(1)));
        assert!(players.snapshot(guild_id).is_idle());
    }

    #[test]
    fn remove_queued_does_not_touch_current_track() {
        let guild_id = GuildId::new(42);
        let mut players = PlayerManager::new();
        players.enqueue(guild_id, track(1, "current"));
        players.enqueue(guild_id, track(2, "remove"));
        players.enqueue(guild_id, track(3, "keep"));
        players.start_next(guild_id).expect("current track");

        let removed = players.remove_queued(guild_id, 0).expect("queued track");
        assert_eq!(removed.id, TrackId::new(2));

        let snapshot = players.snapshot(guild_id);
        assert_eq!(
            snapshot.now_playing.as_ref().map(|track| track.id),
            Some(TrackId::new(1))
        );
        assert_eq!(snapshot.queue.len(), 1);
        assert_eq!(snapshot.queue[0].id, TrackId::new(3));
    }

    #[test]
    fn move_queued_reorders_without_losing_tracks() {
        let guild_id = GuildId::new(42);
        let mut players = PlayerManager::new();
        players.enqueue(guild_id, track(1, "first"));
        players.enqueue(guild_id, track(2, "second"));
        players.enqueue(guild_id, track(3, "third"));

        let moved = players.move_queued(guild_id, 0, 2).expect("moved track");
        assert_eq!(moved.id, TrackId::new(1));
        assert_eq!(
            players
                .snapshot(guild_id)
                .queue
                .iter()
                .map(|track| track.id)
                .collect::<Vec<_>>(),
            [TrackId::new(2), TrackId::new(3), TrackId::new(1)]
        );
    }

    #[test]
    fn invalid_queue_move_is_non_destructive() {
        let guild_id = GuildId::new(42);
        let mut players = PlayerManager::new();
        players.enqueue(guild_id, track(1, "first"));
        players.enqueue(guild_id, track(2, "second"));
        let before = players.snapshot(guild_id);

        assert!(players.move_queued(guild_id, 0, 9).is_none());
        assert_eq!(players.snapshot(guild_id), before);
    }

    #[test]
    fn shuffle_queued_preserves_current_track_and_membership() {
        let guild_id = GuildId::new(42);
        let mut players = PlayerManager::new();
        players.enqueue(guild_id, track(1, "current"));
        for id in 2..=7 {
            players.enqueue(guild_id, track(id, &format!("track {id}")));
        }
        players.start_next(guild_id).expect("current track");

        assert_eq!(players.shuffle_queued(guild_id), 6);
        let snapshot = players.snapshot(guild_id);
        assert_eq!(
            snapshot.now_playing.as_ref().map(|track| track.id),
            Some(TrackId::new(1))
        );

        let mut ids = snapshot
            .queue
            .iter()
            .map(|track| track.id.get())
            .collect::<Vec<_>>();
        ids.sort_unstable();
        assert_eq!(ids, [2, 3, 4, 5, 6, 7]);
    }

    #[test]
    fn shuffle_queued_handles_short_queues_without_mutation() {
        let guild_id = GuildId::new(42);
        let mut players = PlayerManager::new();
        assert_eq!(players.shuffle_queued(guild_id), 0);

        players.enqueue(guild_id, track(1, "only"));
        let before = players.snapshot(guild_id);
        assert_eq!(players.shuffle_queued(guild_id), 1);
        assert_eq!(players.snapshot(guild_id), before);
    }

    #[test]
    fn capacity_counts_active_tracks_and_rejects_whole_batches() {
        let guild = GuildId::new(42);
        let mut players = PlayerManager::new();
        for id in 1..MAX_GUILD_TRACKS as u64 {
            players.enqueue(guild, track(id, "song"));
        }
        assert!(players.can_enqueue(guild, 1));
        assert!(!players.can_enqueue(guild, 2));
        players.start_next(guild).expect("active track");
        assert!(!players.can_enqueue(guild, 2));
        players.enqueue(guild, track(MAX_GUILD_TRACKS as u64, "last"));
        assert!(!players.can_enqueue(guild, 1));
        players.finish_current(guild, TrackId::new(1));
        assert!(players.can_enqueue(guild, 1));
    }

    #[test]
    fn capacity_is_shared_across_guilds() {
        let mut players = PlayerManager::new();
        for guild in 0..(MAX_TOTAL_TRACKS / MAX_GUILD_TRACKS) as u64 {
            for id in 0..MAX_GUILD_TRACKS as u64 {
                players.enqueue(
                    GuildId::new(guild + 1),
                    track(guild * MAX_GUILD_TRACKS as u64 + id + 1, "song"),
                );
            }
        }
        assert!(!players.can_enqueue(GuildId::new(999), 1));
        players.clear(GuildId::new(1));
        assert!(players.can_enqueue(GuildId::new(999), MAX_GUILD_TRACKS));
    }

    #[test]
    fn clear_returns_removed_state() {
        let guild_id = GuildId::new(42);
        let mut players = PlayerManager::new();
        players.enqueue(guild_id, track(1, "first"));

        let removed = players.clear(guild_id);
        assert_eq!(removed.queued_len(), 1);
        assert!(players.snapshot(guild_id).is_idle());
    }
}
