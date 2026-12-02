//! Experimental in-process native audio decoder for direct media.
mod hls;
mod pcm;
mod source;

use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU16, Ordering},
    },
    time::Duration,
};

use opus_pure::OpusDecoder;
use symphonia::core::{
    audio::SampleBuffer,
    codecs::{CODEC_TYPE_AAC, CODEC_TYPE_OPUS, CODEC_TYPE_PCM_S16LE, DecoderOptions},
    errors::Error,
    formats::{FormatOptions, SeekMode, SeekTo},
    io::{MediaSource, MediaSourceStream},
    meta::MetadataOptions,
    probe::Hint,
    units::TimeBase,
};
use tokio::sync::{Semaphore, mpsc};

use super::{DecodeError, DecodeOptions, EncodedOpusFrame, LiveVolume};
use crate::media::{MediaDelivery, PlayableMedia};
use hls::HlsSource;
use pcm::{Message, Pcm};
use source::HttpSource;

static WORKERS: Semaphore = Semaphore::const_new(64);
const SEEK_PREROLL: Duration = Duration::from_millis(120);
const SEEK_FALLBACK: &str = "native packet seek unavailable";

#[derive(Debug)]
pub(super) struct NativeStream {
    cancel: Arc<AtomicBool>,
    receiver: mpsc::Receiver<Message>,
    finished: bool,
}

impl NativeStream {
    pub(super) fn open(
        media: &PlayableMedia,
        options: DecodeOptions,
        ipv4_only: bool,
        volume: LiveVolume,
    ) -> Result<Self, DecodeError> {
        let permit = WORKERS
            .try_acquire()
            .map_err(|_| DecodeError::Native("native decoder capacity reached"))?;
        let media = media.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        // One extra frame of buffering inside the decoder; the playback
        // channel absorbs short scheduling and media input stalls.
        let (sender, receiver) = mpsc::channel(1);
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let status = Arc::new(AtomicU16::new(0));
            let open_source = || -> Result<Box<dyn MediaSource>, DecodeError> {
                match media.delivery {
                    MediaDelivery::Direct => HttpSource::open(
                        &media,
                        ipv4_only,
                        worker_cancel.clone(),
                        status.clone(),
                    )
                    .map(|source| Box::new(source) as Box<dyn MediaSource>),
                    MediaDelivery::Hls => HlsSource::open(
                        &media,
                        ipv4_only,
                        worker_cancel.clone(),
                        status.clone(),
                        options,
                    )
                    .map(|source| Box::new(source) as Box<dyn MediaSource>),
                }
            };
            let direct = media.delivery == MediaDelivery::Direct;
            let mut result = open_source().and_then(|source| {
                decode(source, options, &sender, &worker_cancel, &volume, direct)
            });
            // A failed packet seek may have moved the demuxer. Reopen from byte
            // zero, rather than decoding from an unknown offset. No frames have
            // been emitted on this error path.
            if matches!(&result, Err(DecodeError::Native(message)) if *message == SEEK_FALLBACK)
                && !worker_cancel.load(Ordering::Relaxed)
                && status.load(Ordering::Relaxed) == 0
            {
                tracing::debug!("native packet seek unavailable; using sequential seek");
                result = open_source().and_then(|source| {
                    decode(source, options, &sender, &worker_cancel, &volume, false)
                });
            }
            if !worker_cancel.load(Ordering::Relaxed) {
                let code = status.load(Ordering::Relaxed);
                let terminal = if code != 0 {
                    Err(DecodeError::MediaHttpStatus(code))
                } else {
                    result.map(|()| None)
                };
                let _ = sender.blocking_send(terminal);
            }
        });
        Ok(Self {
            cancel,
            receiver,
            finished: false,
        })
    }

    pub(super) async fn next_frame(&mut self) -> Result<Option<EncodedOpusFrame>, DecodeError> {
        if self.finished {
            return Ok(None);
        }
        match self.receiver.recv().await {
            Some(Ok(Some(frame))) => Ok(Some(frame)),
            Some(terminal) => {
                self.finished = true;
                terminal
            }
            None => {
                self.finished = true;
                Err(DecodeError::Native(
                    "decoder worker stopped without terminal event",
                ))
            }
        }
    }

    pub(super) fn cancel(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        self.receiver.close();
        self.finished = true;
    }
}

