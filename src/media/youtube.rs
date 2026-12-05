//! Resolve YouTube's public search and watch pages without an external extractor.
use std::{
    future::Future,
    net::{IpAddr, Ipv4Addr},
    time::Duration,
};

use reqwest::{Client, RequestBuilder, Url, redirect::Policy};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{sync::Semaphore, time::timeout};

use super::{
    MAX_PLAYLIST_ITEMS, MediaContainer, MediaDelivery, PlayableMedia, ResolveError, ResolveFuture,
    ResolvedTrack, Track, TrackMetadata, TrackRequest, TrackResolver, TrackSource,
};

const BACKEND: &str = "youtube";
const ORIGIN: &str = "https://www.youtube.com";
// Request the HLS-capable web player profile when the watch page has no
// reachable stream. Keep the client version from YouTube's own page config.
const HLS_USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.6 Safari/605.1.15";
// This player profile can return direct HTTPS formats independently of web HLS.
const DIRECT_CLIENT_VERSION: &str = "1.02";
const DIRECT_USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 15_7_3) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.0 Safari/605.1.15";
const UNKNOWN_PLAYABILITY_REASON: &str = "YouTube supplied no recognized explanation";
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_PAGE_BYTES: usize = 6 * 1024 * 1024;
static REQUEST_SLOTS: Semaphore = Semaphore::const_new(4);

pub struct YouTubeResolver {
    client: Client,
}

impl YouTubeResolver {
    pub fn new() -> Result<Self, reqwest::Error> {
        let mut builder = Client::builder()
            .timeout(Duration::from_secs(8))
            .redirect(Policy::custom(|attempt| {
                let from_youtube = attempt.previous().first().is_some_and(is_youtube_page);
                let allowed = if from_youtube {
                    is_youtube_page(attempt.url())
                } else {
                    is_media_url(attempt.url())
                };
                if allowed && attempt.previous().len() < 5 {
                    attempt.follow()
                } else {
                    attempt.stop()
                }
            }))
            .user_agent(concat!("Sonoryn/", env!("CARGO_PKG_VERSION")));
        if std::env::var("SONORYN_RESOLVER_IPV4_ONLY").as_deref() == Ok("1") {
            builder = builder.local_address(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
        }
        Ok(Self {
            client: builder.build()?,
        })
    }

    async fn read(&self, request: RequestBuilder) -> Result<Vec<u8>, ResolveError> {
        let _permit = REQUEST_SLOTS
            .acquire()
            .await
            .map_err(|_| backend_failed("resolver unavailable"))?;
        let mut response = request
            .send()
            .await
            .map_err(|_| backend_failed("YouTube page request failed"))?;
        if !response.status().is_success() {
            return Err(backend_failed(format!(
                "YouTube page returned HTTP {}",
                response.status()
            )));
        }
        let mut page = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| backend_failed("YouTube page read failed"))?
        {
            if chunk.len() > MAX_PAGE_BYTES - page.len() {
                return Err(backend_failed("YouTube page exceeded the response limit"));
            }
            page.extend_from_slice(&chunk);
        }
        Ok(page)
    }

    async fn watch_page(&self, id: &str) -> Result<Vec<u8>, ResolveError> {
        let url = Url::parse_with_params(&format!("{ORIGIN}/watch"), [("v", id), ("hl", "en")])
            .expect("valid YouTube watch URL");
        self.read(self.client.get(url)).await
    }

    async fn web_player(&self, id: &str, page: &[u8]) -> Result<PlayerResponse, ResolveError> {
        let context = hls_client_context(page).ok_or_else(|| {
            backend_failed("YouTube watch page did not include web player configuration")
        })?;
        let response = self
            .read(
                self.client
                    .post(format!("{ORIGIN}/youtubei/v1/player"))
                    .timeout(Duration::from_secs(4))
                    .header(reqwest::header::USER_AGENT, HLS_USER_AGENT)
                    .header(reqwest::header::ORIGIN, ORIGIN)
                    .header(reqwest::header::REFERER, format!("{ORIGIN}/watch?v={id}"))
                    .json(&json!({"context": context, "videoId": id})),
            )
            .await?;
        Ok(serde_json::from_slice(&response)?)
    }

