//! PCM normalization, bounded resampling and raw 20 ms Opus encoding.
use std::sync::atomic::{AtomicBool, Ordering};

use gloamwire::voice::VoiceOpusFrameDuration;
use opus_pure::{Application, OpusEncoder};
use rubato::{
    Resampler, SincFixedIn, SincInterpolationParameters, SincInterpolationType, WindowFunction,
};
use tokio::sync::mpsc;

use super::super::{DecodeError, DecodeOptions, EncodedOpusFrame, LiveVolume};

const RATE: u32 = 48_000;
const CHUNK: usize = 1024;
const FRAME: usize = 960;
const DEFAULT_OPUS_COMPLEXITY: i32 = 6;
const PACKET_CAPACITY: usize = 4000;
pub(super) type Message = Result<Option<EncodedOpusFrame>, DecodeError>;

pub(super) struct Pcm<'a> {
    encoder: OpusEncoder,
    resampler: Option<SincFixedIn<f32>>,
    input: [Vec<f32>; 2],
    resampled: Vec<Vec<f32>>,
    rate: u32,
    input_frames: u64,
    output_frames: u64,
    delay: usize,
    skip: u64,
    volume: &'a LiveVolume,
    frame: Vec<f32>,
    packet: [u8; PACKET_CAPACITY],
    sender: &'a mpsc::Sender<Message>,
    cancel: &'a AtomicBool,
}

impl<'a> Pcm<'a> {
    pub(super) fn new(
        rate: u32,
        options: DecodeOptions,
        sender: &'a mpsc::Sender<Message>,
        cancel: &'a AtomicBool,
        volume: &'a LiveVolume,
    ) -> Result<Self, DecodeError> {
        if !(8_000..=192_000).contains(&rate) {
            return Err(DecodeError::Native("unsupported PCM sample rate"));
        }
        let mut encoder = OpusEncoder::new(48_000, 2, Application::Audio)
            .map_err(|_| DecodeError::Native("Opus encoder initialization failed"))?;
        encoder.bitrate_bps = 96_000;
        encoder.complexity =
            opus_complexity(std::env::var("SONORYN_OPUS_COMPLEXITY").ok().as_deref());
        let resampler = if rate == RATE {
            None
        } else {
            Some(
                SincFixedIn::new(
                    f64::from(RATE) / f64::from(rate),
                    1.0,
                    SincInterpolationParameters {
                        sinc_len: 128,
                        f_cutoff: 0.9,
                        interpolation: SincInterpolationType::Linear,
                        oversampling_factor: 128,
                        window: WindowFunction::BlackmanHarris2,
                    },
                    CHUNK,
                    2,
                )
                .map_err(|_| DecodeError::Native("resampler initialization failed"))?,
            )
        };
        let resampled = resampler
            .as_ref()
            .map_or_else(Vec::new, |resampler| resampler.output_buffer_allocate(true));
        let delay = resampler
            .as_ref()
            .map_or(0, |resampler| resampler.output_delay());
        let skip = u64::try_from(options.start_at().as_nanos() * u128::from(RATE) / 1_000_000_000)
            .map_err(|_| DecodeError::Native("seek offset too large"))?;
        Ok(Self {
            encoder,
            resampler,
            input: [Vec::with_capacity(CHUNK), Vec::with_capacity(CHUNK)],
            resampled,
            rate,
            input_frames: 0,
            output_frames: 0,
            delay,
            skip,
            volume,
            frame: Vec::with_capacity(FRAME * 2),
            packet: [0; PACKET_CAPACITY],
            sender,
            cancel,
        })
    }

