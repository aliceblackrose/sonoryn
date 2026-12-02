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
};

use opus_pure::OpusDecoder;
use symphonia::core::{
    audio::SampleBuffer,
    codecs::{CODEC_TYPE_AAC, CODEC_TYPE_OPUS, CODEC_TYPE_PCM_S16LE, DecoderOptions},
    errors::Error,
    formats::FormatOptions,
    io::{MediaSource, MediaSourceStream},
    meta::MetadataOptions,
    probe::Hint,
};
use tokio::sync::{Semaphore, mpsc};

use super::{DecodeError, DecodeOptions, EncodedOpusFrame, LiveVolume};
use crate::media::{MediaDelivery, PlayableMedia};
use hls::HlsSource;
use pcm::{Message, Pcm};
use source::HttpSource;

static WORKERS: Semaphore = Semaphore::const_new(64);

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
            let source: Result<Box<dyn MediaSource>, DecodeError> = match media.delivery {
                MediaDelivery::Direct => {
                    HttpSource::open(&media, ipv4_only, worker_cancel.clone(), status.clone())
                        .map(|source| Box::new(source) as Box<dyn MediaSource>)
                }
                MediaDelivery::Hls => HlsSource::open(
                    &media,
                    ipv4_only,
                    worker_cancel.clone(),
                    status.clone(),
                    options,
                )
                .map(|source| Box::new(source) as Box<dyn MediaSource>),
            };
            let result =
                source.and_then(|source| decode(source, options, &sender, &worker_cancel, &volume));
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
        preskip = skip;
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
        let packet = match format.next_packet() {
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

    use super::{decode, opus_header};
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
        )
        .expect("decode and seek");
        assert!(receiver.try_recv().unwrap().unwrap().is_some());
        assert!(receiver.try_recv().is_err());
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
