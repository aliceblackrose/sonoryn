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

Direct media seeking uses the container time base and a packet seek with 120 ms
of requested preroll, then discards residual decoded PCM. The first selected
packet is checked against the requested seek point. If packet seeking fails,
the source is reopened from the beginning and sequential seeking is used;
long fallback seeks may still hit the stall deadline. HLS remains sequential. Opus passthrough is not enabled because pre-skip,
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

The voice worker uses a 25-frame channel and a bounded 25-frame startup/underrun reserve, 20 ms position accounting,
voice pacing, DAVE protection, bounded recovery and stall timeout. Tests must
use authorized media or local fixtures.