    async fn direct_player(&self, id: &str) -> Result<PlayerResponse, ResolveError> {
        let response = self
            .read(
                self.client
                    .post(format!("{ORIGIN}/youtubei/v1/player"))
                    .timeout(Duration::from_secs(4))
                    .header(reqwest::header::USER_AGENT, DIRECT_USER_AGENT)
                    .header("X-YouTube-Client-Name", "101")
                    .header("X-YouTube-Client-Version", DIRECT_CLIENT_VERSION)
                    .json(&direct_player_body(id)),
            )
            .await?;
        Ok(serde_json::from_slice(&response)?)
    }

    async fn resolve_many(
        &self,
        request: &TrackRequest,
        limit: usize,
        prefer_playlist: bool,
    ) -> Result<Vec<ResolvedTrack>, ResolveError> {
        match target(request.input(), prefer_playlist)? {
            Target::Search(query) => {
                let url = Url::parse_with_params(
                    &format!("{ORIGIN}/results"),
                    [("search_query", query.as_str()), ("hl", "en")],
                )
                .expect("valid YouTube search URL");
                let page = self.read(self.client.get(url)).await?;
                let data: Value = embedded_json(&page, b"ytInitialData")?;
                let mut tracks = Vec::new();
                collect_videos(
                    &data["contents"],
                    limit.clamp(1, MAX_PLAYLIST_ITEMS),
                    &mut tracks,
                );
                if tracks.is_empty() {
                    return Err(ResolveError::NoResults);
                }
                Ok(tracks)
            }
            Target::Video(id) => {
                let page = self.watch_page(&id).await?;
                let player: PlayerResponse = embedded_json(&page, b"ytInitialPlayerResponse")?;
                Ok(vec![player.metadata(&id)?])
            }
            Target::Playlist(_) => Err(backend_failed(
                "YouTube playlist expansion is not supported",
            )),
        }
    }

    async fn media(&self, track: &Track) -> Result<PlayableMedia, ResolveError> {
        let Target::Video(id) = target(&track.locator, false)? else {
            return Err(ResolveError::InvalidMediaUrl);
        };
        let page = self.watch_page(&id).await?;
        let player: PlayerResponse = embedded_json(&page, b"ytInitialPlayerResponse")?;
        let primary = match player.details(&id, "watch page") {
            Ok(_) => self.probe_streams(player.streams, None).await,
            Err(error)
                if player
                    .playability_status
                    .as_ref()
                    .is_some_and(PlayabilityStatus::allows_player_fallback) =>
            {
                Err(error)
            }
            Err(error) => return Err(error),
        };
        let Err(primary_error) = primary else {
            return primary;
        };
        // A public watch page can contain metadata but omit browser-playable
        // media URLs. Ask YouTube for the alternate player response once.
        let web_error = match self.web_player(&id, &page).await {
            Ok(player) => match player.details(&id, "HLS player") {
                Ok(_) => match self
                    .probe_streams(player.streams, Some(HLS_USER_AGENT))
                    .await
                {
                    Ok(media) => return Ok(media),
                    Err(error) => error,
                },
                Err(error)
                    if player
                        .playability_status
                        .as_ref()
                        .is_some_and(PlayabilityStatus::allows_player_fallback) =>
                {
                    error
                }
                Err(error) => return Err(error),
            },
            Err(error) => {
                tracing::debug!(%error, "YouTube HLS player request failed");
                primary_error
            }
        };

        let player = self.direct_player(&id).await.inspect_err(|error| {
            tracing::debug!(%web_error, %error, "YouTube direct-stream player request failed");
        })?;
        player.details(&id, "direct-stream player")?;
        self.probe_streams(player.streams, Some(DIRECT_USER_AGENT))
            .await
    }

