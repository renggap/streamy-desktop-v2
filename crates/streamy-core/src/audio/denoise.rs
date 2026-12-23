//! Microphone noise suppression (DeepFilterNet3 via the pure-Rust `dfn3_rs`).
//!
//! The model runs at 48 kHz in 480-frame (10 ms) blocks, one instance per
//! channel, so the mic is converted to 48 kHz first, denoised, then converted
//! to the encoder's format. Output lags input by a fixed 30 ms (`ALGORITHM_DELAY`,
//! 10 ms STFT overlap plus two lookahead frames) whether suppression is on or
//! off, so toggling it live never shifts the signal. Strength is the model's
//! own `atten_lim` (how far it may pull noise down, in dB); changes ramp over
//! 20 ms in the library so they don't click.

use dfn3_rs::{Denoiser, FRAME_SIZE, SAMPLE_RATE};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;

use crate::audio::resample::CaptureConverter;
use crate::audio::switch::InputControl;

const RATE: u32 = SAMPLE_RATE;
const BLOCK: usize = FRAME_SIZE;
/// Length of the library's fade-in when inference resumes; match it for ramp changes.
const RAMP: Duration = Duration::from_millis(20);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum NoiseSuppression {
    #[default]
    Off,
    Low,
    Medium,
    High,
}

impl NoiseSuppression {
    /// `atten_lim` in dB: the most the model may attenuate. 0 is a clean bypass
    /// (delayed dry audio), 100 is unlimited (the library default).
    pub fn atten_lim_db(self) -> f32 {
        match self {
            Self::Off => 0.0,
            Self::Low => 6.0,
            Self::Medium => 18.0,
            Self::High => 100.0,
        }
    }

    pub(crate) fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Low,
            2 => Self::Medium,
            3 => Self::High,
            _ => Self::Off,
        }
    }
}

struct Lane {
    df: Denoiser,
    input: Vec<f32>,
    frame: [f32; BLOCK],
}

/// Device PCM -> (optionally denoised) PCM at the encoder's format.
pub struct MicProcessor {
    pre: CaptureConverter,
    post: CaptureConverter,
    control: Arc<InputControl>,
    lanes: Vec<Lane>,
    last_db: f32,
    block: Vec<f32>,
}

impl MicProcessor {
    pub fn new(
        in_rate: u32,
        in_channels: usize,
        out_rate: u32,
        out_channels: usize,
        control: Arc<InputControl>,
    ) -> Result<Self, String> {
        let lanes = (0..out_channels)
            .map(|_| Lane {
                df: Denoiser::new(),
                input: Vec::with_capacity(BLOCK * 2),
                frame: [0.0; BLOCK],
            })
            .collect();
        Ok(Self {
            pre: CaptureConverter::new(in_rate, in_channels, RATE, out_channels)?,
            post: CaptureConverter::new(RATE, out_channels, out_rate, out_channels)?,
            control,
            lanes,
            // Denoiser::new() starts at the library default (100 dB); say so,
            // or the first block never ramps to the real target.
            last_db: NoiseSuppression::High.atten_lim_db(),
            block: Vec::with_capacity(BLOCK * out_channels),
        })
    }

