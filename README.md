# Sonoryn

Sonoryn is a Rust Discord music bot built directly on [Gloamwire](https://github.com/aliceblackrose/gloamwire) for Discord Gateway, REST, and voice transport, with [gloam-macro-commands](https://github.com/aliceblackrose/gloam-macro-commands) providing the slash-command layer.

The project is intentionally protocol-first. Sonoryn does not introduce a second Discord transport abstraction: Discord lifecycle, REST, voice transport, and protocol behavior stay in Gloamwire; command declaration and dispatch stay in `gloam-commands`; Sonoryn owns music-specific state, playback, queueing, source resolution, and user experience.

## Status

**Working-prototype stage.**

The prototype owns the Discord Gateway loop, joins normal voice channels through Gloamwire's DAVE voice session, resolves YouTube URLs/free-text searches with Strawcore, transcodes media to 48 kHz stereo 20 ms Opus frames using an in-process Rust audio pipeline, and sends those frames through Gloamwire's DAVE → RTP → transport-encryption path. Connected guild voice workers automatically disconnect after five minutes with no active track and an empty queue; paused playback remains active and is not considered idle.

Implemented prototype commands:

- `/play <query>` — resolve and enqueue a URL or search query and automatically join the invoker's voice channel.
- `/skip` — cancel the current decoder and advance the FIFO queue.
- `/voteskip` — request a strict majority of listeners to skip the current track.
- `/clear` — remove upcoming tracks while keeping the current song.
- `/repeat` — toggle track repeat; `/loop` retains all loop modes.
- `/summon` — alias for `/join`.
- `/version` — show the application version.
- `/np` — alias for `/nowplaying`.
- `/superplay mode query` — play a song next, jump to a song, or enqueue a playlist in original, reversed, or shuffled order (up to 25 tracks).
- `/skip to` — optionally skip to an upcoming queue position.
- `/remove position until` — optionally remove an inclusive upcoming queue range.
- `/autopause` — toggle pausing the next queued track after natural completion; `/resume` continues.
- `/managesources` — Manage Server permission required; show or edit semicolon-separated domain rules for new song and playlist requests. Deny rules win. An empty allowlist permits any supported source. Existing queue/history entries are unaffected. Settings persist in SQLite.
- `/pause` and `/resume` — pause/resume frame consumption without blocking Voice Gateway/DAVE processing.
- `/stop` — cancel playback and clear the guild queue.
- `/remove <position>` — remove a queued track by its one-based queue position.
- `/move <from> <to>` — reorder queued tracks without touching the current track.
- `/queue` — inspect the current and queued tracks.
- `/nowplaying` — open the interactive player for the active track.
- `/player` — open the private, button-driven music dashboard.
- `/join` and `/leave` — explicitly manage the guild voice session.
- `/health` — report the native resolver and audio pipeline.
- `/ping` and `/voice` — basic Gateway/voice-state diagnostics.

Queue-mutating commands use the same authoritative same-voice-channel check as playback controls. Their positions refer only to the queued entries shown under `Queue:`; the current track is not position 1.

The remaining roadmap work is reliability, richer controls, persistence, sharding, and real-world Discord validation/hardening; the current target is a development prototype, not a production music service.

### Interactive player

Open `/player` once, or use **Open player** after adding a track. The panel provides:

- **Add track** opens a Discord form for a song name or URL, sharing the same resolution and voice-join path as `/play`.
- **Previous**, **Pause**, **Resume**, **Skip**, and **Restart track** operate on the current guild player.
- **Queue** browses pages with Earlier, Later, and Refresh; pages are clamped if the queue shrinks.
- **Shuffle**, **Repeat** (Off → Track → Queue), **History**, and **Mixer** (mute or 25/50/75/100% presets) are available without another command.
- The Player tab shows track artwork, duration, source, requester, upcoming track, and repeat mode. **Open source** opens its public URL.

Panels are ephemeral and refresh on interaction, not continuously. Playback and queue changes require the same voice channel as the bot; browsing does not. Controls always act on the live guild player, not a historical track shown on an old message. Destructive stop/clear remains an explicit slash command. Slash commands continue to work.

The interactive UI uses Gloamwire's message-button API from [PR #47](https://github.com/aliceblackrose/gloamwire/pull/47). Keep the shared Gloamwire dependency on the same source as `gloam-commands`; update the Git dependency if building with an older local lockfile.

## Design rules

- Rust 1.98, Edition 2024.
- Slash commands only; no prefix-command parser.
- One Gloamwire version throughout the dependency graph.
- Sonoryn owns its Gateway loop instead of using `Framework::run()`, because music requires `GUILD_VOICE_STATES` and outbound voice-state updates.
- Per-guild playback runs as an actor/task with explicit commands rather than shared mutable playback state scattered across command handlers.
- Source resolution, decoding, DAVE media protection, RTP transport, and queue policy remain separate layers.
- No bespoke cryptography in Sonoryn. The application-owned adapter delegates MLS and media cryptography to native libdave; Gloamwire owns voice framing and transport.
- Direct/signed media URLs are ephemeral and never stored in queue state.

## Prototype data flow

```text
/play <query>
    │
    ├─ TrackResolver (Strawcore metadata)
    │      └─ durable Track metadata / public locator
    │
    ├─ per-guild PlayerManager FIFO
    │
    └─ Voice worker
           ├─ Strawcore direct-media refresh
           ├─ bounded native decoder task
           ├─ 48 kHz stereo / 20 ms Opus
           ├─ VoiceFramePacer
           └─ Gloamwire DaveVoiceSession
                  └─ DAVE → RTP → transport AEAD → Discord UDP
```

The decoder task communicates with the voice worker through a two-frame bounded channel. This keeps the decoder backpressured while the voice worker continues polling Voice Gateway heartbeats and DAVE events.

## Requirements

Install:

- Rust 1.98 (the included `rust-toolchain.toml` selects it);
- a C/C++ toolchain, CMake, pkg-config, and OpenSSL 3 development headers for the DAVE adapter;
- a Discord application/bot with access to the target guild and permission to connect/speak in the target voice channel.

Strawcore is linked into the application; no separate media extractor executable is required. Native resolution supports YouTube watch, short, live and YouTube Music watch URLs, as well as free-text search. Non-YouTube sources are currently unsupported.

Configure:

```text
DISCORD_TOKEN=...
SONORYN_DEV_GUILD_ID=...   # strongly recommended during development
RUST_LOG=sonoryn=info,gloamwire=info,gloam_commands=info
```

`SONORYN_DEV_GUILD_ID` makes slash-command registration guild-scoped so changes appear quickly. Without it, Sonoryn registers commands globally.

## Native audio

Sonoryn uses Symphonia, opus-pure, Rubato and m3u8-rs for all audio processing. No external audio transcoder or encoder is required. Volume is applied in-process before encoding without restarting playback. All builds use this same implementation; the empty `native-audio` feature is retained only for older build commands.

Direct sources require validated HTTP range responses. Segmented playback currently supports a limited subset of unencrypted fragmented MP4 HLS. Seeking, live playback and codec compatibility still need broader validation; see [native audio migration](docs/NATIVE_AUDIO.md).

The Linux installer and updater build the native implementation with ordinary Cargo commands. To test a development branch, set `SONORYN_REF` to its name when invoking the corresponding script.

## Run the prototype

```bash
cargo run
```

Strawcore is pinned to upstream revision `b231c84d9a`. Its synchronous extraction API runs on a bounded blocking worker pool. YouTube playlist expansion is currently unsupported; single-video URLs and searches remain supported. Only resolve and play content you are authorized to use. Access to upstream media is not guaranteed.

Then join a normal voice channel and use, for example:

```text
/health
/play never gonna give you up
/play https://www.youtube.com/watch?v=dQw4w9WgXcQ
/queue
/move 2 1
/remove 2
/pause
/resume
/skip
/stop
/leave
```

Sonoryn resolves direct media immediately before decoding. A queued track therefore stores its public source locator and metadata, not a short-lived CDN URL. When the player becomes idle, Sonoryn keeps the voice session warm for five minutes before disconnecting automatically; new queued work arriving at the timeout boundary is rechecked before the disconnect is allowed to proceed.

## Architecture

See [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) for runtime ownership and data flow, and [`ROADMAP.md`](ROADMAP.md) for implementation phases.

## License

License selection is pending. Strawcore 0.1 is GPL-3.0-or-later; review the resulting combined-work distribution obligations before distributing a Sonoryn binary. This migration does not select a license for Sonoryn.

## Persistent playback and restart recovery

Sonoryn keeps a SQLite database under `$XDG_STATE_HOME/sonoryn/sonoryn.sqlite3` (default: `$HOME/.local/state/sonoryn/sonoryn.sqlite3`). Override it with `SONORYN_DATABASE_PATH` if needed. SQLite is bundled; no database server is required.

Every two seconds, queue order, current track, playback history, repeat mode, channel, volume, pause state and the latest playback position are checkpointed. SIGTERM (including systemd restart) and Ctrl-C trigger a final checkpoint. On startup, a saved nonempty session reconnects after its guild becomes available if another user is present in the saved voice channel. Otherwise the queue and current track remain available for a manual join. An explicit `/leave` removes the voice recovery state and clears playback; `/stop` clears playback without starting another song on restart.

A restart cannot preserve live Discord voice transport, encryption, or decoder state. Sonoryn establishes a fresh voice connection, resolves a fresh media URL and seeks to the saved position. Expect a short audio interruption and potentially a few seconds of replay after an abrupt crash. Persistent data includes track requests and Discord user/channel IDs, not bot tokens or temporary voice/media credentials. Keep the database private and back it up using SQLite's backup mechanism (or copy it while the bot is stopped).

### DAVE backend migration

Sonoryn pins Gloamwire to the same Git revision as `gloam-commands` and uses its backend-neutral DAVE interface. The application supplies a pinned `libdave-rs` adapter to Discord's native libdave; it requires a C++ toolchain, pkg-config, and OpenSSL 3 development headers. Voice joins require DAVE protocol version 1 or higher and wait for an encryption ratchet before starting playback. The old bundled Davey feature is not used. When upgrading the command framework, update both Git revisions together to preserve a single Gloamwire package identity.

This migration is experimental pending native dependency review, CI, and live Discord voice interoperability testing; do not deploy the draft as a production build.

### Resolver network configuration

By default, the HTTP resolver uses the system's normal address-family selection. If your hosting provider has broken or incorrectly geolocated IPv6 connectivity, set `SONORYN_RESOLVER_IPV4_ONLY=1` in the existing Sonoryn environment file and restart. This restricts Strawcore's HTTP client and native audio input connections to IPv4; it does not alter host networking or Discord transport. Contact your provider about incorrect IP geolocation. This setting does not guarantee media availability.

### Runtime capacity limits

Sonoryn admits up to 250 outstanding tracks per guild (including the currently playing track), 10,000 across all guilds, and 64 simultaneous pending or established voice sessions. These are fixed defaults in the source. Playlist additions are all-or-nothing at capacity, and history replay is subject to the same queue limits. Existing saved queues are not truncated; oversized queues can drain normally but cannot grow until capacity is available. These limits are admission safeguards, not a guarantee of host capacity.

Command feature inspiration: [Parrot](https://github.com/aquelemiguel/parrot) (MIT). Sonoryn implements these behaviors independently using its existing player, command framework and voice transport.
