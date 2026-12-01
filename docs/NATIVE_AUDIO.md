# Native audio migration

Goal: remove the FFmpeg executable and native audio codec dependency without
changing Gloamwire's voice transport, DAVE, or durable playback state. This is
an audio-only migration; existing native non-audio dependencies remain.

## Phase 1 — Backend boundary

- [x] Separate the FFmpeg implementation from common frame and option types.
- [x] Route the voice worker through AudioDecoder / AudioStream.
- [x] Preserve legacy FFmpeg exports during migration.
- [x] Preserve existing FFmpeg arguments, packet parser, error classification,
      and task cancellation; add contract tests.
- [ ] Pass formatting, tests, Clippy, and documentation CI.

## Phase 2 — Native direct-media playback

- [ ] Implement a bounded, cancellation-aware HTTPS media source with validated
      range responses, redirects, timeouts, IPv4 configuration, and redacted errors.
- [ ] Add container/codec hints to ephemeral PlayableMedia and codec-aware
      Strawcore selection; retain supported AAC and muxed alternatives.
- [ ] Evaluate and pin Rust demux, decode, resample, and Opus encode crates
      after API, conformance, licensing, and dependency-tree review.
- [ ] Implement WebM/Opus and MP4/AAC transcoding to 48 kHz stereo, 960 samples
      per channel per packet. Test mono, stereo, resampling, attenuation and EOF.
- [ ] Keep FFmpeg available for comparison while testing a native opt-in backend.

## Phase 3 — Opus passthrough and playback parity

- [ ] Validate packet duration, channel mapping, gain, delay, pre-roll and
      seek boundaries before passthrough; transcode incompatible packets.
- [ ] Verify seek, pause, skip, volume, restart recovery, HTTP failure
      classification, bounded buffering and worker cancellation.
- [ ] Test local media fixtures and deterministic mock HTTP responses; validate
      live Discord audio and measure CPU, memory and startup latency.

## Phase 4 — Segmented sources

- [ ] Support HLS/manifest fallback, segment formats, live refresh,
      discontinuities, and bounded retries where supported by Strawcore.
- [ ] Verify behavior for live and on-demand sources before switching defaults.

## Phase 5 — Remove FFmpeg

- [ ] Make the native backend default once parity and CI gates pass.
- [ ] Remove FFmpeg implementation and compatibility exports, executable
      preflight, health check, install/update requirements and obsolete tests.
- [ ] Confirm playback without FFmpeg on PATH and update documentation.

## Invariants

The voice worker keeps its two-frame channel, 20 ms position accounting,
voice pacing, DAVE protection, recovery policy, and stall timeout. Signed
media URLs and request headers must not be persisted or emitted in logs.
Dropping a native stream must cancel its worker cooperatively: aborting a
Tokio blocking task alone is insufficient. Tests must use authorized media
or local fixtures; the migration must not weaken source access controls.
