//! Backend-neutral audio decoder boundary.
//! FFmpeg remains the default until the native pipeline reaches parity.

#[cfg(not(any(feature = "ffmpeg", feature = "native-audio")))]
compile_error!("enable at least one audio backend: ffmpeg or native-audio");

#[cfg(feature = "ffmpeg")]
mod ffmpeg;
#[cfg(feature = "native-audio")]
mod native;

use std::{io, time::Duration};

#[cfg(feature = "ffmpeg")]
use std::process::ExitStatus;

use gloamwire::voice::{VoiceOpusFrame, VoiceOpusFrameDuration, VoiceResult};
use thiserror::Error;

use super::PlayableMedia;

#[cfg(feature = "ffmpeg")]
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
    #[cfg(feature = "ffmpeg")]
    #[error("failed to start FFmpeg backend `{binary}`: {source}")]
    Spawn {
        binary: String,
        #[source]
        source: io::Error,
    },

    #[cfg(feature = "ffmpeg")]
    #[error("FFmpeg child did not expose its Opus output pipe")]
    MissingStdout,

    #[error("decoder I/O failed: {0}")]
    Io(#[from] io::Error),

    #[cfg(feature = "ffmpeg")]
    #[error("invalid FFmpeg Ogg/Opus stream: {0}")]
    InvalidOgg(String),

    #[cfg(feature = "ffmpeg")]
    #[error("FFmpeg exited unsuccessfully with status {status}")]
    ProcessFailed { status: ExitStatus },

    #[error("media server returned HTTP {0}")]
    MediaHttpStatus(u16),

    #[error("native audio decoder: {0}")]
    Native(&'static str),

    #[error("audio backend configuration: {0}")]
    Configuration(&'static str),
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
#[cfg(feature = "ffmpeg")]
pub type FfmpegDecodeOptions = DecodeOptions;

/// Selects the backend compiled into this binary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioBackend {
    Ffmpeg,
    Native,
}

impl AudioBackend {
    /// Validate the operator's selection instead of silently falling back.
    pub fn configured() -> Result<Self, DecodeError> {
        let requested = match std::env::var("SONORYN_AUDIO_BACKEND") {
            Ok(value) => match value.as_str() {
                "ffmpeg" => Self::Ffmpeg,
                "native" => Self::Native,
                _ => return Err(DecodeError::Configuration("expected ffmpeg or native")),
            },
            Err(std::env::VarError::NotPresent) => {
                if cfg!(feature = "ffmpeg") {
                    Self::Ffmpeg
                } else {
                    Self::Native
                }
            }
            Err(_) => return Err(DecodeError::Configuration("invalid backend environment value")),
        };
        match requested {
            Self::Ffmpeg if !cfg!(feature = "ffmpeg") => {
                Err(DecodeError::Configuration("FFmpeg backend is not compiled in"))
            }
            Self::Native if !cfg!(feature = "native-audio") => {
                Err(DecodeError::Configuration("rebuild with the native-audio feature"))
            }
            _ => Ok(requested),
        }
    }
}

/// Opens a stream of 48 kHz stereo Opus packets with fixed 20 ms durations.
#[derive(Debug, Clone)]
pub struct AudioDecoder {
    selected: Option<AudioBackend>,
    #[cfg(feature = "ffmpeg")]
    ffmpeg: FfmpegOpusDecoder,
    #[cfg(feature = "native-audio")]
    ipv4_only: bool,
}

impl Default for AudioDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioDecoder {
    #[must_use]
    pub fn new() -> Self {
        Self {
            selected: AudioBackend::configured().ok(),
            #[cfg(feature = "ffmpeg")]
            ffmpeg: FfmpegOpusDecoder::new(),
            #[cfg(feature = "native-audio")]
            ipv4_only: false,
        }
    }

    #[must_use]
    pub fn with_ipv4_only(mut self, ipv4_only: bool) -> Self {
        #[cfg(feature = "ffmpeg")]
        {
            self.ffmpeg = self.ffmpeg.with_ipv4_only(ipv4_only);
        }
        #[cfg(feature = "native-audio")]
        {
            self.ipv4_only = ipv4_only;
        }
        self
    }

    pub fn open(&self, media: &PlayableMedia) -> Result<AudioStream, DecodeError> {
        self.open_with_options(media, DecodeOptions::default())
    }

    pub fn open_with_options(
        &self,
        media: &PlayableMedia,
        options: DecodeOptions,
    ) -> Result<AudioStream, DecodeError> {
        match self.selected {
            #[cfg(feature = "ffmpeg")]
            Some(AudioBackend::Ffmpeg) => self
                .ffmpeg
                .open_with_options(media, options)
                .map(|stream| AudioStream {
                    backend: StreamBackend::Ffmpeg(stream),
                }),
            #[cfg(feature = "native-audio")]
            Some(AudioBackend::Native) => native::NativeStream::open(media, options, self.ipv4_only)
                .map(|stream| AudioStream {
                    backend: StreamBackend::Native(stream),
                }),
            _ => Err(DecodeError::Configuration("selected backend is unavailable")),
        }
    }
}

/// Pull-based encoded stream. Playback owns pacing and backpressure.
#[derive(Debug)]
pub struct AudioStream {
    backend: StreamBackend,
}

#[derive(Debug)]
enum StreamBackend {
    #[cfg(feature = "ffmpeg")]
    Ffmpeg(FfmpegOpusStream),
    #[cfg(feature = "native-audio")]
    Native(native::NativeStream),
}

impl AudioStream {
    pub async fn next_frame(&mut self) -> Result<Option<EncodedOpusFrame>, DecodeError> {
        match &mut self.backend {
            #[cfg(feature = "ffmpeg")]
            StreamBackend::Ffmpeg(stream) => stream.next_frame().await,
            #[cfg(feature = "native-audio")]
            StreamBackend::Native(stream) => stream.next_frame().await,
        }
    }

    pub async fn shutdown(&mut self) -> Result<(), DecodeError> {
        match &mut self.backend {
            #[cfg(feature = "ffmpeg")]
            StreamBackend::Ffmpeg(stream) => stream.shutdown().await,
            #[cfg(feature = "native-audio")]
            StreamBackend::Native(stream) => {
                stream.cancel();
                Ok(())
            }
        }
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