impl Drop for NativeStream {
    fn drop(&mut self) {
        self.cancel();
    }
}

fn decode(
    source: Box<dyn MediaSource>,
    options: DecodeOptions,
    sender: &mpsc::Sender<Message>,
    cancel: &AtomicBool,
    volume: &LiveVolume,
    direct_seek: bool,
) -> Result<(), DecodeError> {
    let stream = MediaSourceStream::new(source, Default::default());
    let mut format = symphonia::default::get_probe()
        .format(
            &Hint::new(),
            stream,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .map_err(|_| DecodeError::Native("media probe failed"))?
        .format;
    let track = format
        .tracks()
        .iter()
        .find(|track| {
            matches!(
                track.codec_params.codec,
                CODEC_TYPE_OPUS | CODEC_TYPE_AAC | CODEC_TYPE_PCM_S16LE
            )
        })
        .ok_or(DecodeError::Native("unsupported or missing audio track"))?;
    let id = track.id;
    let params = track.codec_params.clone();
    let mut options = options;
    let mut first_packet = None;
    let mut seeked_midstream = false;
    // Short offsets are cheaper to decode normally. For direct seekable media,
    // jump to an earlier packet and discard only the residual PCM/preroll.
    if direct_seek
        && options.start_at() > SEEK_PREROLL
        && let Some(base) = params.time_base
    {
        let requested = options.start_at();
        let preroll = requested.saturating_sub(SEEK_PREROLL);
        let timestamp = timestamp_at(base, params.start_ts, preroll)
            .ok_or(DecodeError::Native(SEEK_FALLBACK))?;
        let seeked = format
            .seek(
                SeekMode::Accurate,
                SeekTo::TimeStamp {
                    ts: timestamp,
                    track_id: id,
                },
            )
            .map_err(|_| DecodeError::Native(SEEK_FALLBACK))?;
        if seeked.track_id != id {
            return Err(DecodeError::Native(SEEK_FALLBACK));
        }
        // Verify the real first selected packet, not just the reported seek point.
        let packet = loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(DecodeError::Native("cancelled"));
            }
            let packet = format
                .next_packet()
                .map_err(|_| DecodeError::Native(SEEK_FALLBACK))?;
            if packet.track_id() == id {
                break packet;
            }
        };
        let landed = packet_offset(base, params.start_ts, packet.ts())
            .ok_or(DecodeError::Native(SEEK_FALLBACK))?;
        if landed > preroll {
            return Err(DecodeError::Native(SEEK_FALLBACK));
        }
        seeked_midstream = !landed.is_zero();
        options = options.with_start_at(requested.saturating_sub(landed));
        first_packet = Some(packet);
        tracing::debug!(
            target_ms = requested.as_millis() as u64,
            landed_ms = landed.as_millis() as u64,
            "native packet seek"
        );
    }
    let mut opus = None;
    let mut decoder = None;
    let mut preskip = 0;
    let rate = if params.codec == CODEC_TYPE_OPUS {
        let head = params
            .extra_data
            .as_deref()
            .ok_or(DecodeError::Native("missing Opus codec header"))?;
        let (skip, gain) = opus_header(head)?;
        let mut codec = OpusDecoder::new(48_000, 2)
            .map_err(|_| DecodeError::Native("Opus decoder initialization failed"))?;
        codec.gain_q8 = gain;
        // Opus pre-skip applies at stream start, not at a mid-stream packet.
        preskip = if seeked_midstream { 0 } else { skip };
        opus = Some(codec);
        48_000
    } else {
        decoder = Some(
            symphonia::default::get_codecs()
                .make(&params, &DecoderOptions::default())
                .map_err(|_| DecodeError::Native("audio decoder initialization failed"))?,
        );
        params
            .sample_rate
            .ok_or(DecodeError::Native("missing sample rate"))?
    };
    let mut pcm = Pcm::new(rate, options, sender, cancel, volume)?;
    let mut opus_pcm = vec![0.0; 5760 * 2];
    // Reuse the conversion buffer when packet capacity and channel count permit.
    let mut sample_buffer: Option<(usize, usize, SampleBuffer<f32>)> = None;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(DecodeError::Native("cancelled"));
        }
        let packet = match first_packet.take().map_or_else(|| format.next_packet(), Ok) {
            Ok(packet) => packet,
            Err(Error::IoError(error)) if error.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(_) => return Err(DecodeError::Native("media demux failed")),
        };
        if packet.track_id() != id {
            continue;
        }
        if let Some(opus) = opus.as_mut() {
            let samples = opus_pure::packet::samples_48k(&packet.data)
                .map_err(|_| DecodeError::Native("invalid Opus packet"))?;
            if samples == 0 || samples > 5760 {
                return Err(DecodeError::Native("invalid Opus packet duration"));
            }
            let frames = opus
                .decode(&packet.data, samples, &mut opus_pcm)
                .map_err(|_| DecodeError::Native("Opus decode failed"))?;
            let skip = preskip.min(frames);
            preskip -= skip;
            let end = frames.saturating_sub(packet.trim_end as usize);
            if skip < end {
                pcm.push(&opus_pcm[skip * 2..end * 2], 2)?;
            }
        } else if let Some(decoder) = decoder.as_mut() {
            let decoded = decoder
                .decode(&packet)
                .map_err(|_| DecodeError::Native("audio decode failed"))?;
            let spec = *decoded.spec();
            if spec.rate != rate || !(1..=2).contains(&spec.channels.count()) {
                return Err(DecodeError::Native("unsupported or changing audio format"));
            }
            let capacity = decoded.capacity();
            let channels = spec.channels.count();
            if sample_buffer
                .as_ref()
                .is_none_or(|(previous, count, _)| *previous < capacity || *count != channels)
            {
                sample_buffer = Some((
                    capacity,
                    channels,
                    SampleBuffer::<f32>::new(capacity as u64, spec),
                ));
            }
            let (_, _, buffer) = sample_buffer.as_mut().expect("sample buffer initialized");
            buffer.copy_interleaved_ref(decoded);
            pcm.push(buffer.samples(), channels)?;
        }
    }
    pcm.finish()
}

