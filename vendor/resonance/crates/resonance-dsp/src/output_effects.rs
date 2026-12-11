use crate::true_peak::{PHASES, TAPS};
use std::collections::VecDeque;
fn frames(sample_rate: f64, milliseconds: f64) -> usize {
    (sample_rate * milliseconds / 1000.0).ceil().max(1.0) as usize
}

// #######################################################
// limit linked output peaks with a short lookahead
// #######################################################

/// Use a small margin below the displayed −1 dBTP ceiling for gain changes
/// within the interpolation window.
const TARGET_PEAK: f64 = 0.881_048_873;
const LOOKAHEAD_MS: f64 = 2.0;
const ATTACK_MS: f64 = 0.5;
const RELEASE_MS: f64 = 75.0;
const TRANSITION_MS: f64 = 5.0;

#[derive(Clone, Debug)]
pub struct Limiter {
    enabled: bool,
    delay: Vec<f64>,
    detected: VecDeque<(u64, f64)>,
    gains: Vec<f64>,
    gain_sum: f64,
    gain: f64,
    history: Vec<[f32; TAPS * 2]>,
    sample: u64,
    delay_frames: usize,
    release: f64,
    mix: f64,
    mix_step: f64,
    pub reduction_db: f32,
}

impl Limiter {
    pub fn new(channels: usize, rate: f64) -> Self {
        let delay_frames = frames(rate, LOOKAHEAD_MS).max(TAPS * 2);
        let attack = frames(rate, ATTACK_MS).min(delay_frames - TAPS);
        Self {
            enabled: false, delay: vec![0.0; channels * delay_frames],
            detected: VecDeque::with_capacity(delay_frames + TAPS + 1),
            gains: vec![1.0; attack], gain_sum: attack as f64, gain: 1.0,
            history: vec![[0.0; TAPS * 2]; channels], sample: 0, delay_frames,
            release: 1.0 - (-1000.0 / (rate * RELEASE_MS)).exp(),
            mix: 0.0, mix_step: 1.0 / frames(rate, TRANSITION_MS) as f64, reduction_db: 0.0,
        }
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    pub fn reset(&mut self) {
        self.delay.fill(0.0);
        self.history.fill([0.0; TAPS * 2]);
        self.detected.clear();
        self.gains.fill(1.0);
        self.gain_sum = self.gains.len() as f64;
        self.gain = 1.0;
        self.sample = 0;
        self.mix = 0.0;
        self.reduction_db = 0.0;
    }

    pub fn process(&mut self, samples: &mut [f64], channels: usize) {
        self.reduction_db = 0.0;
        if !self.enabled && self.mix == 0.0 {
            if self.sample != 0 {
                self.reset();
            }
            return;
        }
        let mut lowest_gain = 1.0_f64;
        for frame in samples.chunks_exact_mut(channels) {
            let cursor = self.sample as usize % TAPS;
            let mut peak = 0.0_f64;
            for (history, &sample) in self.history.iter_mut().zip(frame.iter()) {
                peak = peak.max(sample.abs());
                history[cursor] = sample as f32;
                history[cursor + TAPS] = sample as f32;
                let window = &history[cursor + 1..cursor + TAPS + 1];
                for phase in &PHASES {
                    let interpolated: f32 = window.iter().zip(phase).map(|(&x, &c)| x * c).sum();
                    peak = peak.max(f64::from(interpolated.abs()) / 8192.0);
                }
            }
            // Keep the detected peak active until the delayed samples that
            // contributed to it have passed through the interpolation window.
            let oldest = self.sample.saturating_sub((self.delay_frames + TAPS) as u64);
            while self.detected.front().is_some_and(|&(index, _)| index < oldest) {
                self.detected.pop_front();
            }
            while self.detected.back().is_some_and(|&(_, value)| value <= peak) {
                self.detected.pop_back();
            }
            self.detected.push_back((self.sample, peak));
            let required = (TARGET_PEAK / self.detected[0].1).min(1.0);
            self.gain = (self.gain + (1.0 - self.gain) * self.release).min(required);

            // Average a short window of gains to soften the attack. The delay
            // gives this window time to settle before a detected peak arrives.
            let gain_slot = self.sample as usize % self.gains.len();
            self.gain_sum += self.gain - self.gains[gain_slot];
            self.gains[gain_slot] = self.gain;
            let gain = (self.gain_sum / self.gains.len() as f64).clamp(f64::MIN_POSITIVE, 1.0);
            let base = (self.sample as usize % self.delay_frames) * channels;
            if self.sample >= self.delay_frames as u64 {
                let target_mix = f64::from(u8::from(self.enabled));
                self.mix += (target_mix - self.mix).clamp(-self.mix_step, self.mix_step);
            }
            // Crossfade between the direct and delayed paths on live toggles.
            let direct_gain = if self.enabled { (TARGET_PEAK / peak).min(1.0) } else { 1.0 };
            for (sample, delay) in frame.iter_mut().zip(&mut self.delay[base..base + channels]) {
                let delayed = std::mem::replace(delay, *sample);
                *sample = (1.0 - self.mix) * *sample * direct_gain + self.mix * delayed * gain;
            }
            lowest_gain = lowest_gain.min((1.0 - self.mix) * direct_gain + self.mix * gain);
            self.sample += 1;
        }
        self.reduction_db = (-20.0 * lowest_gain.log10()) as f32;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::true_peak::Meter;

    #[test]
    fn limiter_catches_intersample_peaks_and_preserves_stereo_balance() {
        for rate in [48_000.0, 192_000.0] {
            let mut limiter = Limiter::new(2, rate);
            limiter.set_enabled(true);
            limiter.process(&mut vec![0.0; frames(rate, 10.0) * 2], 2);
            let mut audio = Vec::new();
            for index in 0..frames(rate, 12.0) {
                let sample = if index % 4 < 2 { 0.8 } else { -0.8 };
                audio.extend([sample, sample * 0.25]);
            }
            for slice in audio.chunks_mut(94) {
                limiter.process(slice, 2);
            }
            assert!(limiter.reduction_db > 1.5);
            let mut meter = Meter::default();
            for frame in audio.chunks_exact(2) {
                assert!((frame[0] * 0.25 - frame[1]).abs() < 1e-12);
                meter.push([frame[0] as f32, frame[1] as f32]);
            }
            let [left, _] = meter.take_peaks().unwrap();
            assert!(left <= 10.0_f32.powf(-1.0 / 20.0), "{rate} Hz: {left}");
        }
    }

    #[test]
    fn limiter_is_transparent_below_the_ceiling_and_returns_to_dry() {
        let rate = 48_000.0;
        let mut limiter = Limiter::new(2, rate);
        let mut steady = vec![0.3; frames(rate, 20.0) * 2];
        limiter.set_enabled(true);
        limiter.process(&mut steady, 2);
        assert!(steady.iter().all(|sample| (sample - 0.3).abs() < 1e-10));
        assert_eq!(limiter.reduction_db, 0.0);
        limiter.set_enabled(false);
        limiter.process(&mut steady, 2);
        let mut dry = [1.3, -0.3, -0.1, 0.2];
        let before = dry;
        limiter.process(&mut dry, 2);
        assert_eq!(dry, before);
    }
}
