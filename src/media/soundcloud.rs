//! SoundCloud metadata and full-track AAC HLS via the official API.
use std::{
    future::Future,
    net::{IpAddr, Ipv4Addr},
    time::{Duration, Instant},
};

use reqwest::{Client, Response, Url, header::LOCATION, redirect::Policy};
use serde::{Deserialize, de::DeserializeOwned};
use tokio::{
    sync::{Mutex, Semaphore},
    time::timeout,
};

use super::{
    MAX_PLAYLIST_ITEMS, MediaDelivery, PlayableMedia, ResolveError, ResolveFuture, ResolvedTrack,
    Track, TrackMetadata, TrackRequest, TrackResolver, TrackSource,
};

const API: &str = "https://api.soundcloud.com";
const TOKEN_URL: &str = "https://secure.soundcloud.com/oauth/token";
const BUDGET: Duration = Duration::from_secs(20);
const MAX_JSON: usize = 4 * 1024 * 1024;
static REQUESTS: Semaphore = Semaphore::const_new(4);

pub struct SoundCloudResolver {
    client: Client,
    credentials: Option<(String, String)>,
    token: Mutex<Option<CachedToken>>,
}

struct CachedToken {
    value: String,
    expires_at: Instant,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    expires_in: u64,
}

impl SoundCloudResolver {
    pub fn new() -> Result<Self, reqwest::Error> {
        let mut builder = Client::builder()
            .timeout(Duration::from_secs(8))
            .redirect(Policy::none())
            .user_agent(concat!("Sonoryn/", env!("CARGO_PKG_VERSION")));
        if std::env::var("SONORYN_RESOLVER_IPV4_ONLY").as_deref() == Ok("1") {
            builder = builder.local_address(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
        }
        let credentials = std::env::var("SOUNDCLOUD_CLIENT_ID")
            .ok()
            .zip(std::env::var("SOUNDCLOUD_CLIENT_SECRET").ok())
            .filter(|(id, secret)| !id.trim().is_empty() && !secret.trim().is_empty());
        Ok(Self {
            client: builder.build()?,
            credentials,
            token: Mutex::new(None),
        })
    }

    async fn token(&self) -> Result<String, ResolveError> {
        let mut cache = self.token.lock().await;
        if let Some(token) = cache.as_ref()
            && token.expires_at > Instant::now()
        {
            return Ok(token.value.clone());
        }
        let (id, secret) = self
            .credentials
            .as_ref()
            .ok_or_else(|| failed("set SOUNDCLOUD_CLIENT_ID and SOUNDCLOUD_CLIENT_SECRET"))?;
        let response = self
            .client
            .post(TOKEN_URL)
            .form(&[
                ("grant_type", "client_credentials"),
                ("client_id", id),
                ("client_secret", secret),
            ])
            .send()
            .await
            .map_err(|_| failed("SoundCloud token request failed"))?;
        let token: TokenResponse = json_response(response).await?;
        if token.access_token.is_empty() {
            return Err(failed("SoundCloud returned an empty access token"));
        }
        *cache = Some(CachedToken {
            value: token.access_token.clone(),
            expires_at: Instant::now()
                + Duration::from_secs(token.expires_in.clamp(1, 86_400).saturating_sub(30)),
        });
        Ok(token.access_token)
    }

    async fn get(&self, mut url: Url, stream: bool) -> Result<ApiResult, ResolveError> {
        let _permit = REQUESTS
            .acquire()
            .await
            .map_err(|_| failed("resolver unavailable"))?;
        let mut token = self.token().await?;
        let mut refreshed = false;
        for _ in 0..5 {
            if !https_host(&url, |host| host == "api.soundcloud.com") {
                return Err(failed("untrusted SoundCloud API URL"));
            }
            let response = self
                .client
                .get(url.clone())
                .header("Authorization", format!("OAuth {token}"))
                .send()
                .await
                .map_err(|_| failed("SoundCloud API request failed"))?;
            if response.status().as_u16() == 401 && !refreshed {
                {
                    let mut cache = self.token.lock().await;
                    if cache.as_ref().is_some_and(|cached| cached.value == token) {
                        *cache = None;
                    }
                }
                token = self.token().await?;
                refreshed = true;
                continue;
            }
            if !response.status().is_redirection() {
                return Ok(ApiResult::Response(response));
            }
            url = response
                .headers()
                .get(LOCATION)
                .and_then(|location| location.to_str().ok())
                .and_then(|location| url.join(location).ok())
                .ok_or_else(|| failed("invalid SoundCloud redirect"))?;
            if stream && is_media_url(&url) {
                // Playback requests carry no OAuth credential to the CDN.
                return Ok(ApiResult::Media(url));
            }
        }
        Err(failed("too many SoundCloud redirects"))
    }

    async fn api<T: DeserializeOwned>(&self, url: Url) -> Result<T, ResolveError> {
        match self.get(url, false).await? {
            ApiResult::Response(response) => json_response(response).await,
            ApiResult::Media(_) => Err(failed("unexpected media response")),
        }
    }

    async fn resolve_url(&self, url: &Url) -> Result<Resource, ResolveError> {
        let mut endpoint = api_url(&["resolve"]);
        endpoint.query_pairs_mut().append_pair("url", url.as_str());
        self.api(endpoint).await
    }

    async fn resolve_many(
        &self,
        request: &TrackRequest,
        limit: usize,
        playlist: bool,
    ) -> Result<Vec<ResolvedTrack>, ResolveError> {
        let limit = limit.clamp(1, MAX_PLAYLIST_ITEMS);
        let tracks = if let Some(url) = track_url(request.input())? {
            match self.resolve_url(&url).await? {
                Resource::Track(track) => return Ok(vec![track.resolved()?]),
                Resource::Playlist { urn } if playlist => {
                    let mut endpoint = api_url(&["playlists", &urn, "tracks"]);
                    endpoint.query_pairs_mut().append_pair("access", "playable");
                    self.api::<TrackList>(endpoint).await?.tracks()
                }
                Resource::Playlist { .. } => {
                    return Err(failed("use /playlist for a SoundCloud set"));
                }
                Resource::Other => return Err(ResolveError::UnsupportedSource),
            }
        } else {
            let mut endpoint = api_url(&["tracks"]);
            endpoint
                .query_pairs_mut()
                .append_pair("q", request.input())
                .append_pair("access", "playable")
                .append_pair("limit", &limit.to_string());
            self.api::<TrackList>(endpoint).await?.tracks()
        };
        let tracks: Vec<_> = tracks
            .into_iter()
            .filter_map(|track| track.resolved().ok())
            .take(limit)
            .collect();
        if tracks.is_empty() {
            return Err(ResolveError::NoResults);
        }
        Ok(tracks)
    }

    async fn media(&self, track: &Track) -> Result<PlayableMedia, ResolveError> {
        let url = track_url(&track.locator)?.ok_or(ResolveError::UnsupportedSource)?;
        let Resource::Track(track) = self.resolve_url(&url).await? else {
            return Err(ResolveError::UnsupportedSource);
        };
        track.check_access()?;
        let streams: Streams = self
            .api(api_url(&["tracks", &track.urn, "streams"]))
            .await?;
        let url = streams
            .hls_aac_160_url
            .ok_or_else(|| failed("no full-track AAC stream is available"))?;
        let url = Url::parse(&url).map_err(|_| ResolveError::InvalidMediaUrl)?;
        if is_media_url(&url) {
            return Ok(PlayableMedia::new(url.to_string()).with_delivery(MediaDelivery::Hls));
        }
        let url = match self.get(url, true).await? {
            ApiResult::Media(url) => url,
            ApiResult::Response(response) if !response.status().is_success() => {
                return Err(ResolveError::MediaHttpStatus(response.status().as_u16()));
            }
            ApiResult::Response(_) => {
                return Err(failed("SoundCloud did not return a signed CDN URL"));
            }
        };
        Ok(PlayableMedia::new(url.to_string()).with_delivery(MediaDelivery::Hls))
    }
}

enum ApiResult {
    Response(Response),
    Media(Url),
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum Resource {
    Track(SoundCloudTrack),
    Playlist {
        urn: String,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum TrackList {
    Array(Vec<SoundCloudTrack>),
    Page { collection: Vec<SoundCloudTrack> },
}

impl TrackList {
    fn tracks(self) -> Vec<SoundCloudTrack> {
        match self {
            Self::Array(tracks) | Self::Page { collection: tracks } => tracks,
        }
    }
}

#[derive(Deserialize)]
struct SoundCloudTrack {
    urn: String,
    title: String,
    permalink_url: String,
    duration: Option<u64>,
    artwork_url: Option<String>,
    access: Option<String>,
    streamable: Option<bool>,
    user: Option<Uploader>,
}

#[derive(Deserialize)]
struct Uploader {
    username: Option<String>,
}

#[derive(Deserialize)]
struct Streams {
    hls_aac_160_url: Option<String>,
}

impl SoundCloudTrack {
    fn check_access(&self) -> Result<(), ResolveError> {
        if self.streamable == Some(false)
            || self
                .access
                .as_deref()
                .is_some_and(|access| access != "playable")
        {
            return Err(ResolveError::MediaHttpStatus(403));
        }
        Ok(())
    }

    fn resolved(self) -> Result<ResolvedTrack, ResolveError> {
        self.check_access()?;
        let locator = track_url(&self.permalink_url)?
            .ok_or(ResolveError::MissingField {
                field: "permalink_url",
            })?
            .to_string();
        Ok(ResolvedTrack {
            source: TrackSource::SoundCloud,
            metadata: TrackMetadata {
                title: self.title,
                artist: self.user.and_then(|user| user.username),
                duration: self
                    .duration
                    .filter(|duration| *duration > 0)
                    .map(Duration::from_millis),
                artwork_url: self.artwork_url,
                webpage_url: locator.clone(),
            },
            locator,
        })
    }
}

fn track_url(input: &str) -> Result<Option<Url>, ResolveError> {
    let input = input.trim();
    let url = match Url::parse(input) {
        Ok(url) => url,
        Err(_) if !input.contains("://") => return Ok(None),
        Err(_) => return Err(ResolveError::UnsupportedSource),
    };
    if !https_host(&url, |host| {
        matches!(
            host,
            "soundcloud.com" | "www.soundcloud.com" | "m.soundcloud.com" | "on.soundcloud.com"
        )
    }) {
        return Err(ResolveError::UnsupportedSource);
    }
    let mut url = url;
    url.set_query(None);
    url.set_fragment(None);
    Ok(Some(url))
}

fn api_url(segments: &[&str]) -> Url {
    let mut url = Url::parse(API).expect("valid SoundCloud API origin");
    url.path_segments_mut()
        .expect("hierarchical SoundCloud API origin")
        .extend(segments);
    url
}

fn https_host(url: &Url, matches_host: impl FnOnce(&str) -> bool) -> bool {
    url.scheme() == "https"
        && url.port_or_known_default() == Some(443)
        && url.username().is_empty()
        && url.password().is_none()
        && url.host_str().is_some_and(matches_host)
}

fn is_media_url(url: &Url) -> bool {
    https_host(url, |host| {
        host == "sndcdn.com" || host.ends_with(".sndcdn.com")
    })
}

pub(super) fn valid_media_url(url: &str) -> bool {
    Url::parse(url).is_ok_and(|url| is_media_url(&url))
}

fn failed(message: &str) -> ResolveError {
    ResolveError::BackendFailed {
        backend: "soundcloud".to_owned(),
        message: message.to_owned(),
    }
}

async fn json_response<T: DeserializeOwned>(mut response: Response) -> Result<T, ResolveError> {
    if !response.status().is_success() {
        return Err(ResolveError::MediaHttpStatus(response.status().as_u16()));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| failed("SoundCloud response read failed"))?
    {
        if chunk.len() > MAX_JSON - bytes.len() {
            return Err(failed("SoundCloud response exceeded size limit"));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(serde_json::from_slice(&bytes)?)
}

async fn bounded<T>(
    budget: Duration,
    future: impl Future<Output = Result<T, ResolveError>>,
) -> Result<T, ResolveError> {
    timeout(budget, future)
        .await
        .map_err(|_| ResolveError::TimedOut {
            backend: "soundcloud".to_owned(),
            timeout: budget,
        })?
}

impl TrackResolver for SoundCloudResolver {
    fn resolve<'a>(&'a self, request: &'a TrackRequest) -> ResolveFuture<'a, ResolvedTrack> {
        Box::pin(async move {
            bounded(BUDGET, self.resolve_many(request, 1, false))
                .await?
                .into_iter()
                .next()
                .ok_or(ResolveError::NoResults)
        })
    }

    fn resolve_playlist<'a>(
        &'a self,
        request: &'a TrackRequest,
        limit: usize,
    ) -> ResolveFuture<'a, Vec<ResolvedTrack>> {
        Box::pin(bounded(BUDGET, self.resolve_many(request, limit, true)))
    }

    fn suggest<'a>(
        &'a self,
        request: &'a TrackRequest,
        limit: usize,
        budget: Duration,
    ) -> ResolveFuture<'a, Vec<ResolvedTrack>> {
        Box::pin(bounded(
            budget.min(BUDGET),
            self.resolve_many(request, limit, false),
        ))
    }

    fn resolve_media<'a>(&'a self, track: &'a Track) -> ResolveFuture<'a, PlayableMedia> {
        Box::pin(bounded(BUDGET, self.media(track)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn uses_public_soundcloud_locators_and_rejects_foreign_hosts() {
        assert_eq!(
            track_url("https://soundcloud.com/artist/song?secret_token=private#t=4")
                .unwrap()
                .unwrap()
                .as_str(),
            "https://soundcloud.com/artist/song"
        );
        assert!(
            track_url("https://on.soundcloud.com/abcd")
                .unwrap()
                .is_some()
        );
        assert!(track_url("a song title").unwrap().is_none());
        assert!(track_url("https://soundcloud.com.example.test/artist/song").is_err());
        assert!(valid_media_url(
            "https://cf-hls-media.sndcdn.com/playlist.m3u8"
        ));
        assert!(!valid_media_url(
            "https://sndcdn.com.example.test/index.m3u8"
        ));
    }

    #[test]
    fn parses_track_metadata_and_rejects_previews() {
        let mut track = json!({"kind":"track","urn":"soundcloud:tracks:123","title":"A track",
            "permalink_url":"https://soundcloud.com/artist/song","duration":202100,
            "access":"playable","user":{"username":"An artist"}});
        let Resource::Track(resource) = serde_json::from_value(track.clone()).unwrap() else {
            panic!("expected track");
        };
        let resolved = resource.resolved().unwrap();
        assert_eq!(resolved.source, TrackSource::SoundCloud);
        assert_eq!(
            resolved.metadata.duration,
            Some(Duration::from_millis(202100))
        );
        assert_eq!(resolved.metadata.artist.as_deref(), Some("An artist"));

        track["access"] = json!("preview");
        let preview: SoundCloudTrack = serde_json::from_value(track).unwrap();
        assert!(preview.resolved().is_err());
    }
}
