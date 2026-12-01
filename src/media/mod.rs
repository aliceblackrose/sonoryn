mod decoder;
mod resolver;
mod strawcore;
mod track;

pub use decoder::{
    AudioBackend, AudioDecoder, AudioStream, DecodeError, DecodeOptions, EncodedOpusFrame,
    LiveVolume,
};
#[cfg(feature = "ffmpeg")]
pub use decoder::{FfmpegDecodeOptions, FfmpegOpusDecoder, FfmpegOpusStream};
pub use resolver::{MAX_PLAYLIST_ITEMS, ResolveError, ResolveFuture, TrackResolver};
pub use strawcore::StrawcoreResolver;
pub use track::{
    MediaContainer, MediaDelivery, PlayableMedia, RequestedBy, ResolvedTrack, Track, TrackId, TrackMetadata, TrackRequest,
    TrackSource,
};