    pub(super) fn push(&mut self, pcm: &[f32], channels: usize) -> Result<(), DecodeError> {
        if !(1..=2).contains(&channels) || !pcm.len().is_multiple_of(channels) {
            return Err(DecodeError::Native("unsupported PCM channel layout"));
        }
        if self.resampler.is_none() {
            return self.push_native(pcm, channels);
        }
        for frame in pcm.chunks_exact(channels) {
            self.input_frames += 1;
            self.input[0].push(frame[0]);
            self.input[1].push(frame[channels - 1]);
            if self.input[0].len() == CHUNK {
                self.resample(false)?;
            }
        }
        Ok(())
    }

    // The common 48 kHz path can skip and copy whole spans instead of
    // doing per-sample cancellation checks and bookkeeping.
    fn push_native(&mut self, mut pcm: &[f32], channels: usize) -> Result<(), DecodeError> {
        if self.cancel.load(Ordering::Relaxed) {
            return Err(DecodeError::Native("cancelled"));
        }
        let frames = pcm.len() / channels;
        let skip = self.skip.min(frames as u64) as usize;
        self.skip -= skip as u64;
        self.input_frames += frames as u64;
        self.output_frames += skip as u64;
        pcm = &pcm[skip * channels..];
        while !pcm.is_empty() {
            if self.cancel.load(Ordering::Relaxed) {
                return Err(DecodeError::Native("cancelled"));
            }
            let take = (FRAME - self.frame.len() / 2).min(pcm.len() / channels);
            let (chunk, remaining) = pcm.split_at(take * channels);
            if channels == 2 {
                self.frame.extend(chunk.iter().copied().map(finite_sample));
            } else {
                for &sample in chunk {
                    let sample = finite_sample(sample);
                    self.frame.extend_from_slice(&[sample, sample]);
                }
            }
            self.output_frames += take as u64;
            if self.frame.len() == FRAME * 2 {
                self.emit()?;
            }
            pcm = remaining;
        }
        Ok(())
    }

    fn resample(&mut self, partial: bool) -> Result<(), DecodeError> {
        let resampler = self.resampler.as_mut().expect("resampler initialized");
        if partial {
            // Reuse the input allocation for the zero-padded filter tail.
            for channel in &mut self.input {
                channel.resize(CHUNK, 0.0);
            }
        }
        let (_, written) = resampler
            .process_into_buffer(&self.input, &mut self.resampled, None)
            .map_err(|_| DecodeError::Native("PCM resampling failed"))?;
        self.input.iter_mut().for_each(Vec::clear);
        let target = self.target_frames();
        let start = self.delay.min(written);
        self.delay -= start;
        for index in start..written {
            if self.output_frames >= target {
                break;
            }
            let left = self.resampled[0][index];
            let right = self.resampled[1][index];
            self.output(left, right)?;
        }
        Ok(())
    }

    fn target_frames(&self) -> u64 {
        self.input_frames.saturating_mul(u64::from(RATE)) / u64::from(self.rate)
    }

    fn output(&mut self, left: f32, right: f32) -> Result<(), DecodeError> {
        self.output_frames += 1;
        if self.cancel.load(Ordering::Relaxed) {
            return Err(DecodeError::Native("cancelled"));
        }
        if self.skip > 0 {
            self.skip -= 1;
            return Ok(());
        }
        for sample in [left, right] {
            self.frame.push(finite_sample(sample));
        }
        if self.frame.len() == FRAME * 2 {
            self.emit()?;
        }
        Ok(())
    }

    fn emit(&mut self) -> Result<(), DecodeError> {
        // Read the current gain once per packet, as late as possible before
        // encoding. Already queued packets drain at the previous gain.
        apply_volume(&mut self.frame, self.volume);
        let len = self
            .encoder
            .encode(&self.frame, FRAME, &mut self.packet)
            .map_err(|_| DecodeError::Native("Opus encoding failed"))?;
        let packet = self.packet[..len].to_vec();
        if opus_pure::packet::samples_48k(&packet).ok() != Some(FRAME) {
            return Err(DecodeError::Native("invalid encoded frame duration"));
        }
        self.frame.clear();
        self.sender
            .blocking_send(Ok(Some(EncodedOpusFrame::new(
                packet,
                VoiceOpusFrameDuration::TwentyMs,
            ))))
            .map_err(|_| DecodeError::Native("cancelled"))
    }

