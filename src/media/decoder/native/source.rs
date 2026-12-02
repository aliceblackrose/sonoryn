//! Strict, bounded range-backed input for direct HTTPS media.
use std::{
    io::{self, Read, Seek, SeekFrom},
    net::IpAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU16, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use reqwest::{
    blocking::Client,
    header::{ACCEPT_ENCODING, CONTENT_RANGE, HeaderMap, HeaderName, HeaderValue, RANGE},
};
use symphonia::core::io::MediaSource;
use tokio::sync::Semaphore;

use super::super::DecodeError;
use crate::media::{PlayableMedia, strawcore::valid_media_url};

const CHUNK: u64 = 256 * 1024;
const READ_AHEAD_THRESHOLD: u64 = 32 * 1024;
static READ_AHEAD_SLOTS: Semaphore = Semaphore::const_new(16);

#[derive(Clone)]
struct RangeRequest {
    client: Client,
    url: reqwest::Url,
    headers: HeaderMap,
    cancel: Arc<AtomicBool>,
}

struct RangeChunk {
    start: u64,
    total: u64,
    data: Vec<u8>,
}

type FetchResult = (io::Result<RangeChunk>, u16);

struct ReadAhead {
    start: u64,
    receiver: Mutex<mpsc::Receiver<FetchResult>>,
}

pub(super) struct HttpSource {
    request: RangeRequest,
    status: Arc<AtomicU16>,
    position: u64,
    length: u64,
    cache_start: u64,
    cache: Vec<u8>,
    read_ahead: Option<ReadAhead>,
}

impl HttpSource {
    pub(super) fn open(
        media: &PlayableMedia,
        ipv4_only: bool,
        cancel: Arc<AtomicBool>,
        status: Arc<AtomicU16>,
    ) -> Result<Self, DecodeError> {
        if !valid_media_url(&media.url) {
            return Err(DecodeError::Native("untrusted media URL"));
        }
        let url = reqwest::Url::parse(&media.url)
            .map_err(|_| DecodeError::Native("invalid media URL"))?;
        let mut builder = Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(15))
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
            .map_err(|_| DecodeError::Native("HTTP client initialization failed"))?;
        let mut headers = HeaderMap::new();
        for (name, value) in &media.http_headers {
            let name = HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| DecodeError::Native("invalid media header"))?;
            let value = HeaderValue::from_str(value)
                .map_err(|_| DecodeError::Native("invalid media header"))?;
            if name != RANGE && name != ACCEPT_ENCODING {
                headers.insert(name, value);
            }
        }
        headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
        let mut source = Self {
            request: RangeRequest {
                client,
                url,
                headers,
                cancel,
            },
            status,
            position: 0,
            length: 0,
            cache_start: 0,
            cache: Vec::new(),
            read_ahead: None,
        };
        source.fetch(0).map_err(|_| {
            let status = source.status.load(Ordering::Relaxed);
            if status == 0 {
                DecodeError::Native("initial HTTP range request failed")
            } else {
                DecodeError::MediaHttpStatus(status)
            }
        })?;
        Ok(source)
    }

    fn fetch(&mut self, start: u64) -> io::Result<()> {
        if self.request.cancel.load(Ordering::Relaxed) {
            return Err(io::Error::other("media read cancelled"));
        }
        let mut result = None;
        if let Some(mut pending) = self.read_ahead.take() {
            let receiver = pending.receiver.get_mut().expect("read-ahead receiver");
            if pending.start == start {
                // The network request normally completes while the current
                // range is still being decoded.
                result = receiver.recv().ok();
            } else if matches!(receiver.try_recv(), Err(mpsc::TryRecvError::Empty)) {
                // Random demuxer seeks must not spawn unbounded work. Retain
                // the single outstanding request until it completes.
                self.read_ahead = Some(pending);
            }
        }
        let (chunk, code) = match result {
            // A transient speculative failure may be retried on demand.
            Some((Err(_), 0)) | None => self.request.fetch(start, self.length),
            Some(result) => result,
        };
        if code != 0 {
            self.status.store(code, Ordering::Relaxed);
        }
        let chunk = chunk?;
        if self.length != 0 && chunk.total != self.length {
            return Err(io::Error::other("inconsistent media content range"));
        }
        self.cache_start = chunk.start;
        self.cache = chunk.data;
        self.length = chunk.total;
        Ok(())
    }

    fn maybe_read_ahead(&mut self) {
        if self.request.cancel.load(Ordering::Relaxed) || self.read_ahead.is_some() {
            return;
        }
        let Some(start) = read_ahead_start(
            self.cache_start,
            self.cache.len() as u64,
            self.position,
            self.length,
        ) else {
            return;
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let Ok(permit) = READ_AHEAD_SLOTS.try_acquire() else {
            return;
        };
        let request = self.request.clone();
        let length = self.length;
        let (sender, receiver) = mpsc::sync_channel(1);
        runtime.spawn_blocking(move || {
            let _permit = permit;
            // Speculative errors are not published to the active decoder
            // unless this exact range is actually needed.
            let _ = sender.send(request.fetch(start, length));
        });
        self.read_ahead = Some(ReadAhead {
            start,
            receiver: Mutex::new(receiver),
        });
    }
}

