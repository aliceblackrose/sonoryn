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
        let delay = resampler
            .as_ref()
            .map_or(0, |resampler| resampler.output_delay());
        let skip = u64::try_from(options.start_at().as_nanos() * u128::from(RATE) / 1_000_000_000)
            .map_err(|_| DecodeError::Native("seek offset too large"))?;
        Ok(Self {
            encoder,
            resampler,
            input: [Vec::with_capacity(CHUNK), Vec::with_capacity(CHUNK)],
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
        for frame in pcm.chunks_exact(channels) {
            self.input_frames += 1;
            let left = frame[0];
            let right = frame[channels - 1];
            if self.resampler.is_none() {
                self.output(left, right)?;
            } else {
                self.input[0].push(left);
                self.input[1].push(right);
                if self.input[0].len() == CHUNK {
                    self.resample(false)?;
                }
            }
        }
        Ok(())
    }

    fn resample(&mut self, partial: bool) -> Result<(), DecodeError> {
        let resampler = self.resampler.as_mut().expect("resampler initialized");
        let output = if partial {
            resampler.process_partial(Some(&self.input), None)
        } else {
            resampler.process(&self.input, None)
        }
        .map_err(|_| DecodeError::Native("PCM resampling failed"))?;
        self.input.iter_mut().for_each(Vec::clear);
        for (&left, &right) in output[0].iter().zip(&output[1]) {
            if self.delay > 0 {
                self.delay -= 1;
            } else if self.output_frames < self.target_frames() {
                self.output(left, right)?;
            }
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
            let sample = if sample.is_finite() { sample } else { 0.0 };
            self.frame.push(sample);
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
    use super::{LiveVolume, apply_volume, opus_complexity};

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