    /// Interleaved f32 at the device format in, interleaved i16 at the encoder format out.
    pub fn process(&mut self, input: &[f32]) -> Vec<i16> {
        let ch = self.lanes.len();
        for frame in self.pre.process_f32(input).chunks_exact(ch) {
            for (lane, &s) in self.lanes.iter_mut().zip(frame) {
                lane.input.push(s);
            }
        }

        let mut out = Vec::new();
        while self.lanes[0].input.len() >= BLOCK {
            let target = self.control.noise_suppression().atten_lim_db();
            let from = self.last_db;
            self.block.clear();
            self.block.resize(BLOCK * ch, 0.0);

            for (c, lane) in self.lanes.iter_mut().enumerate() {
                if target != from {
                    lane.df.set_attenuation_limit_smooth(target, RAMP);
                }
                lane.frame.copy_from_slice(&lane.input[..BLOCK]);
                lane.df.process_frame(&mut lane.frame);
                for i in 0..BLOCK {
                    self.block[i * ch + c] = lane.frame[i];
                }
                lane.input.drain(..BLOCK);
            }

            self.last_db = target;
            out.extend(self.post.process(&self.block));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::switch::InputKind;
    use dfn3_rs::ALGORITHM_DELAY;

    /// Deterministic white noise in [-amp, amp].
    fn noise(n: usize, amp: f32, seed: &mut u32) -> Vec<f32> {
        (0..n)
            .map(|_| {
                *seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                ((*seed >> 8) as f32 / (1u32 << 24) as f32 * 2.0 - 1.0) * amp
            })
            .collect()
    }

    /// 48 kHz mono in and out (no resampling), so blocks map 1:1.
    fn run(level: NoiseSuppression, input: &[f32]) -> Vec<i16> {
        let control = InputControl::new(InputKind::Mic, 1.0);
        control.set_noise_suppression(level);
        let mut p = MicProcessor::new(48_000, 1, 48_000, 1, control).unwrap();
        input.chunks(BLOCK).flat_map(|b| p.process(b)).collect()
    }

    #[test]
    fn off_passes_audio_through_at_the_target_rate() {
        let control = InputControl::new(InputKind::Mic, 1.0);
        let mut p = MicProcessor::new(44_100, 2, 22_050, 1, control).unwrap();
        let mut produced = 0;
        for _ in 0..100 {
            produced += p.process(&vec![0.25; 441 * 2]).len();
        }
        // 1 s in -> ~1 s out, less what sits in the resamplers and the 30 ms delay.
        assert!((21_000..=22_050).contains(&produced), "{produced}");
    }

    #[test]
    fn off_is_the_input_delayed_by_the_algorithm_delay() {
        let input = noise(BLOCK * 20, 0.05, &mut 1);
        let out = run(NoiseSuppression::Off, &input);
        assert_eq!(out.len(), input.len());
        assert!(out[..ALGORITHM_DELAY].iter().all(|&s| s == 0));
        for (o, x) in out[ALGORITHM_DELAY..].iter().zip(&input) {
            // f32_sample_to_i16 truncates with a 32767 scale, so allow 2 LSB.
            assert!(
                (*o as f32 - x * 32_768.0).abs() <= 2.0,
                "{o} vs {}",
                x * 32_768.0
            );
        }
    }

    /// Delayed by ALGORITHM_DELAY, rounded to i16 the way `post.process` does.
    fn delayed(input: &[f32]) -> Vec<i16> {
        (0..input.len())
            .map(|i| {
                let s = i
                    .checked_sub(ALGORITHM_DELAY)
                    .map(|j| input[j])
                    .unwrap_or(0.0);
                (s * 32_768.0).round().clamp(-32_768.0, 32_767.0) as i16
            })
            .collect()
    }

    #[test]
    fn suppression_pulls_noise_down_and_keeps_latency_constant() {
        let input = noise(BLOCK * 60, 0.1, &mut 2);
        let dry = delayed(&input);
        let energy = |xs: &[i16]| xs.iter().map(|&s| (s as f64).powi(2)).sum::<f64>();
        let dry_e = energy(&dry[ALGORITHM_DELAY + BLOCK * 4..]);
        for level in [
            NoiseSuppression::Low,
            NoiseSuppression::Medium,
            NoiseSuppression::High,
        ] {
            let out = run(level, &input);
            // Same length and still aligned: the first 30 ms are silence, nothing shifts.
            assert_eq!(out.len(), input.len());
            assert!(out[..ALGORITHM_DELAY].iter().all(|&s| s == 0), "{level:?}");
            // White noise has no speech to keep; the model must reduce it.
            let wet_e = energy(&out[ALGORITHM_DELAY + BLOCK * 4..]);
            assert!(
                wet_e < dry_e * 0.9,
                "{level:?}: noise energy {wet_e} vs dry {dry_e}"
            );
        }
    }

    #[test]
    fn switching_strength_live_keeps_the_stream_flowing() {
        let control = InputControl::new(InputKind::Mic, 1.0);
        let mut p = MicProcessor::new(48_000, 1, 48_000, 1, control.clone()).unwrap();
        let mut seed = 3;
        let mut total = 0;
        for (i, level) in [
            NoiseSuppression::Off,
            NoiseSuppression::High,
            NoiseSuppression::Off,
            NoiseSuppression::Medium,
        ]
        .iter()
        .cycle()
        .take(40)
        .enumerate()
        {
            control.set_noise_suppression(*level);
            let out = p.process(&noise(480, 0.1, &mut seed));
            assert!(i < 2 || !out.is_empty(), "block {i} produced nothing");
            total += out.len();
        }
        assert!(total >= 480 * 38);
    }
}