    pub(super) fn finish(mut self) -> Result<(), DecodeError> {
        if self.resampler.is_some() {
            // Flush the filter tail, accounting for its initial group delay.
            // Bound the number of flushes even if the resampler makes no progress.
            for _ in 0..4 {
                if self.output_frames >= self.target_frames() {
                    break;
                }
                self.resample(true)?;
            }
            if self.output_frames < self.target_frames() {
                return Err(DecodeError::Native("resampler did not finish"));
            }
        }
        if !self.frame.is_empty() {
            self.frame.resize(FRAME * 2, 0.0);
            self.emit()?;
        }
        Ok(())
    }
}

fn finite_sample(sample: f32) -> f32 {
    if sample.is_finite() { sample } else { 0.0 }
}

// Read once per decoder, not on the per-packet hot path.
fn opus_complexity(value: Option<&str>) -> i32 {
    value
        .and_then(|value| value.parse::<i32>().ok())
        .filter(|value| (0..=10).contains(value))
        .unwrap_or(DEFAULT_OPUS_COMPLEXITY)
}

fn apply_volume(samples: &mut [f32], volume: &LiveVolume) {
    let gain = f32::from(volume.percent()) / 100.0;
    for sample in samples {
        *sample = (*sample * gain).clamp(-1.0, 1.0);
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::atomic::AtomicBool, time::Duration};

    use tokio::sync::mpsc;

    use super::{DecodeOptions, FRAME, LiveVolume, Pcm, apply_volume, opus_complexity};

    #[test]
    fn native_pcm_spans_preserve_seek_and_partial_frame_counts() {
        for channels in [1, 2] {
            let (sender, mut receiver) = mpsc::channel(8);
            let cancel = AtomicBool::new(false);
            let volume = LiveVolume::new(100);
            let options = DecodeOptions::new().with_start_at(Duration::from_millis(20));
            let mut pcm = Pcm::new(48_000, options, &sender, &cancel, &volume).expect("PCM");
            pcm.push(&vec![0.25; 500 * channels], channels)
                .expect("first span");
            pcm.push(&vec![0.25; (FRAME * 3 - 500 + 1) * channels], channels)
                .expect("second span");
            assert_eq!(pcm.skip, 0);
            assert_eq!(pcm.output_frames, (FRAME * 3 + 1) as u64);
            pcm.finish().expect("flush");
            let mut count = 0;
            while let Ok(message) = receiver.try_recv() {
                assert!(message.expect("packet").is_some());
                count += 1;
            }
            assert_eq!(count, 3);
        }
    }

    #[test]
    fn opus_complexity_defaults_and_validates_bounds() {
        for value in [None, Some(""), Some("bad"), Some("-1"), Some("11")] {
            assert_eq!(opus_complexity(value), 6);
        }
        for value in [0, 5, 9, 10] {
            assert_eq!(opus_complexity(Some(&value.to_string())), value);
        }
    }

    #[test]
    fn consecutive_packets_use_updated_gain_including_mute() {
        let volume = LiveVolume::new(100);
        let mut first = [0.5, -0.5];
        apply_volume(&mut first, &volume);
        assert_eq!(first, [0.5, -0.5]);

        volume.set(50);
        let mut second = [0.5, -0.5];
        apply_volume(&mut second, &volume);
        assert_eq!(second, [0.25, -0.25]);

        volume.set(0);
        let mut muted = [0.5, -0.5];
        apply_volume(&mut muted, &volume);
        assert_eq!(muted, [0.0, 0.0]);

        volume.set(100);
        let mut restored = [0.5, -0.5];
        apply_volume(&mut restored, &volume);
        assert_eq!(restored, first);
    }
}
