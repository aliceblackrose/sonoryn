//! Backend-neutral audio decoder boundary. FFmpeg remains the implementation
//! until the native pipeline reaches playback parity.

mod ffmpeg;

use std::{io, process::ExitStatus, time::Duration};

use gloamwire::voice::{VoiceOpusFrame, VoiceOpusFrameDuration, VoiceResult};
use thiserror::Error;

use super::PlayableMedia;

pub use ffmpeg::{FfmpegOpusDecoder, FfmpegOpusStream};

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

    /// Borrows this owned packet as Gloamwire's voice-send boundary.
    pub fn as_voice_frame(&self) -> VoiceResult<VoiceOpusFrame<'_>> {
        VoiceOpusFrame::new(&self.payload, self.duration)
    }
}

#[derive(Debug, Error)]
pub enum DecodeError {
    #[error("failed to start FFmpeg backend `{binary}`: {source}")]
    Spawn {
        binary: String,
        #[source]
        source: io::Error,
    },

    #[error("FFmpeg child did not expose its Opus output pipe")]
    MissingStdout,

    #[error("decoder I/O failed: {0}")]
    Io(#[from] io::Error),

    #[error("invalid FFmpeg Ogg/Opus stream: {0}")]
    InvalidOgg(String),

    #[error("FFmpeg exited unsuccessfully with status {status}")]
    ProcessFailed { status: ExitStatus },

    #[error("media server returned HTTP {0}")]
    MediaHttpStatus(u16),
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

/// Compatibility name for the existing FFmpeg-specific API.
pub type FfmpegDecodeOptions = DecodeOptions;

/// Opens a stream of 48 kHz stereo Opus packets with fixed 20 ms durations.
///
/// Backend details stay within this module; playback owns pacing and recovery.
#[derive(Debug, Clone, Default)]
pub struct AudioDecoder {
    backend: FfmpegOpusDecoder,
}

impl AudioDecoder {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Restrict media HTTP connections to IPv4 without changing host networking.
    #[must_use]
    pub fn with_ipv4_only(self, ipv4_only: bool) -> Self {
        Self {
            backend: self.backend.with_ipv4_only(ipv4_only),
        }
    }

    /// Open a stream with default playback controls.
    pub fn open(&self, media: &PlayableMedia) -> Result<AudioStream, DecodeError> {
        self.open_with_options(media, DecodeOptions::default())
    }

    /// Open a stream at the requested playback position and attenuation.
    pub fn open_with_options(
        &self,
        media: &PlayableMedia,
        options: DecodeOptions,
    ) -> Result<AudioStream, DecodeError> {
        self.backend
            .open_with_options(media, options)
            .map(|backend| AudioStream { backend })
    }
}

/// Pull-based encoded stream. Dropping it must release backend resources.
///
/// The caller owns pacing and applies backpressure by requesting frames only
/// when ready. End of stream is distinct from a decoder failure.
#[derive(Debug)]
pub struct AudioStream {
    backend: FfmpegOpusStream,
}

impl AudioStream {
    pub async fn next_frame(&mut self) -> Result<Option<EncodedOpusFrame>, DecodeError> {
        self.backend.next_frame().await
    }

    pub async fn shutdown(&mut self) -> Result<(), DecodeError> {
        self.backend.shutdown().await
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{AudioDecoder, AudioStream, DecodeOptions};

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
    fn decoder_and_stream_can_move_between_runtime_tasks() {
        fn assert_send<T: Send>() {}
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<AudioDecoder>();
        assert_send::<AudioStream>();
    }
}