fn timestamp_at(base: TimeBase, start: u64, offset: Duration) -> Option<u64> {
    if base.numer == 0 || base.denom == 0 {
        return None;
    }
    let ticks = offset.as_nanos().checked_mul(u128::from(base.denom))?
        / (u128::from(base.numer) * 1_000_000_000);
    start.checked_add(u64::try_from(ticks).ok()?)
}

fn packet_offset(base: TimeBase, start: u64, timestamp: u64) -> Option<Duration> {
    if base.numer == 0 || base.denom == 0 {
        return None;
    }
    let ticks = timestamp.checked_sub(start)?;
    let nanos = u128::from(ticks) * u128::from(base.numer) * 1_000_000_000
        / u128::from(base.denom);
    Some(Duration::new(
        u64::try_from(nanos / 1_000_000_000).ok()?,
        (nanos % 1_000_000_000) as u32,
    ))
}

fn opus_header(head: &[u8]) -> Result<(usize, i32), DecodeError> {
    if head.len() < 19
        || &head[..8] != b"OpusHead"
        || head[8] > 15
        || !(1..=2).contains(&head[9])
        || head[18] != 0
    {
        return Err(DecodeError::Native("unsupported Opus channel mapping"));
    }
    Ok((
        usize::from(u16::from_le_bytes([head[10], head[11]])),
        i32::from(i16::from_le_bytes([head[16], head[17]])),
    ))
}

#[cfg(test)]
mod tests {
    use std::{io::Cursor, sync::atomic::AtomicBool, time::Duration};

    use gloamwire::voice::VoiceOpusFrameDuration;
    use tokio::sync::mpsc;

    use super::{decode, opus_header, packet_offset, timestamp_at};
    use symphonia::core::units::TimeBase;
    use crate::media::{DecodeOptions, LiveVolume};

