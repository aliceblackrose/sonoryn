//! Experimental in-process native audio decoder for direct media.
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

use super::{DecodeError, DecodeOptions, EncodedOpusFrame};
use crate::media::PlayableMedia;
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
    ) -> Result<Self, DecodeError> {
        let permit = WORKERS.try_acquire()
            .map_err(|_| DecodeError::Native("native decoder capacity reached"))?;
        let media = media.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        // One extra frame of buffering inside the decoder; playback's own
        // bounded channel remains unchanged.
        let (sender, receiver) = mpsc::channel(1);
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let status = Arc::new(AtomicU16::new(0));
            let result = HttpSource::open(&media, ipv4_only, worker_cancel.clone(), status.clone())
                .and_then(|source| decode(Box::new(source), options, &sender, &worker_cancel));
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
                Err(DecodeError::Native("decoder worker stopped without terminal event"))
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
        .find(|track| matches!(track.codec_params.codec, CODEC_TYPE_OPUS | CODEC_TYPE_AAC | CODEC_TYPE_PCM_S16LE))
        .ok_or(DecodeError::Native("unsupported or missing audio track"))?;
    let id = track.id;
    let params = track.codec_params.clone();
    let mut opus = None;
    let mut decoder = None;
    let mut preskip = 0;
    let rate = if params.codec == CODEC_TYPE_OPUS {
        let head = params.extra_data.as_deref()
            .ok_or(DecodeError::Native("missing Opus codec header"))?;
        if head.len() < 19 || &head[..8] != b"OpusHead" || head[8] > 15
            || !(1..=2).contains(&head[9]) || head[18] != 0
        {
            return Err(DecodeError::Native("unsupported Opus channel mapping"));
        }
        let mut codec = OpusDecoder::new(48_000, 2)
            .map_err(|_| DecodeError::Native("Opus decoder initialization failed"))?;
        codec.gain_q8 = i32::from(i16::from_le_bytes([head[16], head[17]]));
        preskip = usize::from(u16::from_le_bytes([head[10], head[11]]));
        opus = Some(codec);
        48_000
    } else {
        decoder = Some(symphonia::default::get_codecs()
            .make(&params, &DecoderOptions::default())
            .map_err(|_| DecodeError::Native("audio decoder initialization failed"))?);
        params.sample_rate.ok_or(DecodeError::Native("missing sample rate"))?
    };
    let mut pcm = Pcm::new(rate, options, sender, cancel)?;
    let mut opus_pcm = vec![0.0; 5760 * 2];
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
            let frames = opus.decode(&packet.data, samples, &mut opus_pcm)
                .map_err(|_| DecodeError::Native("Opus decode failed"))?;
            let skip = preskip.min(frames);
            preskip -= skip;
            let end = frames.saturating_sub(packet.trim_end as usize);
            if skip < end {
                pcm.push(&opus_pcm[skip * 2..end * 2], 2)?;
            }
        } else if let Some(decoder) = decoder.as_mut() {
            let decoded = decoder.decode(&packet)
                .map_err(|_| DecodeError::Native("audio decode failed"))?;
            let spec = *decoded.spec();
            if spec.rate != rate || !(1..=2).contains(&spec.channels.count()) {
                return Err(DecodeError::Native("unsupported or changing audio format"));
            }
            let mut buffer = SampleBuffer::<f32>::new(decoded.capacity() as u64, spec);
            buffer.copy_interleaved_ref(decoded);
            pcm.push(buffer.samples(), spec.channels.count())?;
        }
    }
    pcm.finish()
}
