//! Experimental HLS input for unencrypted fragmented MP4 playlists.
//! Unsupported delivery features fail explicitly instead of being guessed.
use std::{
    collections::VecDeque,
    io::{self, Cursor, Read, Seek, SeekFrom},
    net::IpAddr,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU16, Ordering},
    },
    thread,
    time::Duration,
};

use m3u8_rs::{AlternativeMediaType, ByteRange, MasterPlaylist, MediaPlaylist, Playlist};
use reqwest::{
    Url,
    blocking::Client,
    header::{ACCEPT_ENCODING, CONTENT_RANGE, HeaderMap, HeaderName, HeaderValue, RANGE},
};
use symphonia::core::io::MediaSource;

use super::super::{DecodeError, DecodeOptions};
use crate::media::{PlayableMedia, soundcloud::valid_media_url};

const MAX_MANIFEST: usize = 512 * 1024;
const MAX_SEGMENT: usize = 8 * 1024 * 1024;
const MAX_SEGMENTS: usize = 4096;

struct Fetcher {
    client: Client,
    headers: HeaderMap,
    cancel: Arc<AtomicBool>,
    status: Arc<AtomicU16>,
}

impl Fetcher {
    fn new(
        media: &PlayableMedia,
        ipv4_only: bool,
        cancel: Arc<AtomicBool>,
        status: Arc<AtomicU16>,
    ) -> Result<Self, DecodeError> {
        let mut builder = Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(12))
            .no_gzip()
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                if attempt.previous().len() >= 5 || !valid_media_url(attempt.url().as_str()) {
                    attempt.stop()
                } else {
                    attempt.follow()
                }
            }));
        if ipv4_only {
            builder = builder.local_address(IpAddr::from([0, 0, 0, 0]));
        }
        let client = builder
            .build()
            .map_err(|_| DecodeError::Native("HLS client initialization failed"))?;
        let mut headers = HeaderMap::new();
        for (name, value) in &media.http_headers {
            let name = HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| DecodeError::Native("invalid HLS header"))?;
            let value = HeaderValue::from_str(value)
                .map_err(|_| DecodeError::Native("invalid HLS header"))?;
            if name != RANGE && name != ACCEPT_ENCODING {
                headers.insert(name, value);
            }
        }
        headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
        Ok(Self {
            client,
            headers,
            cancel,
            status,
        })
    }

    fn get(&self, resource: &Resource, limit: usize) -> Result<(Url, Vec<u8>), DecodeError> {
        if self.cancel.load(Ordering::Relaxed) || !valid_media_url(resource.url.as_str()) {
            return Err(DecodeError::Native("HLS cancelled or untrusted URL"));
        }
        let mut request = self
            .client
            .get(resource.url.clone())
            .headers(self.headers.clone());
        if let Some((start, end)) = resource.range {
            if end - start >= limit as u64 {
                return Err(DecodeError::Native("HLS range exceeds segment limit"));
            }
            request = request.header(RANGE, format!("bytes={start}-{end}"));
        }
        let response = request
            .send()
            .map_err(|_| DecodeError::Native("HLS HTTP request failed"))?;
        let code = response.status().as_u16();
        if code >= 400 {
            self.status.store(code, Ordering::Relaxed);
            return Err(DecodeError::MediaHttpStatus(code));
        }
        if let Some((start, end)) = resource.range {
            let range = response
                .headers()
                .get(CONTENT_RANGE)
                .and_then(|value| value.to_str().ok());
            if code != 206 || !range.is_some_and(|range| matches_range(range, start, end)) {
                return Err(DecodeError::Native("unexpected HLS byte range response"));
            }
        } else if code != 200 {
            return Err(DecodeError::Native("unexpected HLS HTTP status"));
        }
        let resolved = response.url().clone();
        let mut bytes = Vec::new();
        response
            .take(limit as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| DecodeError::Native("HLS response read failed"))?;
        if bytes.is_empty() || bytes.len() > limit {
            return Err(DecodeError::Native("empty or oversized HLS response"));
        }
        if resource
            .range
            .is_some_and(|(start, end)| bytes.len() as u64 != end - start + 1)
        {
            return Err(DecodeError::Native("incomplete HLS byte range"));
        }
        Ok((resolved, bytes))
    }

    fn playlist(&self, url: &Url) -> Result<(Url, Playlist), DecodeError> {
        let (resolved, bytes) = self.get(
            &Resource {
                url: url.clone(),
                range: None,
            },
            MAX_MANIFEST,
        )?;
        let text = std::str::from_utf8(&bytes)
            .map_err(|_| DecodeError::Native("invalid HLS manifest encoding"))?;
        if text.lines().any(|line| {
            line.starts_with("#EXT-X-KEY:")
                || line.starts_with("#EXT-X-SESSION-KEY:")
                || line.starts_with("#EXT-X-GAP")
                || line.starts_with("#EXT-X-PART:")
                || line.starts_with("#EXT-X-SKIP:")
        }) {
            return Err(DecodeError::Native(
                "unsupported encrypted or partial HLS playlist",
            ));
        }
        let playlist = m3u8_rs::parse_playlist_res(&bytes)
            .map_err(|_| DecodeError::Native("invalid HLS manifest"))?;
        Ok((resolved, playlist))
    }
}