    async fn probe_streams(
        &self,
        streams: Option<Streams>,
        user_agent: Option<&str>,
    ) -> Result<PlayableMedia, ResolveError> {
        let streams =
            streams.ok_or_else(|| backend_failed("YouTube did not expose playback streams"))?;
        let has_ciphered = streams
            .formats
            .iter()
            .chain(&streams.adaptive_formats)
            .any(|format| format.signature_cipher.is_some() || format.cipher.is_some());
        let mut last_error = None;
        for mut media in streams.candidates() {
            let _permit = REQUEST_SLOTS
                .acquire()
                .await
                .map_err(|_| backend_failed("resolver unavailable"))?;
            let mut request = self.client.get(&media.url).timeout(Duration::from_secs(2));
            if let Some(user_agent) = user_agent {
                request = request.header(reqwest::header::USER_AGENT, user_agent);
                media
                    .http_headers
                    .push(("user-agent".to_owned(), user_agent.to_owned()));
            }
            if media.delivery == MediaDelivery::Direct {
                request = request.header(reqwest::header::RANGE, "bytes=0-0");
            }
            match request.send().await {
                Ok(response) if response.status().is_success() && is_media_url(response.url()) => {
                    return Ok(media);
                }
                Ok(response) => {
                    last_error = Some(ResolveError::MediaHttpStatus(response.status().as_u16()))
                }
                Err(_) => last_error = Some(backend_failed("media access check failed")),
            }
        }
        Err(last_error.unwrap_or_else(|| {
            if has_ciphered {
                backend_failed(
                    "YouTube returned ciphered URLs without a compatible direct or HLS stream",
                )
            } else {
                backend_failed("YouTube did not expose a compatible direct audio or HLS stream")
            }
        }))
    }
}

async fn bounded<T>(
    budget: Duration,
    operation: impl Future<Output = Result<T, ResolveError>>,
) -> Result<T, ResolveError> {
    timeout(budget, operation)
        .await
        .map_err(|_| ResolveError::TimedOut {
            backend: BACKEND.to_owned(),
            timeout: budget,
        })?
}

impl TrackResolver for YouTubeResolver {
    fn resolve<'a>(&'a self, request: &'a TrackRequest) -> ResolveFuture<'a, ResolvedTrack> {
        Box::pin(async move {
            bounded(RESOLVE_TIMEOUT, self.resolve_many(request, 1, false))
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
        Box::pin(bounded(
            RESOLVE_TIMEOUT,
            self.resolve_many(request, limit, true),
        ))
    }

    fn suggest<'a>(
        &'a self,
        request: &'a TrackRequest,
        limit: usize,
        budget: Duration,
    ) -> ResolveFuture<'a, Vec<ResolvedTrack>> {
        Box::pin(bounded(
            budget.min(RESOLVE_TIMEOUT),
            self.resolve_many(request, limit, false),
        ))
    }

    fn resolve_media<'a>(&'a self, track: &'a Track) -> ResolveFuture<'a, PlayableMedia> {
        Box::pin(bounded(RESOLVE_TIMEOUT, self.media(track)))
    }
}

fn backend_failed(message: impl Into<String>) -> ResolveError {
    ResolveError::BackendFailed {
        backend: BACKEND.to_owned(),
        message: message.into(),
    }
}

/// Reads one JSON object from a script assignment. The JSON parser handles
/// nested braces and escaped quotes without executing any page JavaScript.
fn embedded_json<T: serde::de::DeserializeOwned>(
    page: &[u8],
    name: &[u8],
) -> Result<T, ResolveError> {
    for (position, _) in page
        .windows(name.len())
        .enumerate()
        .filter(|(_, bytes)| *bytes == name)
    {
        let mut rest = &page[position + name.len()..];
        if page[..position].ends_with(b"window[\"") && rest.starts_with(b"\"]") {
            rest = &rest[2..];
        } else if !page[..position].ends_with(b"var ") {
            continue;
        }
        if let Some(json) = rest.trim_ascii_start().strip_prefix(b"=")
            && json.trim_ascii_start().starts_with(b"{")
        {
            return serde_json::Deserializer::from_slice(json)
                .into_iter()
                .next()
                .ok_or_else(|| backend_failed("empty YouTube page data"))?
                .map_err(ResolveError::from);
        }
    }
    Err(backend_failed(
        "YouTube page did not include the expected data",
    ))
}

