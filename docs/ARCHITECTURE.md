# Sonoryn Architecture

## Ownership boundaries

### Talos owns

- Discord application and resource IDs.
- Main Gateway discovery, event delivery, and voice state commands.
- Voice Gateway lifecycle, UDP discovery, DAVE, RTP, and pacing queued Opus packets.
- Button, modal, and autocomplete choice payloads.

### Sonoryn owns

- Command metadata, dispatch, and Discord HTTP calls for bulk registration and Gateway interaction responses.
- A voice channel cache populated by guild snapshots and voice state events.
- Player supervision, idle behavior, queues, history, and durable playback state.
- Source resolution and decoding through the native media pipeline.

## Top-level runtime

A dedicated task drives Talos with the `GUILDS` and `GUILD_VOICE_STATES` intents. The task delivers ordered dispatches to the application over a bounded channel. Interaction handlers run in separate tasks so command work can wait for voice operations and the Gateway can still deliver their responses.

The Gateway task attempts bounded Resume on recoverable disconnects and rediscovers the Gateway when Discord requires a fresh Identify. A fresh READY resets the voice cache and restores eligible playback from checkpoints.

Initial runtime shape:

```text
                    +------------------+
                    | Discord Gateway  |
                    +--------+---------+
                             |
                             v
                  +----------+-----------+
                  | Sonoryn Gateway loop |
                  +----+-------------+---+
                       |             |
          interactions |             | typed voice/lifecycle events
                       v             v
             +---------+----+   +----+----------------+
             | Framework    |   | Gateway event logic |
             | dispatch(...)|   | cache/rendezvous    |
             +---------+----+   +----+----------------+
                       |             |
                       v             v
                 command tasks   player/voice actors
```

The Gateway task must remain responsive. It does not perform media decoding, source resolution, or long voice setup work inline.

## Application state

The command framework receives an `AppState` containing cloneable handles rather than owning network transports directly.

Proposed shape:

```rust,ignore
pub struct AppState {
    pub gateway: GatewayControl,
    pub voice_index: VoiceIndex,
    pub players: PlayerManager,
    pub resolver: Arc<dyn TrackResolver>,
}
```

### `GatewayControl`

A bounded `tokio::mpsc` sender used by command/player tasks to request mutations that must run on the task owning the mutable `GatewayConnection`.

Initial messages:

```rust,ignore
pub enum GatewayCommand {
    JoinVoice {
        guild_id: GuildId,
        channel_id: ChannelId,
    },
    LeaveVoice {
        guild_id: GuildId,
    },
}
```

The command task never locks the live Gateway socket.

### `VoiceIndex`

Tracks the latest `(GuildId, UserId) -> Option<ChannelId>` mapping from `VOICE_STATE_UPDATE` events. `/play` uses the invoking member's ID and guild ID to determine which channel Sonoryn should join.

The index is not the player state. It is only Discord-derived membership state.

### `PlayerManager`

Maps `GuildId` to one per-guild player actor handle. It is responsible for creating one player at a time and removing stopped actors.

## Per-guild player actor

Every actively controlled guild gets a single task that serializes playback mutations.

```text
commands/resolver
      |
      v
+------------------+
| Player mailbox   |
+--------+---------+
         |
         v
+--------+---------+
| GuildPlayer      |
|------------------|
| queue            |
| current track    |
| pause state      |
| loop mode        |
| voice handle     |
| decoder handle   |
+--------+---------+
         |
         v
+--------+---------+
| Voice worker     |
+------------------+
```

Representative player messages:

```rust,ignore
pub enum PlayerCommand {
    Enqueue(Track),
    Skip,
    Pause,
    Resume,
    Stop,
    SetLoop(LoopMode),
    Shutdown,
}
```

A command handler sends a message and waits only for a bounded response/acknowledgement. It does not perform the playback transition itself.

## Voice join flow

1. `/play` looks up the invoking user's current voice channel.
2. The command requests a join through the application loop.
3. Talos's `VoiceControl` queues the Gateway voice-state update.
4. Talos's `VoiceJoin` collects Discord's bot voice state and voice server dispatches in either order.
5. A dedicated worker runs the Talos voice session alongside playback controls and the decoder stream.
6. Playback begins after Talos emits `EncryptionReady`.

The runtime uses one Gateway shard. Talos associates each voice control channel with its owning shard.

## DAVE boundary

Normal Discord voice channels require DAVE/E2EE. DAVE therefore belongs before RTP packetization/transport encryption in the encoded-media path.

Target send pipeline:

```text
source
  -> decode/resample
  -> Opus encode (48 kHz stereo)
  -> DAVE encoded-frame protection
  -> RTP header/sequence/timestamp
  -> RTP transport AEAD
  -> UDP send
```

Sonoryn supplies complete Opus packets and a per-channel sample count. Talos handles the media transforms and UDP transport.

## Audio pipeline

The player consumes a stream of already encoded Discord-compatible Opus frames. Source resolution and decoding are separate concerns.

Baseline media format:

- 48,000 Hz.
- Stereo.
- Opus.
- 20 ms frames.
- RTP timestamp step: 960 samples.

Decoder execution must not happen on the Tokio core worker that is polling Discord Gateway/Voice Gateway sockets. External decoders or CPU-heavy Rust decode/encode loops should be isolated with subprocess I/O or blocking/worker execution as appropriate.

The decoder-to-player channel is bounded so a fast producer cannot buffer an entire track in memory.

## Resolver boundary

Commands submit a query, not a playable URL.

```rust,ignore
#[async_trait]
pub trait TrackResolver: Send + Sync {
    async fn resolve(&self, query: &str) -> Result<ResolvedTrack>;
}
```

`ResolvedTrack` contains stable display metadata and enough information to obtain media for immediate playback. Short-lived signed CDN/media URLs are treated as ephemeral and are never the durable track identity.

## Command behavior

### `/play`

- Guild-only.
- Requires the invoker to be in voice unless Sonoryn is already in an allowed control context.
- Defers promptly when resolution may exceed Discord's initial response window.
- Resolves off the Gateway task.
- Creates/uses the guild player.
- Enqueues the result.
- Responds with whether the track started immediately or which queue position it received.

### Control commands

`/skip`, `/pause`, `/resume`, `/stop`, and `/leave` validate guild/player/voice context before mutating state. The policy should eventually be centralized rather than duplicated in every command.

## Shutdown

Shutdown order:

1. Stop accepting new player mutations.
2. Ask guild players to terminate decoders and stop playback.
3. Flush required final silence frames when appropriate.
4. Close voice sessions.
5. Send main-Gateway voice disconnects where possible.
6. Drain/finish command tasks.
7. Shut down the main Gateway.

No detached player or decoder task should survive process shutdown.

## Observability

Useful structured fields:

- guild ID;
- command path;
- player state transition;
- queue length;
- source kind;
- track duration;
- resolve/decode/startup latency;
- voice reconnect outcome;
- underrun count.

Never log:

- Discord bot tokens;
- interaction tokens;
- Voice Gateway tokens;
- DAVE keys/MLS secrets;
- RTP transport keys;
- signed source media URLs when they contain credentials/tokens;
- raw encrypted or decrypted media frames.