fn trusted_join(base: &Url, uri: &str) -> Result<Url, DecodeError> {
    let url = base
        .join(uri)
        .map_err(|_| DecodeError::Native("invalid HLS URI"))?;
    if !valid_media_url(url.as_str()) {
        return Err(DecodeError::Native("untrusted HLS URI"));
    }
    Ok(url)
}

fn audio_uri(master: &MasterPlaylist) -> Result<&str, DecodeError> {
    // Prefer a default audio rendition; otherwise an audio-only AAC variant.
    if let Some(uri) = master
        .alternatives
        .iter()
        .filter(|media| media.media_type == AlternativeMediaType::Audio && media.default)
        .find_map(|media| media.uri.as_deref())
    {
        return Ok(uri);
    }
    master
        .variants
        .iter()
        .filter(|variant| {
            !variant.is_i_frame
                && variant.codecs.as_deref().is_some_and(|codecs| {
                    codecs
                        .split(',')
                        .all(|codec| codec.trim().starts_with("mp4a."))
                })
        })
        .max_by_key(|variant| variant.bandwidth)
        .map(|variant| variant.uri.as_str())
        .ok_or(DecodeError::Native("no supported HLS audio rendition"))
}

fn matches_range(header: &str, start: u64, end: u64) -> bool {
    let Some((range, total)) = header
        .strip_prefix("bytes ")
        .and_then(|header| header.split_once('/'))
    else {
        return false;
    };
    let Some((actual_start, actual_end)) = range.split_once('-') else {
        return false;
    };
    actual_start.parse() == Ok(start)
        && actual_end.parse() == Ok(end)
        && (total == "*" || total.parse::<u64>().is_ok_and(|length| length > end))
}

#[derive(PartialEq, Eq)]
struct Resource {
    url: Url,
    range: Option<(u64, u64)>,
}

impl Resource {
    fn new(
        url: Url,
        range: Option<&ByteRange>,
        previous: Option<&Self>,
    ) -> Result<Self, DecodeError> {
        let range = range
            .map(|range| {
                let start = range
                    .offset
                    .or_else(|| {
                        let previous = previous.filter(|previous| previous.url == url)?;
                        previous.range?.1.checked_add(1)
                    })
                    .ok_or(DecodeError::Native("missing HLS byte range offset"))?;
                let end = range
                    .length
                    .checked_sub(1)
                    .and_then(|length| start.checked_add(length))
                    .ok_or(DecodeError::Native("invalid HLS byte range length"))?;
                Ok::<_, DecodeError>((start, end))
            })
            .transpose()?;
        Ok(Self { url, range })
    }
}

