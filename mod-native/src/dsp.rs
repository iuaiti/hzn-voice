//! Pure-Rust RNNoise neural denoiser + AI voice activity detection (`nnnoiseless`)
//! and speech-gated Automatic Gain Control (matching Simple Voice Chat's `MicrophoneProcessor`
//! + `VoiceMicrophoneProcessor` on Linux, Windows, and macOS with zero C dependencies).

use crate::audio_backend::FRAME_SAMPLES;
use nnnoiseless::DenoiseState;

pub const SPEECH_THRESHOLD: f32 = 0.50;

/// Speech-gated Automatic Gain Control: adapts smoothly toward target RMS `0.10`
/// only when RNNoise reports real human speech (`speech >= SPEECH_THRESHOLD`),
/// so background hiss or room noise is never boosted.
struct AutomaticGain {
    gain: f32,
}

impl AutomaticGain {
    fn new() -> Self {
        Self { gain: 1.0 }
    }

    fn update(&mut self, samples: &[f32], speech: f32) {
        if speech < SPEECH_THRESHOLD {
            return;
        }
        let rms = (samples
            .iter()
            .map(|&s| {
                let c = if s.is_finite() {
                    s.clamp(-1.0, 1.0)
                } else {
                    0.0
                };
                c * c
            })
            .sum::<f32>()
            / samples.len().max(1) as f32)
            .sqrt();
        if rms < 0.001 {
            return;
        }
        let desired = (0.10 / rms).clamp(0.25, 6.0);
        let speed = if desired < self.gain { 0.25 } else { 0.03 };
        self.gain = (self.gain + (desired - self.gain) * speed).clamp(0.25, 6.0);
    }

    fn reset(&mut self) {
        self.gain = 1.0;
    }
}

/// Complete Simple-Voice-Chat-equivalent microphone DSP powered by pure-Rust RNNoise (`nnnoiseless`).
pub struct MicrophoneDsp {
    denoiser: Box<DenoiseState<'static>>,
    active: bool,
    agc: AutomaticGain,
    in_half: [f32; DenoiseState::FRAME_SIZE],
    out_half: [f32; DenoiseState::FRAME_SIZE],
}

impl Default for MicrophoneDsp {
    fn default() -> Self {
        Self::new()
    }
}

impl MicrophoneDsp {
    pub fn new() -> Self {
        Self {
            denoiser: DenoiseState::new(),
            active: false,
            agc: AutomaticGain::new(),
            in_half: [0.0; DenoiseState::FRAME_SIZE],
            out_half: [0.0; DenoiseState::FRAME_SIZE],
        }
    }

    /// Processes a 960-sample (20 ms, 48 kHz) frame in place using two 480-sample RNNoise passes.
    ///
    /// - When `enable_rnnoise` is true: applies RNNoise neural denoising + speech-gated AGC
    ///   and returns the RNNoise speech probability in `[0.0, 1.0]`.
    /// - When `enable_rnnoise` is false: leaves audio untouched and resets state.
    pub fn process_in_place(
        &mut self,
        samples: &mut [f32; FRAME_SAMPLES],
        enable_rnnoise: bool,
        allow_agc: bool,
    ) -> Option<f32> {
        if !enable_rnnoise {
            self.active = false;
            self.agc.reset();
            return None;
        }
        if !self.active {
            self.denoiser = DenoiseState::new();
            self.active = true;
        }

        let applied_gain = if allow_agc { self.agc.gain } else { 1.0 };
        let mut speech_sum = 0.0f32;
        let halves = FRAME_SAMPLES / DenoiseState::FRAME_SIZE;

        for chunk in samples.as_chunks_mut::<{ DenoiseState::FRAME_SIZE }>().0 {
            for (dst, &src) in self.in_half.iter_mut().zip(chunk.iter()) {
                let x = if src.is_finite() {
                    (src * applied_gain).clamp(-1.0, 1.0)
                } else {
                    0.0
                };
                *dst = x * 32767.0;
            }
            speech_sum += self
                .denoiser
                .process_frame(&mut self.out_half, &self.in_half);
            for (dst, &src) in chunk.iter_mut().zip(self.out_half.iter()) {
                *dst = (src / 32767.0).clamp(-1.0, 1.0);
            }
        }

        let speech = (speech_sum / halves as f32).clamp(0.0, 1.0);
        if allow_agc {
            self.agc.update(samples, speech);
        }
        Some(speech)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rnnoise_processes_silence_cleanly_with_zero_speech_prob() {
        let mut dsp = MicrophoneDsp::new();
        let mut frame = [0.0f32; FRAME_SAMPLES];
        let speech = dsp.process_in_place(&mut frame, true, true);
        assert_eq!(speech, Some(0.0));
        assert!(frame.iter().all(|&s| s.abs() < 1e-4));
    }

    #[test]
    fn rnnoise_suppresses_broadband_hiss_and_gates_agc() {
        let mut dsp = MicrophoneDsp::new();
        let mut seed = 0x1234_5678_u32;
        let mut next_noise = || {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            (((seed >> 8) as f32 / 8_388_608.0) - 1.0) * 0.08
        };

        let mut frame = [0.0f32; FRAME_SAMPLES];
        let mut raw_rms = 0.0f32;
        let mut out_rms = 0.0f32;
        let mut speech = 1.0f32;
        for _ in 0..25 {
            for s in &mut frame {
                *s = next_noise();
            }
            raw_rms = (frame.iter().map(|s| s * s).sum::<f32>() / FRAME_SAMPLES as f32).sqrt();
            speech = dsp.process_in_place(&mut frame, true, true).unwrap();
            out_rms = (frame.iter().map(|s| s * s).sum::<f32>() / FRAME_SAMPLES as f32).sqrt();
        }
        assert!(
            out_rms < raw_rms * 0.25,
            "RNNoise should crush stationary hiss: raw={raw_rms}, out={out_rms}"
        );
        assert!(
            speech < SPEECH_THRESHOLD,
            "RNNoise should reject stationary hiss as non-speech, got {speech}"
        );
    }
}