fn direct_player_body(id: &str) -> Value {
    json!({
        "context": {"client": {
            "clientName": "VISIONOS",
            "clientVersion": DIRECT_CLIENT_VERSION,
            "deviceMake": "Apple",
            "deviceModel": "RealityDevice17,1",
            "osName": "visionOS",
            "osVersion": "26.5.23O471",
            "userAgent": DIRECT_USER_AGENT,
            "hl": "en"
        }},
        "videoId": id
    })
}

fn hls_client_context(page: &[u8]) -> Option<Value> {
    let marker = b"ytcfg.set(";
    for (index, _) in page
        .windows(marker.len())
        .enumerate()
        .filter(|(_, bytes)| *bytes == marker)
    {
        let Some(Ok(config)) = serde_json::Deserializer::from_slice(&page[index + marker.len()..])
            .into_iter::<Value>()
            .next()
        else {
            continue;
        };
        let mut context = config.get("INNERTUBE_CONTEXT").cloned().unwrap_or_default();
        let Some(client) = context.get_mut("client").and_then(Value::as_object_mut) else {
            continue;
        };
        if client.get("clientName").and_then(Value::as_str) == Some("WEB")
            && client
                .get("clientVersion")
                .and_then(Value::as_str)
                .is_some()
        {
            client.insert("userAgent".to_owned(), json!(HLS_USER_AGENT));
            return Some(context);
        }
    }
    None
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PlayerResponse {
    video_details: Option<VideoDetails>,
    playability_status: Option<PlayabilityStatus>,
    #[serde(rename = "streamingData")]
    streams: Option<Streams>,
}

#[derive(Deserialize)]
struct PlayabilityStatus {
    status: String,
    #[serde(default)]
    reason: String,
}

impl PlayabilityStatus {
    fn explanation(&self) -> &'static str {
        let reason = self.reason.to_ascii_lowercase();
        // Report stable diagnostics without logging arbitrary upstream text or URLs.
        if reason.contains("not a bot") || reason.contains("automated") {
            "YouTube requested bot verification"
        } else if reason.contains("in your country") || reason.contains("in your region") {
            "video is restricted in this region"
        } else if reason.contains("your age") || reason.contains("age-restricted") {
            "video is age-restricted"
        } else if reason.contains("private video") {
            "video is private"
        } else if reason.contains("copyright") {
            "video is restricted by the rights holder"
        } else if reason.contains("members-only") || reason.contains("join this channel") {
            "video is members-only"
        } else if self.status == "LOGIN_REQUIRED" || reason.contains("sign in") {
            "YouTube requires sign-in"
        } else if self.status == "LIVE_STREAM_OFFLINE" {
            "live stream is offline"
        } else {
            UNKNOWN_PLAYABILITY_REASON
        }
    }

    fn allows_player_fallback(&self) -> bool {
        matches!(self.status.as_str(), "ERROR" | "UNPLAYABLE")
            && self.explanation() == UNKNOWN_PLAYABILITY_REASON
    }

    fn refusal(&self, stage: &'static str) -> ResolveError {
        let status = if !self.status.is_empty()
            && self.status.len() <= 32
            && self
                .status
                .bytes()
                .all(|byte| byte.is_ascii_uppercase() || byte == b'_')
        {
            self.status.clone()
        } else {
            "UNKNOWN".to_owned()
        };
        ResolveError::YouTubePlaybackRefused {
            stage,
            status,
            reason: self.explanation(),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct VideoDetails {
    video_id: String,
    title: String,
    author: Option<String>,
    length_seconds: Option<String>,
    thumbnail: Option<Value>,
}

impl PlayerResponse {
    fn details(&self, id: &str, stage: &'static str) -> Result<&VideoDetails, ResolveError> {
        if let Some(status) = &self.playability_status
            && status.status != "OK"
        {
            return Err(status.refusal(stage));
        }
        let details = self
            .video_details
            .as_ref()
            .ok_or(ResolveError::MissingField {
                field: "videoDetails",
            })?;
        if details.video_id != id {
            return Err(backend_failed("YouTube returned a different video"));
        }
        Ok(details)
    }

    fn metadata(&self, id: &str) -> Result<ResolvedTrack, ResolveError> {
        let details = self.details(id, "watch page")?;
        if details.title.trim().is_empty() {
            return Err(ResolveError::MissingField { field: "title" });
        }
        Ok(resolved_track(
            id,
            details.title.clone(),
            details
                .author
                .clone()
                .filter(|author| !author.trim().is_empty()),
            details
                .length_seconds
                .as_deref()
                .and_then(|seconds| seconds.parse::<u64>().ok())
                .filter(|seconds| *seconds > 0),
            details.thumbnail.as_ref().and_then(artwork),
        ))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Streams {
    #[serde(default)]
    adaptive_formats: Vec<Format>,
    #[serde(default)]
    formats: Vec<Format>,
    hls_manifest_url: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Format {
    url: Option<String>,
    signature_cipher: Option<String>,
    cipher: Option<String>,
    mime_type: String,
    #[serde(default)]
    bitrate: u64,
    audio_track: Option<AudioTrack>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AudioTrack {
    audio_is_default: Option<bool>,
}

impl Streams {
    fn candidates(self) -> Vec<PlayableMedia> {
        let mut direct: Vec<_> = self
            .adaptive_formats
            .into_iter()
            .chain(self.formats)
            .filter_map(|format| {
                let url = format.url.filter(|url| valid_media_url(url))?;
                if format
                    .audio_track
                    .is_some_and(|track| track.audio_is_default == Some(false))
                {
                    return None;
                }
                let (rank, container) = match format.mime_type.split(';').next()? {
                    "audio/webm" if format.mime_type.contains("opus") => (3, MediaContainer::Webm),
                    "audio/mp4" if format.mime_type.contains("mp4a") => (2, MediaContainer::Mp4),
                    "video/webm" if format.mime_type.contains("opus") => (1, MediaContainer::Webm),
                    "video/mp4" if format.mime_type.contains("mp4a") => (1, MediaContainer::Mp4),
                    _ => return None,
                };
                Some((
                    (rank, format.bitrate),
                    PlayableMedia::new(url).with_container(container),
                ))
            })
            .collect();
        direct.sort_unstable_by_key(|(rank, _)| std::cmp::Reverse(*rank));
        let hls = self
            .hls_manifest_url
            .filter(|url| valid_media_url(url))
            .map(|url| PlayableMedia::new(url).with_delivery(MediaDelivery::Hls));
        direct
            .into_iter()
            .take(2)
            .map(|(_, media)| media)
            .chain(hls)
            .collect()
    }
}

fn collect_videos(data: &Value, limit: usize, tracks: &mut Vec<ResolvedTrack>) {
    if tracks.len() == limit {
        return;
    }
    match data {
        Value::Object(object) => {
            if let Some(video) = object.get("videoRenderer") {
                if let Some(id) = video["videoId"].as_str().filter(|id| valid_video_id(id))
                    && let Some(title) =
                        renderer_text(&video["title"]).filter(|title| !title.trim().is_empty())
                    && !tracks.iter().any(|track| track.locator.ends_with(id))
                {
                    tracks.push(resolved_track(
                        id,
                        title,
                        renderer_text(&video["ownerText"]),
                        renderer_text(&video["lengthText"])
                            .as_deref()
                            .and_then(parse_clock),
                        artwork(&video["thumbnail"]),
                    ));
                }
            } else {
                for child in object.values() {
                    collect_videos(child, limit, tracks);
                }
            }
        }
        Value::Array(array) => {
            for child in array {
                collect_videos(child, limit, tracks);
            }
        }
        _ => {}
    }
}

fn renderer_text(data: &Value) -> Option<String> {
    if let Some(text) = data["simpleText"].as_str() {
        return Some(text.to_owned());
    }
    let text: String = data["runs"]
        .as_array()?
        .iter()
        .filter_map(|run| run["text"].as_str())
        .collect();
    (!text.is_empty()).then_some(text)
}

fn parse_clock(clock: &str) -> Option<u64> {
    let (seconds, _) = clock
        .split(':')
        .try_fold((0u64, 0), |(total, count), part| {
            let value = part.parse::<u64>().ok()?;
            if count > 0 && value >= 60 {
                return None;
            }
            Some((total.checked_mul(60)?.checked_add(value)?, count + 1))
        })?;
    (seconds > 0).then_some(seconds)
}

fn artwork(data: &Value) -> Option<String> {
    data["thumbnails"]
        .as_array()?
        .iter()
        .filter_map(|image| {
            let url = Url::parse(image["url"].as_str()?).ok()?;
            if !is_https(&url)
                || !url
                    .host_str()
                    .is_some_and(|host| host == "ytimg.com" || host.ends_with(".ytimg.com"))
            {
                return None;
            }
            let area = image["width"]
                .as_u64()
                .unwrap_or_default()
                .saturating_mul(image["height"].as_u64().unwrap_or_default());
            Some((area, url.to_string()))
        })
        .max_by_key(|(area, _)| *area)
        .map(|(_, url)| url)
}

fn resolved_track(
    id: &str,
    title: String,
    artist: Option<String>,
    duration: Option<u64>,
    artwork_url: Option<String>,
) -> ResolvedTrack {
    let locator = format!("https://www.youtube.com/watch?v={id}");
    ResolvedTrack {
        source: TrackSource::YouTube,
        metadata: TrackMetadata {
            title,
            artist,
            duration: duration.map(Duration::from_secs),
            artwork_url,
            webpage_url: locator.clone(),
        },
        locator,
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Target {
    Search(String),
    Video(String),
    Playlist(String),
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn valid_video_id(id: &str) -> bool {
    id.len() == 11 && valid_id(id)
}

fn target(input: &str, prefer_playlist: bool) -> Result<Target, ResolveError> {
    let input = input.trim();
    let Ok(url) = reqwest::Url::parse(input) else {
        return if input.is_empty() {
            Err(ResolveError::NoResults)
        } else {
            Ok(Target::Search(input.to_owned()))
        };
    };
    if !matches!(url.scheme(), "http" | "https") && !input.contains("://") {
        return Ok(Target::Search(input.to_owned()));
    }
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(ResolveError::UnsupportedSource);
    }
    let host = url.host_str().ok_or(ResolveError::UnsupportedSource)?;
    if !matches!(
        host,
        "youtube.com" | "www.youtube.com" | "m.youtube.com" | "music.youtube.com" | "youtu.be"
    ) {
        return Err(ResolveError::UnsupportedSource);
    }
    let list = url
        .query_pairs()
        .find(|(key, value)| key == "list" && valid_id(value))
        .map(|(_, value)| value.into_owned());
    if prefer_playlist && let Some(id) = &list {
        return Ok(Target::Playlist(id.clone()));
    }
    let mut segments = url.path_segments().into_iter().flatten();
    let first = segments.next().unwrap_or_default();
    let video = if host == "youtu.be" {
        Some(first.to_owned())
    } else if matches!(first, "shorts" | "live" | "embed") {
        segments.next().map(str::to_owned)
    } else if first == "watch" {
        url.query_pairs()
            .find(|(key, _)| key == "v")
            .map(|(_, value)| value.into_owned())
    } else {
        None
    };
    if let Some(id) = video.filter(|id| valid_video_id(id)) {
        return Ok(Target::Video(id));
    }
    list.map(Target::Playlist)
        .ok_or(ResolveError::UnsupportedSource)
}

fn is_https(url: &Url) -> bool {
    url.scheme() == "https"
        && url.port_or_known_default() == Some(443)
        && url.username().is_empty()
        && url.password().is_none()
}

fn is_youtube_page(url: &Url) -> bool {
    is_https(url) && url.host_str() == Some("www.youtube.com")
}

fn is_media_url(url: &Url) -> bool {
    is_https(url)
        && url
            .host_str()
            .is_some_and(|host| host == "googlevideo.com" || host.ends_with(".googlevideo.com"))
}

pub(super) fn valid_media_url(url: &str) -> bool {
    Url::parse(url).is_ok_and(|url| is_media_url(&url))
}

#[cfg(test)]
mod tests {
    use super::*;

    const VIDEO_ID: &str = "dQw4w9WgXcQ";

    #[test]
    fn reports_player_restrictions_without_echoing_untrusted_text() {
        let player: PlayerResponse = serde_json::from_value(json!({
            "playabilityStatus": {
                "status":"LOGIN_REQUIRED",
                "reason":"Sign in to confirm you’re not a bot (https://example.test/private)"
            }
        }))
        .unwrap();
        let status = player.playability_status.as_ref().unwrap();
        assert!(!status.allows_player_fallback());
        let Err(error) = player.details(VIDEO_ID, "HLS player") else {
            panic!("expected a refusal");
        };
        assert_eq!(
            error.to_string(),
            "YouTube HLS player refused playback (LOGIN_REQUIRED): YouTube requested bot verification"
        );
    }

    #[test]
    fn tries_a_different_player_for_an_unspecified_client_error() {
        let status: PlayabilityStatus = serde_json::from_value(json!({
            "status":"UNPLAYABLE", "reason":"This video is unavailable"
        }))
        .unwrap();
        assert!(status.allows_player_fallback());
    }

    #[test]
    fn direct_player_requests_and_validates_the_same_video() {
        let request = direct_player_body(VIDEO_ID);
        assert_eq!(request["videoId"], VIDEO_ID);
        assert_eq!(request["context"]["client"]["clientName"], "VISIONOS");

        let player: PlayerResponse = serde_json::from_value(json!({
            "playabilityStatus":{"status":"OK"},
            "videoDetails":{"videoId":VIDEO_ID,"title":"Track"},
            "streamingData":{"adaptiveFormats":[{
                "mimeType":"audio/mp4; codecs=mp4a.40.2",
                "url":"https://media.googlevideo.com/videoplayback"
            }]}
        }))
        .unwrap();
        assert!(
            player
                .details("anotherId01", "direct-stream player")
                .is_err()
        );
        assert!(player.details(VIDEO_ID, "direct-stream player").is_ok());
        let candidates = player.streams.unwrap().candidates();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].container, MediaContainer::Mp4);
    }

    #[test]
    fn reads_web_player_profile_from_page_configuration() {
        let page = br#"<script>
            ytcfg.set({"other": true});
            ytcfg.set({"INNERTUBE_CONTEXT":{"client":{"clientName":"WEB",
                "clientVersion":"2.20261201.00.00","visitorData":"fixture"}}});
        </script>"#;
        let context = hls_client_context(page).unwrap();
        assert_eq!(context["client"]["clientVersion"], "2.20261201.00.00");
        assert_eq!(context["client"]["visitorData"], "fixture");
        assert_eq!(context["client"]["userAgent"], HLS_USER_AGENT);
        assert!(hls_client_context(b"ytcfg.set({})").is_none());
    }

    #[test]
    fn reads_embedded_search_results_in_order_with_a_limit() {
        let page = br#"<script>var ytInitialData = {"contents":{"items":[
            {"videoRenderer":{"videoId":"dQw4w9WgXcQ","title":{"runs":[{"text":"A {song}"}]},
              "ownerText":{"runs":[{"text":"An artist"}]},"lengthText":{"simpleText":"1:24"}}},
            {"videoRenderer":{"videoId":"dQw4w9WgXcQ","title":{"simpleText":"Duplicate"}}},
            {"playlistRenderer":{"playlistId":"PL_example"}},
            {"videoRenderer":{"videoId":"abc123def45","title":{"simpleText":"Another song"}}}
        ]}}; nextScript();</script>"#;
        let data: Value = embedded_json(page, b"ytInitialData").unwrap();
        let mut tracks = Vec::new();
        collect_videos(&data["contents"], 2, &mut tracks);

        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[0].metadata.title, "A {song}");
        assert_eq!(tracks[0].metadata.artist.as_deref(), Some("An artist"));
        assert_eq!(tracks[0].metadata.duration, Some(Duration::from_secs(84)));
        assert_eq!(tracks[1].metadata.title, "Another song");
    }

    #[test]
    fn preserves_public_metadata_and_selects_only_supported_cdn_streams() {
        let page = br#"<script>window["ytInitialPlayerResponse"] = {
            "playabilityStatus":{"status":"OK"},
            "videoDetails":{"videoId":"dQw4w9WgXcQ","title":"A track","author":"Artist","lengthSeconds":"100"},
            "streamingData": {
                "adaptiveFormats": [
                    {"mimeType":"audio/webm; codecs=\"opus\"","url":"https://spoof.googlevideo.com.example/opus","bitrate":500000},
                    {"mimeType":"audio/webm; codecs=\"opus\"","signatureCipher":"cipher"},
                    {"mimeType":"audio/webm; codecs=\"opus\"","url":"https://media.googlevideo.com/opus?sig=short-lived","bitrate":120000},
                    {"mimeType":"audio/mp4; codecs=\"mp4a.40.2\"","url":"https://media.googlevideo.com/aac"}
                ],
                "hlsManifestUrl":"https://manifest.googlevideo.com/playlist.m3u8"
            }
        };</script>"#;
        let player: PlayerResponse = embedded_json(page, b"ytInitialPlayerResponse").unwrap();
        let track = player.metadata(VIDEO_ID).unwrap();
        assert_eq!(track.metadata.duration, Some(Duration::from_secs(100)));
        assert_eq!(track.locator, format!("{ORIGIN}/watch?v={VIDEO_ID}"));
        assert!(!track.metadata.webpage_url.contains("sig="));
        let candidates = player.streams.unwrap().candidates();
        assert_eq!(candidates.len(), 3);
        assert_eq!(candidates[0].container, MediaContainer::Webm);
        assert_eq!(candidates[1].container, MediaContainer::Mp4);
        assert_eq!(candidates[2].delivery, MediaDelivery::Hls);
    }

    #[tokio::test]
    async fn playlist_is_explicitly_unsupported() {
        let resolver = YouTubeResolver::new().unwrap();
        let request = TrackRequest::new("https://www.youtube.com/playlist?list=PL_example")
            .expect("valid request");
        let error = resolver.resolve_playlist(&request, 10).await.unwrap_err();
        assert!(error.to_string().contains("playlist expansion"));
    }

    #[test]
    fn parses_search_and_video_targets() {
        assert_eq!(
            target("artist song", false).unwrap(),
            Target::Search("artist song".to_owned())
        );
        for url in [
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            "https://music.youtube.com/watch?v=dQw4w9WgXcQ",
            "https://youtu.be/dQw4w9WgXcQ",
            "https://www.youtube.com/shorts/dQw4w9WgXcQ",
        ] {
            assert_eq!(
                target(url, false).unwrap(),
                Target::Video("dQw4w9WgXcQ".to_owned())
            );
        }
    }

    #[test]
    fn playlist_intent_takes_priority_only_when_requested() {
        let url = "https://www.youtube.com/watch?v=dQw4w9WgXcQ&list=PL_example";
        assert_eq!(
            target(url, true).unwrap(),
            Target::Playlist("PL_example".to_owned())
        );
        assert_eq!(
            target(url, false).unwrap(),
            Target::Video("dQw4w9WgXcQ".to_owned())
        );
    }

    #[test]
    fn rejects_untrusted_hosts_and_invalid_media_urls() {
        assert!(
            target(
                "https://youtube.com.example.test/watch?v=dQw4w9WgXcQ",
                false
            )
            .is_err()
        );
        assert!(target("https://user@youtube.com/watch?v=dQw4w9WgXcQ", false).is_err());
        assert!(valid_media_url(
            "https://example.googlevideo.com/videoplayback"
        ));
        assert!(!valid_media_url(
            "https://googlevideo.com.example.test/videoplayback"
        ));
        assert!(!valid_media_url(
            "http://example.googlevideo.com/videoplayback"
        ));
    }

    #[test]
    fn durable_metadata_never_includes_stream_url() {
        let track = resolved_track("dQw4w9WgXcQ", "Example".to_owned(), None, Some(42), None);
        assert_eq!(track.locator, "https://www.youtube.com/watch?v=dQw4w9WgXcQ");
        assert_eq!(track.metadata.webpage_url, track.locator);
        assert_eq!(track.metadata.duration, Some(Duration::from_secs(42)));
    }
}
