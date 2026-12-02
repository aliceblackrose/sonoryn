//! In-process Rust audio decoder boundary.

mod native;

use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
    time::Duration,
};

use gloamwire::voice::{VoiceOpusFrame, VoiceOpusFrameDuration, VoiceResult};
use thiserror::Error;

use super::PlayableMedia;

/// Complete owned Opus packet produced by the decoder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedOpusFrame {
    payload: Vec<u8>,
    duration: VoiceOpusFrameDuration,
}

impl EncodedOpusFrame {
    #[must_use]
    pub fn new(payload: Vec<u8>, duration: VoiceOpusFrameDuration) -> Self {
        Self { payload, duration }
    }

    #[must_use]
    pub fn payload(&self) -> &[u8] {
        &self.payload
    }

    #[must_use]
    pub const fn duration(&self) -> VoiceOpusFrameDuration {
        self.duration
    }

    /// Transfers the packet to a voice driver without copying its payload.
    #[must_use]
    pub fn into_payload(self) -> Vec<u8> {
        self.payload
    }

    /// Borrows this owned packet as Gloamwire's voice-send boundary.
    pub fn as_voice_frame(&self) -> VoiceResult<VoiceOpusFrame<'_>> {
        VoiceOpusFrame::new(&self.payload, self.duration)
    }
}

#[derive(Debug, Error)]
pub enum DecodeError {
    #[error("decoder I/O failed: {0}")]
    Io(#[from] io::Error),

    #[error("media server returned HTTP {0}")]
    MediaHttpStatus(u16),

    #[error("native audio decoder: {0}")]
    Native(&'static str),
}

/// Playback controls applied when a decoder stream starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecodeOptions {
    start_at: Duration,
    volume_percent: u8,
}

impl Default for DecodeOptions {
    fn default() -> Self {
        Self {
            start_at: Duration::ZERO,
            volume_percent: 100,
        }
    }
}

impl DecodeOptions {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub const fn with_start_at(mut self, start_at: Duration) -> Self {
        self.start_at = start_at;
        self
    }

    /// Sets attenuation in the inclusive `0..=100` range.
    ///
    /// Values above 100 are clamped so this option never amplifies the source
    /// and therefore cannot introduce clipping through gain above unity.
    #[must_use]
    pub const fn with_volume_percent(mut self, volume_percent: u8) -> Self {
        self.volume_percent = if volume_percent > 100 {
            100
        } else {
            volume_percent
        };
        self
    }

    #[must_use]
    pub const fn start_at(self) -> Duration {
        self.start_at
    }

    #[must_use]
    pub const fn volume_percent(self) -> u8 {
        self.volume_percent
    }
}

/// Per-playback gain control shared with the native PCM worker.
#[derive(Debug, Clone)]
pub struct LiveVolume(Arc<AtomicU8>);

impl LiveVolume {
    #[must_use]
    pub fn new(percent: u8) -> Self {
        Self(Arc::new(AtomicU8::new(percent.min(100))))
    }

    pub fn set(&self, percent: u8) {
        self.0.store(percent.min(100), Ordering::Relaxed);
    }

    #[must_use]
    pub fn percent(&self) -> u8 {
        self.0.load(Ordering::Relaxed)
    }
}

/// Opens a stream of 48 kHz stereo Opus packets with fixed 20 ms durations.
#[derive(Debug, Clone, Default)]
pub struct AudioDecoder {
    ipv4_only: bool,
    live_volume: Option<LiveVolume>,
}

impl AudioDecoder {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn with_ipv4_only(mut self, ipv4_only: bool) -> Self {
        self.ipv4_only = ipv4_only;
        self
    }

    /// Bind a fresh live gain control to one playback.
    #[must_use]
    pub fn with_live_volume(self, percent: u8) -> (Self, LiveVolume) {
        let volume = LiveVolume::new(percent);
        (
            Self {
                live_volume: Some(volume.clone()),
                ..self
            },
            volume,
        )
    }

    pub fn open(&self, media: &PlayableMedia) -> Result<AudioStream, DecodeError> {
        self.open_with_options(media, DecodeOptions::default())
    }

    pub fn open_with_options(
        &self,
        media: &PlayableMedia,
        options: DecodeOptions,
    ) -> Result<AudioStream, DecodeError> {
        native::NativeStream::open(
            media,
            options,
            self.ipv4_only,
            self.live_volume
                .clone()
                .unwrap_or_else(|| LiveVolume::new(options.volume_percent())),
        )
        .map(|stream| AudioStream { stream })
    }
}

/// Pull-based encoded stream. Playback owns pacing and backpressure.
#[derive(Debug)]
pub struct AudioStream {
    stream: native::NativeStream,
}

impl AudioStream {
    pub async fn next_frame(&mut self) -> Result<Option<EncodedOpusFrame>, DecodeError> {
        self.stream.next_frame().await
    }

    pub async fn shutdown(&mut self) -> Result<(), DecodeError> {
        self.stream.cancel();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{AudioDecoder, AudioStream, DecodeOptions, LiveVolume};

    #[test]
    fn decode_options_default_to_full_volume_at_start() {
        let options = DecodeOptions::default();
        assert_eq!(options.start_at(), Duration::ZERO);
        assert_eq!(options.volume_percent(), 100);
    }

    #[test]
    fn decode_options_preserve_mute_and_seek() {
        let position = Duration::from_millis(1234);
        let options = DecodeOptions::new()
            .with_start_at(position)
            .with_volume_percent(0);
        assert_eq!(options.start_at(), position);
        assert_eq!(options.volume_percent(), 0);
    }

    #[test]
    fn live_volume_is_shared_clamped_and_isolated_per_playback() {
        let first = LiveVolume::new(80);
        let worker = first.clone();
        let second = LiveVolume::new(50);
        first.set(0);
        assert_eq!(worker.percent(), 0);
        worker.set(200);
        assert_eq!(first.percent(), 100);
        assert_eq!(second.percent(), 50);
    }

    #[test]
    fn decoder_and_stream_can_move_between_runtime_tasks() {
        fn assert_send<T: Send>() {}
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<AudioDecoder>();
        assert_send::<AudioStream>();
    }
}