struct Plan {
    map: Resource,
    segments: VecDeque<Resource>,
    next: u64,
    end: bool,
    target: Duration,
}

fn plan(base: &Url, playlist: &MediaPlaylist, next: Option<u64>) -> Result<Plan, DecodeError> {
    if playlist.i_frames_only
        || playlist.segments.is_empty()
        || playlist.segments.len() > MAX_SEGMENTS
    {
        return Err(DecodeError::Native("unsupported HLS playlist size or type"));
    }
    let end_seq = playlist
        .media_sequence
        .checked_add(playlist.segments.len() as u64)
        .ok_or(DecodeError::Native("HLS sequence overflow"))?;
    let first = next.unwrap_or_else(|| {
        if playlist.end_list {
            playlist.media_sequence
        } else {
            end_seq.saturating_sub(3).max(playlist.media_sequence)
        }
    });
    if first < playlist.media_sequence || first > end_seq {
        return Err(DecodeError::Native("HLS live window lost"));
    }
    let mut init = None;
    let mut segments = VecDeque::new();
    let mut previous_skipped = None;
    for (index, segment) in playlist.segments.iter().enumerate() {
        if segment.key.is_some() || segment.discontinuity {
            return Err(DecodeError::Native("unsupported HLS key or discontinuity"));
        }
        if let Some(map) = &segment.map {
            let resource =
                Resource::new(trusted_join(base, &map.uri)?, map.byte_range.as_ref(), None)?;
            if init.as_ref().is_some_and(|old| old != &resource) {
                return Err(DecodeError::Native("HLS initialization changed"));
            }
            init = Some(resource);
        }
        let resource = Resource::new(
            trusted_join(base, &segment.uri)?,
            segment.byte_range.as_ref(),
            segments.back().or(previous_skipped.as_ref()),
        )?;
        if playlist.media_sequence + index as u64 >= first {
            if init.is_none() {
                return Err(DecodeError::Native(
                    "HLS requires fragmented MP4 initialization",
                ));
            }
            segments.push_back(resource);
        } else {
            previous_skipped = Some(resource);
        }
    }
    let map = init.ok_or(DecodeError::Native(
        "HLS requires fragmented MP4 initialization",
    ))?;
    Ok(Plan {
        map,
        segments,
        next: end_seq,
        end: playlist.end_list,
        target: Duration::from_secs(playlist.target_duration.clamp(1, 5)),
    })
}

pub(super) struct HlsSource {
    fetcher: Fetcher,
    playlist: Url,
    state: Plan,
    current: Cursor<Vec<u8>>,
    position: u64,
}

impl HlsSource {
    pub(super) fn open(
        media: &PlayableMedia,
        ipv4_only: bool,
        cancel: Arc<AtomicBool>,
        status: Arc<AtomicU16>,
        options: DecodeOptions,
    ) -> Result<Self, DecodeError> {
        let fetcher = Fetcher::new(media, ipv4_only, cancel, status)?;
        let url = Url::parse(&media.url).map_err(|_| DecodeError::Native("invalid HLS URL"))?;
        let (mut url, mut parsed) = fetcher.playlist(&url)?;
        if let Playlist::MasterPlaylist(master) = &parsed {
            let rendition = trusted_join(&url, audio_uri(master)?)?;
            (url, parsed) = fetcher.playlist(&rendition)?;
        }
        let Playlist::MediaPlaylist(playlist) = parsed else {
            return Err(DecodeError::Native(
                "nested HLS master playlist unsupported",
            ));
        };
        if !playlist.end_list && !options.start_at().is_zero() {
            return Err(DecodeError::Native("live HLS seeking is unsupported"));
        }
        let state = plan(&url, &playlist, None)?;
        let (_, init) = fetcher.get(&state.map, MAX_SEGMENT)?;
        Ok(Self {
            fetcher,
            playlist: url,
            state,
            current: Cursor::new(init),
            position: 0,
        })
    }

