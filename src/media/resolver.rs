use std::{future::Future, io, pin::Pin, time::Duration};

use thiserror::Error;

use super::{PlayableMedia, ResolvedTrack, Track, TrackRequest};

pub const MAX_PLAYLIST_ITEMS: usize = 25;

/// Boxed resolver future used to keep [`TrackResolver`] object-safe without an
/// async-trait runtime dependency.
pub type ResolveFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, ResolveError>> + Send + 'a>>;

#[derive(Debug, Error)]
pub enum ResolveError {
    #[error("failed to start resolver backend `{backend}`: {source}")]
    Spawn {
        backend: String,
        #[source]
        source: io::Error,
    },

    #[error("resolver backend `{backend}` timed out after {timeout:?}")]
    TimedOut { backend: String, timeout: Duration },

    #[error("resolver backend `{backend}` failed: {message}")]
    BackendFailed { backend: String, message: String },

    #[error("resolver backend returned no matching track")]
    NoResults,
    #[error("unsupported media source; only YouTube URLs and searches are supported")]
    UnsupportedSource,

    #[error("resolver output was missing required field `{field}`")]
    MissingField { field: &'static str },

    #[error("resolver output was invalid JSON: {0}")]
    InvalidJson(#[from] serde_json::Error),

    #[error("resolver returned an invalid media URL")]
    InvalidMediaUrl,

    #[error("YouTube {stage} refused playback ({status}): {reason}")]
    YouTubePlaybackRefused {
        stage: &'static str,
        status: String,
        reason: &'static str,
    },

    #[error("media server returned HTTP {0}")]
    MediaHttpStatus(u16),
}

/// Resolves user submissions into durable queue metadata and refreshes
/// short-lived direct media information immediately before playback.
pub trait TrackResolver: Send + Sync {
    fn resolve<'a>(&'a self, request: &'a TrackRequest) -> ResolveFuture<'a, ResolvedTrack>;

    /// Expands a bounded playlist submission into durable queue metadata.
    ///
    /// Backends that do not have playlist-specific support safely fall back to
    /// resolving one track, keeping the trait object-safe and source-agnostic.
    fn resolve_playlist<'a>(
        &'a self,
        request: &'a TrackRequest,
        _limit: usize,
    ) -> ResolveFuture<'a, Vec<ResolvedTrack>> {
        Box::pin(async move { self.resolve(request).await.map(|track| vec![track]) })
    }

    /// Returns lightweight search suggestions within the interaction's time budget.
    /// Backends may return partial results rather than waiting for all matches.
    fn suggest<'a>(
        &'a self,
        request: &'a TrackRequest,
        limit: usize,
        budget: Duration,
    ) -> ResolveFuture<'a, Vec<ResolvedTrack>> {
        Box::pin(async move {
            tokio::time::timeout(budget, self.resolve_playlist(request, limit))
                .await
                .map_err(|_| ResolveError::TimedOut {
                    backend: "track resolver".to_owned(),
                    timeout: budget,
                })?
        })
    }

    fn resolve_media<'a>(&'a self, track: &'a Track) -> ResolveFuture<'a, PlayableMedia>;
}
