# Native audio pipeline

Sonoryn uses one in-process Rust audio implementation. Gloamwire owns Discord
voice transport; the DAVE adapter and bundled SQLite remain native non-audio
dependencies.

## Direct playback

- Symphonia demultiplexes WebM and MP4; supported audio is decoded, normalized,
  resampled with Rubato, and encoded as 48 kHz stereo, 20 ms Opus by opus-pure.
- The HTTPS source uses validated range responses and a 256 KiB cache.
- Up to 64 blocking decoder workers are admitted; dropping playback closes
  its channel and signals cancellation. An in-flight HTTP read may finish
  before the worker exits.
- The resolver ranks advisory WebM/MP4 MIME hints; the decoder probes the
  actual bytes. Signed media URLs and headers must never be logged or persisted.

## Volume and playback controls

A per-playback shared atomic gain is read once per Opus packet before encoding.
Volume changes do not reopen media, cancel the decoder, reset the pacer or
finish speaking. Buffered packets retain their previous gain. Tests exercise
gain changes, mute, restoration and independent control handles.

Seeking currently decodes and discards samples from the beginning. Long seeks
may hit the stall deadline. Opus passthrough is not enabled because pre-skip,
padding, gain, packet duration and seek semantics require validation.

## Segmented playback

The bounded HLS implementation handles a subset of unencrypted fragmented MP4
playlists, trusted relative URLs, rendition selection, sequence tracking and
limited live refresh. MPEG-TS, encrypted playlists, byte ranges, discontinuities,
low-latency HLS and live seeking are unsupported. Actual HLS fixture and live
playback validation remain outstanding.

## Building and deployment

```bash
cargo build --release
cargo run --release
```

The former `native-audio` build feature remains an empty compatibility alias;
there is no alternative audio backend and no backend selection environment
variable is needed. Existing installer/updater configurations remain usable;
the scripts default to main, with `SONORYN_REF` available to select a branch.

## Remaining validation

- [ ] Validate live Discord volume changes, pause/resume, seeking, recovery,
      queue transitions, and cancellation.
- [ ] Add deterministic HTTP range and malformed-container fixtures.
- [ ] Validate HLS format coverage and long-running live refresh.
- [ ] Measure CPU, memory, startup latency and audio quality.
- [ ] Review codec conformance and dependencies.

The voice worker retains its two-frame channel, 20 ms position accounting,
voice pacing, DAVE protection, bounded recovery and stall timeout. Tests must
use authorized media or local fixtures.

## Experimental gapless transitions

The voice worker may prepare one next track per guild near the end of a known-duration track, with four speculative decoders allowed globally. On successful natural completion it revalidates the next track against the authoritative queue and retains speaking state and frame pacing only when a prepared encoded frame is ready. Failed preparation falls back to normal startup. Individual tracks are still encoded independently and final partial PCM frames may be padded; sample-accurate album continuity is not guaranteed.
