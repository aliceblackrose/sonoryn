# Sonoryn

**A self-hosted Discord music bot written in Rust, with native audio streaming and DAVE voice encryption.**

Play music from YouTube URLs or search queries, manage per-server queues through slash commands and an interactive player, and recover playback after restarts. Sonoryn processes audio in-process, without requiring FFmpeg, Lavalink, or a separate media extractor executable.

[![CI](https://github.com/aliceblackrose/sonoryn/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/aliceblackrose/sonoryn/actions/workflows/ci.yml)
![Rust 1.98](https://img.shields.io/badge/Rust-1.98-orange)
![DAVE](https://img.shields.io/badge/Discord-DAVE-5865F2)
![Status](https://img.shields.io/badge/status-working%20prototype-yellow)

[Features](#features) · [Quick start](#quick-start) · [Commands](#commands) · [Architecture](#architecture) · [Roadmap](ROADMAP.md)

> [!IMPORTANT]
> Sonoryn is a **working development prototype**, not a production-ready music service. Native DAVE interoperability, source compatibility, and playback reliability still need broader validation. License selection is pending; see [License](#license).

## Features

- **Native Rust audio:** in-process decoding, resampling, volume control, and Opus encoding. No external audio transcoder or encoder.
- **Discord DAVE voice encryption:** voice transport through [Gloamwire](https://github.com/aliceblackrose/gloamwire) with a native libdave adapter.
- **YouTube playback:** single-video links, YouTube Music watch URLs, and free-text search with slash-command autocomplete, powered by Strawcore.
- **Interactive music player:** private button-driven dashboard with artwork, playback controls, queue pagination, history, repeat, and volume presets.
- **Per-server playback:** independent guild queues, automatic voice join, shuffle, repeat, seeking, and track reordering.
- **Persistent playback:** bundled SQLite stores queue and playback state and supports restart recovery.
- **Automatic idle disconnect:** leaves voice after five minutes with no active track and an empty queue.
- **Self-hosted deployment:** Linux installer and updater, configurable logging, and no separate database server.

## Quick start

### Prerequisites

- A Discord application and bot created in the [Discord Developer Portal](https://discord.com/developers/applications).
- Install the bot in your test server with the `bot` and `applications.commands` scopes and appropriate channel permissions, including Connect and Speak in the target voice channel.
- Rust 1.98 (selected by `rust-toolchain.toml`), Git, a C/C++ toolchain, CMake, pkg-config, and OpenSSL 3 development headers.
- Network access to Discord, supported media sources, and the pinned Git dependencies.

Keep your Discord bot token private. Never commit it to the repository or include it in a bug report.

### Option A: Linux installer

Clone the repository and run the included installer as a normal user (not with sudo):

```bash
git clone https://github.com/aliceblackrose/sonoryn.git
cd sonoryn
bash install.sh
```

The installer builds Sonoryn from source and installs a launcher under `~/.local/bin`. It supports apt, dnf, and pacman for system dependencies; use `bash install.sh --skip-deps` if the prerequisites are already installed.

Edit the configuration file created by the installer:

```bash
nano "${XDG_CONFIG_HOME:-$HOME/.config}/sonoryn/.env"
```

Set `DISCORD_TOKEN` and optionally `SONORYN_DEV_GUILD_ID`, then start the bot:

```bash
~/.local/bin/sonoryn
```

Add `~/.local/bin` to your PATH if you want to launch it using just `sonoryn`.

To update an existing installation, fetch the latest source and run:

```bash
git pull --ff-only
bash update.sh
```

The updater builds before replacing the installed executable, preserves the configuration, and saves the previous binary. It restarts an already-active user service named `sonoryn.service` if present; it does not create a service or start a stopped one. Use `--no-restart` to update without an automatic restart. Both scripts accept `SONORYN_REF` to select a different source branch.

### Option B: Run from source

```bash
git clone https://github.com/aliceblackrose/sonoryn.git
cd sonoryn
cp .env.example .env
chmod 600 .env
```

Edit `.env` with your own configuration, using the example below:

```bash
DISCORD_TOKEN="your-bot-token"
SONORYN_DEV_GUILD_ID="your-test-server-id"
RUST_LOG="sonoryn=info,gloamwire=info,gloam_commands=info"
```

Sonoryn reads environment variables, not dotenv files directly. In Bash, load your trusted local configuration before running Cargo:

```bash
set -a
source .env
set +a
cargo run
```

### Start listening

Join a normal Discord voice channel and try:

```text
/health
/play never gonna give you up
/player
/queue
/pause
/resume
/skip
/stop
/leave
```

Only resolve and play content you are authorized to use. Access to upstream media is not guaranteed.

## Interactive player

Run `/player`, or select **Open player** after adding a track, to open the ephemeral music dashboard.

| Panel | Controls |
| --- | --- |
| Player | Artwork, duration, source, requester, upcoming track, repeat mode, and **Open source** |
| Playback | Add track, Previous, Pause, Resume, Skip, Restart track |
| Queue | Paginated track list with Earlier, Later, Refresh, and Shuffle |
| History | Recent playback history |
| Mixer | Mute and 25/50/75/100% volume presets |

**Add track** opens a Discord form for a song name or URL. **Repeat** cycles through Off, Track, and Queue. Panels refresh on interaction, not continuously, and always act on the live guild player rather than an older track shown in a message.

Browsing does not require the same voice channel, but playback and queue mutations do. Destructive stop/clear remains an explicit slash command.

## Commands

Sonoryn uses slash commands exclusively. No prefix-command parser is required.

| Command | Description |
| --- | --- |
| `/play <query>` | Search for a track or add a URL; automatically join your voice channel |
| `/player` | Open the interactive music dashboard |
| `/nowplaying` | Open the player for the active track |
| `/pause` / `/resume` | Pause or resume playback |
| `/skip` | Skip the current track |
| `/previous` | Return to the previous track |
| `/seek <position>` | Seek using seconds, M:SS, or H:MM:SS (for supported media) |
| `/volume` | Set playback volume from 0 to 100% |
| `/stop` | Stop playback and clear the queue |
| `/queue` | Inspect current and upcoming tracks |
| `/queue-page` | Browse a page of queued tracks |
| `/remove <position>` | Remove a queued track |
| `/move <from> <to>` | Reorder queued tracks |
| `/shuffle` | Shuffle queued tracks |
| `/loop` | Show or change repeat mode: off, track, or queue |
| `/history` | Show recent playback history |
| `/playlist` | Bounded playlist command; expansion is currently unsupported by the resolver |
| `/join` / `/leave` | Connect to or disconnect from voice |
| `/help` | Explore music commands |
| `/health` | Report the runtime backend (does not probe upstream media) |
| `/ping` / `/voice` | Gateway and voice-state diagnostics |

Queue positions are one-based and refer only to the queued entries under **Queue**. The currently playing track is not position 1.

## Supported media and project status

| Capability | Current support |
| --- | --- |
| YouTube watch, Shorts, and YouTube Music watch URLs | Supported for resolution |
| Free-text track search | Supported |
| YouTube playlist expansion | Not supported by the current extractor |
| Non-YouTube sources | Not supported |
| Live URLs | Recognized; live playback needs broader validation |
| Seeking and HLS playback | Direct-media packet seeking with sequential fallback; HLS limited by media format and source compatibility |
| Production deployment and sharding | Not ready |

Direct sources require validated HTTP range responses. Segmented playback supports a limited subset of unencrypted fragmented MP4 HLS. See [Native audio migration](docs/NATIVE_AUDIO.md) for format coverage and known limitations.

## Configuration

| Environment variable | Purpose |
| --- | --- |
| `DISCORD_TOKEN` | Required Discord bot token |
| `SONORYN_DEV_GUILD_ID` | Optional development guild for fast guild-scoped slash-command registration; omit for global registration |
| `RUST_LOG` | Logging filter; example: `sonoryn=info,gloamwire=info,gloam_commands=info` |
| `SONORYN_DATABASE_PATH` | Override the default SQLite database location |
| `SONORYN_RESOLVER_IPV4_ONLY` | Set to `1` to restrict resolver and native media HTTP connections to IPv4 |
| `SONORYN_OPUS_COMPLEXITY` | Encoder CPU/quality trade-off, 0–10 (default 6; set 9 for the previous default) |

The default database location is `$XDG_STATE_HOME/sonoryn/sonoryn.sqlite3`, falling back to `$HOME/.local/state/sonoryn/sonoryn.sqlite3`.

The resolver normally uses system address-family selection. The IPv4-only option can help diagnose broken or incorrectly geolocated IPv6 connectivity; it does not alter host networking or Discord transport, and it does not guarantee media availability. Contact your hosting provider about incorrect IP geolocation.

### Persistent playback and restart recovery

Every two seconds, Sonoryn checkpoints the queue, current track, playback history, repeat mode, voice channel, volume, pause state, and latest playback position. SIGTERM (including a systemd restart) and Ctrl-C trigger a final checkpoint.

At startup, a saved nonempty session reconnects once its guild is available if another user is present in the saved voice channel. Otherwise, the queue and current track remain available for a manual join. `/leave` removes voice recovery state and clears playback; `/stop` clears playback without starting another song on restart.

Restart recovery establishes a fresh voice connection, resolves a fresh media URL, and seeks to the saved position. Live transport, encryption, and decoder state are not preserved. Expect a short interruption and potentially a few seconds of replay after an abrupt crash.

Persistent data includes track requests and Discord user/channel IDs, not bot tokens or temporary voice/media credentials. Keep the database private; back it up using SQLite's backup mechanism or copy it while the bot is stopped.

### Runtime capacity

| Resource | Fixed default |
| --- | ---: |
| Outstanding tracks per guild (including the current track) | 250 |
| Outstanding tracks across all guilds | 10,000 |
| Simultaneous pending or established voice sessions | 64 |

Playlist additions are all-or-nothing at capacity, and history replay is subject to the same queue limits. Existing oversized saved queues can drain but cannot grow until capacity is available. These are admission safeguards, not guarantees of host capacity.

An idle voice worker disconnects after five minutes without an active track or queued entries; paused playback is considered active. New queued work at the timeout boundary is rechecked before disconnecting.

## Architecture

Sonoryn is intentionally **protocol-first**. It does not introduce a second Discord transport abstraction:

| Component | Responsibility |
| --- | --- |
| [Gloamwire](https://github.com/aliceblackrose/gloamwire) | Discord Gateway, REST, voice framing and transport |
| [gloam-macro-commands](https://github.com/aliceblackrose/gloam-macro-commands) | Slash-command declaration and dispatch |
| [Strawcore](https://git.sulkta.com/Sulkta-OSS/strawcore) | Native track metadata and media URL resolution |
| Symphonia, Rubato, opus-pure, m3u8-rs | In-process decoding, resampling, encoding, and HLS parsing |
| [libdave-rs](https://github.com/mineygg/libdave-rs) / libdave | MLS and DAVE media cryptography |
| Sonoryn | Playback, queue policy, source coordination, persistence, and user experience |

### Playback pipeline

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

A 25-frame playback channel plus a 25-frame startup/recovery reserve (up to one second of encoded audio, plus the native channel) backpressures the decoder and absorbs short stalls while the voice worker continues polling Voice Gateway heartbeats and DAVE events. Direct media URLs are resolved immediately before decoding; queue state stores public locators and metadata rather than short-lived signed CDN URLs. Strawcore's synchronous extraction API runs in a bounded blocking worker pool.

### Native audio and DAVE

All builds use the same native Rust audio implementation. Use a release build (`cargo run --release`) for real-time playback; the Linux installer already builds in release mode. Opus remains at a 96 kbps target with 20 ms frames; lower encoder complexity reduces CPU work but can affect audio quality. Volume changes may take longer to drain through the larger bounded buffer. Startup and underrun recovery collect up to 500 ms of encoded audio before restarting the frame clock; short tracks drain immediately when their terminal event arrives. Debug logs report slow media range downloads, while warnings identify decoder underruns and delayed voice sends. Direct HTTPS playback overlaps the next 256 KiB download with decoding, with one speculative range per source and up to 16 concurrent background requests. The PCM pipeline also reuses resampling buffers and processes native-rate audio in spans. Debug logs identify read-ahead waits without exposing media URLs. The empty `native-audio` Cargo feature remains for compatibility with older build commands. Volume is applied in-process before Opus encoding without restarting playback.

Sonoryn uses Gloamwire's backend-neutral DAVE interface with a pinned `libdave-rs` adapter to native libdave. Voice joins require DAVE protocol version 1 or higher and wait for an encryption ratchet before playback begins. Sonoryn does not implement bespoke cryptography, and the previous bundled Davey backend is no longer used.

The native backend migration remains experimental pending dependency review, CI, and real-world Discord voice interoperability testing.

### Design principles

- Rust 1.98, Edition 2024.
- Own the Gateway loop rather than using `Framework::run()`, because music requires `GUILD_VOICE_STATES` and outbound voice-state updates.
- One Gloamwire package identity across the dependency graph. Keep the Gloamwire source and revision aligned with `gloam-commands` when updating dependencies.
- Per-guild playback actors/tasks with explicit commands rather than scattered shared mutable playback state.
- Separate source resolution, decoding, DAVE media protection, RTP transport, and queue policy.
- Never persist ephemeral signed media URLs.
- Pin Git dependencies, including Strawcore (currently revision `b231c84d9a`). The interactive UI uses the message-button API introduced in [Gloamwire PR #47](https://github.com/aliceblackrose/gloamwire/pull/47); update stale local dependency locks as necessary.

## Development

```bash
cargo fmt --all --check
cargo test --all-targets
cargo clippy --all-targets -- -D warnings
cargo doc --no-deps
bash -n install.sh && bash -n update.sh
```

The [CI workflow](.github/workflows/ci.yml) also checks that the dependency graph resolves exactly one Gloamwire package identity.

Further documentation:

- [Architecture and runtime ownership](docs/ARCHITECTURE.md)
- [Native audio migration and format coverage](docs/NATIVE_AUDIO.md)
- [Implementation audit](docs/AUDIT.md)
- [Development roadmap](ROADMAP.md)

## Roadmap

Core music playback, interactive controls, and playback checkpointing are implemented at prototype level. Remaining work includes reliability, voice reconnection, broader source and codec compatibility, playlist expansion, sharding, durable guild settings, deployment tooling, and live Discord validation.

See the [full roadmap](ROADMAP.md) for phased milestones. Report reproducible problems or discuss proposed improvements in [GitHub Issues](https://github.com/aliceblackrose/sonoryn/issues). Include the commit, platform, command, and relevant redacted logs.

## License

License selection is pending. Public source availability does not constitute an open-source license for Sonoryn.

Strawcore 0.1 is GPL-3.0-or-later; review the resulting combined-work distribution obligations before distributing a Sonoryn binary. The native audio and DAVE migrations do not select a license for Sonoryn.