    fn wav(rate: u32, channels: u16, frames: usize) -> Vec<u8> {
        let data_size = (frames * usize::from(channels) * 2) as u32;
        let mut data = Vec::new();
        data.extend(b"RIFF");
        data.extend((36 + data_size).to_le_bytes());
        data.extend(b"WAVEfmt ");
        data.extend(16_u32.to_le_bytes());
        data.extend(1_u16.to_le_bytes());
        data.extend(channels.to_le_bytes());
        data.extend(rate.to_le_bytes());
        data.extend((rate * u32::from(channels) * 2).to_le_bytes());
        data.extend((channels * 2).to_le_bytes());
        data.extend(16_u16.to_le_bytes());
        data.extend(b"data");
        data.extend(data_size.to_le_bytes());
        data.resize(data.len() + data_size as usize, 0);
        data
    }

    #[test]
    fn local_wav_produces_discord_frames() {
        for (rate, channels, samples) in [(48_000, 2, 1920), (44_100, 1, 1764)] {
            let (sender, mut receiver) = mpsc::channel(8);
            decode(
                Box::new(Cursor::new(wav(rate, channels, samples))),
                DecodeOptions::default(),
                &sender,
                &AtomicBool::new(false),
                &LiveVolume::new(100),
                true,
            )
            .expect("decode WAV");
            let mut count = 0;
            while let Ok(message) = receiver.try_recv() {
                let frame = message.expect("frame").expect("audio packet");
                assert_eq!(frame.duration(), VoiceOpusFrameDuration::TwentyMs);
                assert_eq!(
                    opus_pure::packet::samples_48k(frame.payload()).unwrap(),
                    960
                );
                count += 1;
            }
            assert_eq!(count, 2);
        }
    }

    #[test]
    fn seek_discards_output_and_final_packet_is_padded() {
        let (sender, mut receiver) = mpsc::channel(8);
        decode(
            Box::new(Cursor::new(wav(48_000, 1, 1500))),
            DecodeOptions::new()
                .with_start_at(Duration::from_millis(20))
                .with_volume_percent(0),
            &sender,
            &AtomicBool::new(false),
            &LiveVolume::new(0),
            true,
        )
        .expect("decode and seek");
        assert!(receiver.try_recv().unwrap().unwrap().is_some());
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn native_seek_timestamp_math_respects_track_origin() {
        let base = TimeBase::new(1, 1000);
        assert_eq!(
            timestamp_at(base, 50, Duration::from_millis(1234)),
            Some(1284)
        );
        assert_eq!(
            packet_offset(base, 50, 1284),
            Some(Duration::from_millis(1234))
        );
        assert_eq!(packet_offset(base, 50, 49), None);
    }

    #[test]
    fn packet_seek_preserves_expected_remaining_wav_frames() {
        // A one-second source, seeking to 940 ms, should emit three frames.
        let (sender, mut receiver) = mpsc::channel(8);
        decode(
            Box::new(Cursor::new(wav(48_000, 2, 48_000))),
            DecodeOptions::new().with_start_at(Duration::from_millis(940)),
            &sender,
            &AtomicBool::new(false),
            &LiveVolume::new(100),
            true,
        )
        .expect("seek WAV");
        let mut count = 0;
        while let Ok(message) = receiver.try_recv() {
            assert!(message.expect("frame").is_some());
            count += 1;
        }
        assert_eq!(count, 3);
    }

    #[test]
    fn cancelled_decoder_does_not_emit_frames() {
        let (sender, mut receiver) = mpsc::channel(8);
        assert!(
            decode(
                Box::new(Cursor::new(wav(48_000, 2, 1920))),
                DecodeOptions::default(),
                &sender,
                &AtomicBool::new(true),
                &LiveVolume::new(100),
                true,
            )
            .is_err()
        );
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn opus_header_rejects_multistream_and_preserves_gain() {
        let mut head = [0; 19];
        head[..8].copy_from_slice(b"OpusHead");
        head[8] = 1;
        head[9] = 2;
        head[10..12].copy_from_slice(&312_u16.to_le_bytes());
        head[16..18].copy_from_slice(&(-128_i16).to_le_bytes());
        assert_eq!(opus_header(&head).unwrap(), (312, -128));
        head[18] = 1;
        assert!(opus_header(&head).is_err());
    }
}