    fn next_segment(&mut self) -> Result<bool, DecodeError> {
        for attempt in 0..4 {
            if let Some(segment) = self.state.segments.pop_front() {
                let (_, bytes) = self.fetcher.get(&segment, MAX_SEGMENT)?;
                self.current = Cursor::new(bytes);
                return Ok(true);
            }
            if self.state.end {
                return Ok(false);
            }
            if attempt == 3 {
                break;
            }
            for _ in 0..self.state.target.as_millis() / 100 {
                if self.fetcher.cancel.load(Ordering::Relaxed) {
                    return Err(DecodeError::Native("HLS cancelled"));
                }
                thread::sleep(Duration::from_millis(100));
            }
            let (url, playlist) = self.fetcher.playlist(&self.playlist)?;
            let Playlist::MediaPlaylist(playlist) = playlist else {
                return Err(DecodeError::Native("HLS playlist type changed"));
            };
            let updated = plan(&url, &playlist, Some(self.state.next))?;
            if updated.map != self.state.map {
                return Err(DecodeError::Native("HLS initialization changed"));
            }
            self.playlist = url;
            self.state = updated;
        }
        Err(DecodeError::Native("HLS live playlist stalled"))
    }
}

impl Read for HlsSource {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if output.is_empty() {
            return Ok(0);
        }
        loop {
            if self.fetcher.cancel.load(Ordering::Relaxed) {
                return Err(io::Error::other("HLS cancelled"));
            }
            let count = self.current.read(output)?;
            if count > 0 {
                self.position = self.position.saturating_add(count as u64);
                return Ok(count);
            }
            if !self.next_segment().map_err(io::Error::other)? {
                return Ok(0);
            }
        }
    }
}

impl Seek for HlsSource {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        if matches!(from, SeekFrom::Current(0))
            || matches!(from, SeekFrom::Start(position) if position == self.position)
        {
            Ok(self.position)
        } else {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "HLS source is sequential",
            ))
        }
    }
}

impl MediaSource for HlsSource {
    fn is_seekable(&self) -> bool {
        false
    }

    fn byte_len(&self) -> Option<u64> {
        None
    }
}

#[cfg(test)]
mod tests {
    use reqwest::Url;

    use super::{plan, trusted_join};

    #[test]
    fn plans_soundcloud_byte_range_segments() {
        let url = Url::parse("https://cf-hls-media.sndcdn.com/media/index.m3u8").unwrap();
        let manifest = b"#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:4\n#EXT-X-MAP:URI=\"audio.mp4\",BYTERANGE=\"100@0\"\n#EXTINF:4,\n#EXT-X-BYTERANGE:200@100\naudio.mp4\n#EXTINF:4,\n#EXT-X-BYTERANGE:150\naudio.mp4\n#EXT-X-ENDLIST\n";
        let playlist = m3u8_rs::parse_media_playlist_res(manifest).unwrap();
        let planned = plan(&url, &playlist, None).unwrap();
        assert_eq!(planned.map.range, Some((0, 99)));
        assert_eq!(planned.segments[0].range, Some((100, 299)));
        assert_eq!(planned.segments[1].range, Some((300, 449)));
        assert!(super::matches_range("bytes 300-449/450", 300, 449));
        assert!(!super::matches_range("bytes 301-449/450", 300, 449));
    }

    #[test]
    fn plans_fragmented_mp4_and_rejects_external_hosts() {
        let url = Url::parse("https://cf-hls-media.sndcdn.com/media/index.m3u8").unwrap();
        let manifest = b"#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:7\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:4,\nseg7.m4s\n#EXTINF:4,\nseg8.m4s\n#EXT-X-ENDLIST\n";
        let playlist = m3u8_rs::parse_media_playlist_res(manifest).unwrap();
        let planned = plan(&url, &playlist, None).unwrap();
        assert_eq!(planned.next, 9);
        assert_eq!(planned.segments.len(), 2);
        assert!(planned.end);
        assert!(trusted_join(&url, "https://example.com/segment").is_err());
        assert!(plan(&url, &playlist, Some(6)).is_err());
    }
}