impl RangeRequest {
    fn fetch(&self, start: u64, length: u64) -> FetchResult {
        let status = AtomicU16::new(0);
        let result = self.fetch_inner(start, length, &status);
        (result, status.load(Ordering::Relaxed))
    }

    fn fetch_inner(
        &self,
        start: u64,
        length: u64,
        status: &AtomicU16,
    ) -> io::Result<RangeChunk> {
        if self.cancel.load(Ordering::Relaxed) {
            return Err(io::Error::other("media read cancelled"));
        }
        let mut end = start.saturating_add(CHUNK - 1);
        if length != 0 {
            end = end.min(length - 1);
        }
        let started = Instant::now();
        let response = self
            .client
            .get(self.url.clone())
            .headers(self.headers.clone())
            .header(RANGE, format!("bytes={start}-{end}"))
            .send()
            .map_err(|_| io::Error::other("media request failed"))?;
        let code = response.status().as_u16();
        if code != 206 {
            if code >= 400 {
                status.store(code, Ordering::Relaxed);
            }
            return Err(io::Error::other("media server did not honor range request"));
        }
        let range = response
            .headers()
            .get(CONTENT_RANGE)
            .and_then(|value| value.to_str().ok())
            .and_then(parse_range)
            .ok_or_else(|| io::Error::other("invalid media content range"))?;
        let (first, last, total) = range;
        if first != start
            || last > end
            || last >= total
            || last < first
            || (length != 0 && total != length)
        {
            return Err(io::Error::other("inconsistent media content range"));
        }
        let expected = last - first + 1;
        let mut data = Vec::with_capacity(expected as usize);
        response
            .take(expected + 1)
            .read_to_end(&mut data)
            .map_err(|_| io::Error::other("media range read failed"))?;
        if data.len() as u64 != expected {
            return Err(io::Error::other("truncated or oversized media range"));
        }
        let elapsed = started.elapsed();
        if elapsed >= Duration::from_millis(250) {
            tracing::debug!(
                range_bytes = expected,
                fetch_ms = elapsed.as_millis() as u64,
                "media HTTP range download slow"
            );
        }
        Ok(RangeChunk {
            start: first,
            total,
            data,
        })
    }
}

fn read_ahead_start(cache_start: u64, cache_len: u64, position: u64, total: u64) -> Option<u64> {
    let end = cache_start.checked_add(cache_len)?;
    if cache_len == 0 || position < cache_start || position > end || end >= total {
        return None;
    }
    (position - cache_start >= READ_AHEAD_THRESHOLD.min(cache_len)).then_some(end)
}

fn parse_range(value: &str) -> Option<(u64, u64, u64)> {
    let (range, total) = value.strip_prefix("bytes ")?.split_once('/')?;
    let (start, end) = range.split_once('-')?;
    Some((start.parse().ok()?, end.parse().ok()?, total.parse().ok()?))
}

impl Read for HttpSource {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if self.request.cancel.load(Ordering::Relaxed) {
            return Err(io::Error::other("media read cancelled"));
        }
        if output.is_empty() || self.position >= self.length {
            return Ok(0);
        }
        if self.position < self.cache_start
            || self.position - self.cache_start >= self.cache.len() as u64
        {
            self.fetch(self.position)?;
        }
        let offset = (self.position - self.cache_start) as usize;
        let count = output.len().min(self.cache.len() - offset);
        output[..count].copy_from_slice(&self.cache[offset..offset + count]);
        self.position += count as u64;
        self.maybe_read_ahead();
        Ok(count)
    }
}

impl Seek for HttpSource {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        let position = match from {
            SeekFrom::Start(value) => Some(value),
            SeekFrom::Current(value) => self.position.checked_add_signed(value),
            SeekFrom::End(value) => self.length.checked_add_signed(value),
        }
        .ok_or_else(|| io::Error::other("invalid media seek"))?;
        self.position = position;
        Ok(position)
    }
}

impl MediaSource for HttpSource {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        Some(self.length)
    }
}

#[cfg(test)]
mod tests {
    use super::{CHUNK, READ_AHEAD_THRESHOLD, parse_range, read_ahead_start};

    #[test]
    fn read_ahead_is_bounded_and_respects_seeks_and_eof() {
        assert_eq!(read_ahead_start(0, CHUNK, 0, CHUNK * 3), None);
        assert_eq!(
            read_ahead_start(0, CHUNK, READ_AHEAD_THRESHOLD, CHUNK * 3),
            Some(CHUNK)
        );
        assert_eq!(read_ahead_start(CHUNK, CHUNK, 0, CHUNK * 3), None);
        assert_eq!(read_ahead_start(0, CHUNK, CHUNK + 1, CHUNK * 3), None);
        assert_eq!(read_ahead_start(CHUNK, CHUNK, CHUNK * 2, CHUNK * 2), None);
    }

    #[test]
    fn content_range_requires_known_total() {
        assert_eq!(parse_range("bytes 0-99/200"), Some((0, 99, 200)));
        assert_eq!(parse_range("bytes 0-99/*"), None);
        assert_eq!(parse_range("items 0-99/200"), None);
    }
}
