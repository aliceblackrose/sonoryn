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

- [x] Implement a bounded, cancellation-aware HTTPS media source with validated
      range responses, redirects, timeouts, IPv4 configuration, and redacted errors.
- [ ] Add container/codec hints to ephemeral PlayableMedia and codec-aware
      Strawcore selection; retain supported AAC and muxed alternatives.
- [ ] Evaluate and pin Rust demux, decode, resample, and Opus encode crates
      after API, conformance, licensing, and dependency-tree review.
- [ ] Implement WebM/Opus and MP4/AAC transcoding to 48 kHz stereo, 960 samples
      per channel per packet. Test mono, stereo, resampling, attenuation and EOF.
- [x] Keep FFmpeg available for comparison while testing a native opt-in backend.

Experimental direct playback: build with `cargo build --features native-audio`
and set `SONORYN_AUDIO_BACKEND=native`. Initial implementation uses pinned
Symphonia 0.5.5, opus-pure 0.2.4 and Rubato 0.16.2. These are API-reviewed,
not conformance- or build-validated in the editing environment. Only strict
HTTP 206 sources are accepted. Seek currently decodes and discards from the
start, so long seeks may exceed the existing stall deadline.
The backend retains a maximum of one extra encoded frame and 256 KiB range cache.
Native audio work is bounded to 64 blocking workers; dropping the stream closes
its channel and signals cancellation, but an in-flight HTTP request may finish
before the worker exits. FFmpeg is still the default.

## Phase 3 — Opus passthrough and playback parity

Added local generated WAV fixtures (48 kHz stereo and 44.1 kHz mono), seek
and EOF-padding checks, cancellation checks, and Opus header validation. These
must pass CI before being considered verified. Passthrough is deliberately not
enabled yet: packet duration alone does not establish correct pre-skip, final
padding, gain, or seek behaviour. The native path always transcodes for now.
The resolver ranks advisory WebM/MP4 MIME hints only in native mode, and the
decoder still probes actual bytes. Ephemeral media Debug output is redacted.

- [ ] Validate packet duration, channel mapping, gain, delay, pre-roll and
      seek boundaries before passthrough; transcode incompatible packets.
- [ ] Verify seek, pause, skip, volume, restart recovery, HTTP failure
      classification, bounded buffering and worker cancellation.
- [ ] Test local media fixtures and deterministic mock HTTP responses; validate
      live Discord audio and measure CPU, memory and startup latency.

## Phase 4 — Segmented sources

Experimental fMP4 HLS source added with bounded manifest/segment downloads,
trusted relative/absolute URI resolution, one-level audio rendition selection,
sequence tracking, and limited live refresh. Unsupported MPEG-TS, encrypted
playlists, byte ranges, discontinuities, LL-HLS and live seeking fail explicitly.
This path is not yet tested against real fMP4 streams or YouTube HLS. A single
segment (up to 8 MiB) and the bounded manifest plan are buffered at a time.

- [ ] Support HLS/manifest fallback, segment formats, live refresh,
      discontinuities, and bounded retries where supported by Strawcore.
- [ ] Verify behavior for live and on-demand sources before switching defaults.

## Phase 5 — Remove FFmpeg

An experimental FFmpeg-free compile configuration is available:
`cargo run --no-default-features --features native-audio`. It compiles out the
legacy decoder, FFmpeg-only error variants and public exports, startup and
health subprocess checks, and Sonoryn's direct Tokio process feature. Native is
the implicit selection in this build; unsupported explicit selections fail
startup. With both features, FFmpeg stays the default. CI now includes native-only
and default backend checks. The existing install/update scripts and default
FFmpeg feature remain pending full playback parity, CI and live voice validation.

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

### Native live volume control

Native playback uses a per-playback shared atomic gain, sampled once per Opus
packet immediately before encoding. Changing volume does not cancel the worker,
refresh media URLs, seek from the beginning, reset the pacer or finish speaking.
Already buffered packets retain their old gain. FFmpeg retains restart-based
volume handling. Live validation of volume, mute, and restore remains required.
