//! Simple-Voice-Chat-compatible microphone DSP pipeline:
//! 1. Noise Suppression + Speech Probability:
//!    - Dynamically loads `librnnoise` (exact `rnnoise4j` C ABI) if installed on the system
//!      or placed in `config/hzn_voice/librnnoise.so` (`rnnoise.dll` on Windows).
//!    - Built-in zero-dependency Pure-Rust 512-point STFT Ephraim-Malah / Wiener spectral
//!      noise suppressor + speech probability estimator as automatic fallback (Linux & Windows).
//! 2. Automatic Gain Control:
//!    - Dynamically loads `libspeexdsp.so.1` on Linux (`speex4j` C ABI, target -5 dBFS,
//!      only increments gain when `speech_prob >= 0.95`, matching `MicrophoneProcessor.java`).

use crate::audio_backend::FRAME_SAMPLES;
use core::f32::consts::PI;

const FFT_SIZE: usize = 512;
const HOP_SIZE: usize = FFT_SIZE / 2; // 256 samples (5.33 ms at 48 kHz, exact 50% Hann COLA)
const NUM_BINS: usize = FFT_SIZE / 2 + 1; // 257 bins (0..=24 kHz, 93.75 Hz/bin)

/// Pure-Rust 512-point STFT Ephraim-Malah decision-directed Wiener spectral noise suppressor.
/// Removes stationary broadband analog mic hiss, fan noise, and 50/60 Hz mains hum
/// independently per frequency bin without broadband volume pumping.
pub struct SpectralDenoiser {
    window: [f32; FFT_SIZE],
    in_fifo: [f32; FFT_SIZE],
    out_overlap: [f32; FFT_SIZE],
    in_queue: Vec<f32>,
    out_queue: Vec<f32>,
    noise_psd: [f32; NUM_BINS],
    prev_post_gain: [f32; NUM_BINS],
    prev_mag2: [f32; NUM_BINS],
    init_hops: u32,
    last_speech_prob: f32,
}

impl Default for SpectralDenoiser {
    fn default() -> Self {
        Self::new()
    }
}

impl SpectralDenoiser {
    pub fn new() -> Self {
        let mut window = [0.0f32; FFT_SIZE];
        for (i, w) in window.iter_mut().enumerate() {
            let s = (PI * i as f32 / FFT_SIZE as f32).sin();
            *w = s * s; // Periodic Hann: w[n] + w[n + 256] == 1.0 identically
        }
        Self {
            window,
            in_fifo: [0.0; FFT_SIZE],
            out_overlap: [0.0; FFT_SIZE],
            in_queue: Vec::with_capacity(FRAME_SAMPLES + FFT_SIZE),
            out_queue: vec![0.0; HOP_SIZE], // 1-hop prime for exact COLA alignment
            noise_psd: [1e-7; NUM_BINS],
            prev_post_gain: [1.0; NUM_BINS],
            prev_mag2: [1e-7; NUM_BINS],
            init_hops: 0,
            last_speech_prob: 0.0,
        }
    }

    /// Processes a 960-sample frame in place and returns an estimated speech probability `[0.0, 1.0]`.
    pub fn process_in_place(&mut self, samples: &mut [f32], apply_denoise: bool) -> f32 {
        self.in_queue.extend_from_slice(samples);

        let mut prob_sum = 0.0f32;
        let mut prob_count = 0u32;

        while self.in_queue.len() >= HOP_SIZE {
            self.in_fifo.copy_within(HOP_SIZE..FFT_SIZE, 0);
            self.in_fifo[HOP_SIZE..FFT_SIZE].copy_from_slice(&self.in_queue[..HOP_SIZE]);
            self.in_queue.drain(..HOP_SIZE);

            let p = self.process_hop(apply_denoise);
            prob_sum += p;
            prob_count += 1;
        }

        let out_len = samples.len();
        if apply_denoise && self.out_queue.len() >= out_len {
            for (dst, src) in samples.iter_mut().zip(self.out_queue.drain(..out_len)) {
                *dst = if src.is_finite() {
                    src.clamp(-1.0, 1.0)
                } else {
                    0.0
                };
            }
        } else if self.out_queue.len() >= out_len {
            self.out_queue.drain(..out_len);
        }

        if prob_count > 0 {
            self.last_speech_prob = (prob_sum / prob_count as f32).clamp(0.0, 1.0);
        }
        self.last_speech_prob
    }

    #[allow(clippy::needless_range_loop)]
    fn process_hop(&mut self, apply_denoise: bool) -> f32 {
        let mut re = [0.0f32; FFT_SIZE];
        let mut im = [0.0f32; FFT_SIZE];
        for i in 0..FFT_SIZE {
            let x = if self.in_fifo[i].is_finite() {
                self.in_fifo[i]
            } else {
                0.0
            };
            re[i] = x * self.window[i];
        }

        fft_radix2(&mut re, &mut im, false);

        // Compute power spectrum on bins 0..=256.
        let mut mag2 = [0.0f32; NUM_BINS];
        for k in 0..NUM_BINS {
            mag2[k] = re[k] * re[k] + im[k] * im[k];
        }

        // Bootstrap noise PSD during the first ~100 ms (20 hops).
        if self.init_hops < 20 {
            let alpha = if self.init_hops == 0 {
                1.0
            } else {
                1.0 / (self.init_hops + 1) as f32
            };
            for k in 0..NUM_BINS {
                self.noise_psd[k] = (1.0 - alpha) * self.noise_psd[k] + alpha * mag2[k].max(1e-10);
            }
            self.init_hops += 1;
        }

        // Estimate frame speech presence from voice band (bin 2..=48 => ~187 Hz..4.5 kHz).
        let mut speech_sig = 0.0f32;
        let mut speech_noise = 0.0f32;
        for k in 2..=48 {
            speech_sig += mag2[k];
            speech_noise += self.noise_psd[k];
        }
        let band_snr = speech_sig / speech_noise.max(1e-10);
        // Map band SNR smoothly to speech probability in [0, 1]:
        // stationary noise has band_snr ~ 1.0 -> prob ~ 0.0; voice > 4.0 -> prob -> 1.0.
        let speech_prob = ((band_snr - 1.8) / 4.5).clamp(0.0, 1.0);

        // Update noise PSD slowly when frame is mostly noise, faster when signal drops below noise.
        for k in 0..NUM_BINS {
            let p = mag2[k].max(1e-10);
            let n = self.noise_psd[k].max(1e-10);
            if p < n {
                // Fast downward tracking so noise estimate never gets stuck high.
                self.noise_psd[k] = 0.85 * n + 0.15 * p;
            } else if speech_prob < 0.35 {
                // Stationary noise upward adaptation.
                self.noise_psd[k] = 0.96 * n + 0.04 * p;
            } else {
                // Very slow drift during speech so voice is never absorbed as noise.
                self.noise_psd[k] = 0.998 * n + 0.002 * p;
            }
        }

        if apply_denoise {
            const ALPHA_DD: f32 = 0.96; // Ephraim-Malah decision-directed smoothing
            const GAIN_FLOOR: f32 = 0.05; // -26 dB noise floor suppression
            let over_sub = 1.6f32;

            for k in 0..NUM_BINS {
                let gain = if k == 0 {
                    // Reject DC offset completely.
                    0.0
                } else if k == 1 {
                    // Attenuate 50/60 Hz mains hum bin (~93.75 Hz center).
                    let n = self.noise_psd[k].max(1e-10);
                    let post = (mag2[k] / (over_sub * n)).max(0.0);
                    let g = (post / (1.0 + post)).clamp(GAIN_FLOOR, 0.7);
                    g * 0.5
                } else {
                    let n = (self.noise_psd[k] * over_sub).max(1e-10);
                    let post_snr = (mag2[k] / n).min(1000.0);
                    let prev_clean = self.prev_post_gain[k] * self.prev_post_gain[k] * self.prev_mag2[k];
                    let xi = ALPHA_DD * (prev_clean / n).min(1000.0)
                        + (1.0 - ALPHA_DD) * (post_snr - 1.0).max(0.0);
                    let wiener = xi / (1.0 + xi);
                    wiener.clamp(GAIN_FLOOR, 1.0)
                };

                self.prev_post_gain[k] = gain;
                self.prev_mag2[k] = mag2[k];

                re[k] *= gain;
                im[k] *= gain;
                if k > 0 && k < FFT_SIZE / 2 {
                    let mirror = FFT_SIZE - k;
                    re[mirror] = re[k];
                    im[mirror] = -im[k];
                }
            }

            fft_radix2(&mut re, &mut im, true);

            // Overlap-add into output FIFO (exact Hann COLA -> unity gain without extra window).
            for i in 0..FFT_SIZE {
                self.out_overlap[i] += re[i];
            }
            self.out_queue.extend_from_slice(&self.out_overlap[..HOP_SIZE]);
            self.out_overlap.copy_within(HOP_SIZE..FFT_SIZE, 0);
            self.out_overlap[HOP_SIZE..FFT_SIZE].fill(0.0);
        } else {
            self.out_queue.extend_from_slice(&self.in_fifo[..HOP_SIZE]);
        }

        speech_prob
    }
}

#[allow(clippy::needless_range_loop)]
fn fft_radix2(re: &mut [f32; FFT_SIZE], im: &mut [f32; FFT_SIZE], inverse: bool) {
    // Bit-reversal permutation.
    let mut j = 0usize;
    for i in 1..FFT_SIZE {
        let mut bit = FFT_SIZE >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j ^= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }

    let sign = if inverse { 1.0f32 } else { -1.0f32 };
    let mut len = 2usize;
    while len <= FFT_SIZE {
        let half = len >> 1;
        let angle = sign * 2.0 * PI / len as f32;
        let wlen_re = angle.cos();
        let wlen_im = angle.sin();
        let mut i = 0usize;
        while i < FFT_SIZE {
            let mut w_re = 1.0f32;
            let mut w_im = 0.0f32;
            for k in 0..half {
                let u_re = re[i + k];
                let u_im = im[i + k];
                let v_re = re[i + k + half] * w_re - im[i + k + half] * w_im;
                let v_im = re[i + k + half] * w_im + im[i + k + half] * w_re;
                re[i + k] = u_re + v_re;
                im[i + k] = u_im + v_im;
                re[i + k + half] = u_re - v_re;
                im[i + k + half] = u_im - v_im;
                let next_re = w_re * wlen_re - w_im * wlen_im;
                w_im = w_re * wlen_im + w_im * wlen_re;
                w_re = next_re;
            }
            i += len;
        }
        len <<= 1;
    }

    if inverse {
        let inv_n = 1.0 / FFT_SIZE as f32;
        for i in 0..FFT_SIZE {
            re[i] *= inv_n;
            im[i] *= inv_n;
        }
    }
}

#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
mod linux_dsp_ffi {
    use core::ffi::{CStr, c_int, c_void};
    use std::ffi::CString;

    const RNNOISE_FRAME_SIZE: usize = 480;

    // Verified SpeexDSP C ABI constants (speex_preprocess.h):
    const SPEEX_PREPROCESS_SET_DENOISE: c_int = 0;
    const SPEEX_PREPROCESS_SET_AGC: c_int = 2;
    const SPEEX_PREPROCESS_SET_AGC_INCREMENT: c_int = 26;
    const SPEEX_PREPROCESS_SET_AGC_DECREMENT: c_int = 28;
    const SPEEX_PREPROCESS_SET_AGC_MAX_GAIN: c_int = 30;
    const SPEEX_PREPROCESS_SET_AGC_TARGET: c_int = 46;
    const SVC_AGC_TARGET: c_int = 18427; // AudioUtils.dbSample(-5.0)

    type RnnoiseCreateFn = unsafe extern "C" fn(model: *mut c_void) -> *mut c_void;
    type RnnoiseDestroyFn = unsafe extern "C" fn(st: *mut c_void);
    type RnnoiseProcessFrameFn =
        unsafe extern "C" fn(st: *mut c_void, out: *mut f32, inp: *const f32) -> f32;

    type SpeexInitFn = unsafe extern "C" fn(frame_size: c_int, sampling_rate: c_int) -> *mut c_void;
    type SpeexDestroyFn = unsafe extern "C" fn(st: *mut c_void);
    type SpeexCtlFn =
        unsafe extern "C" fn(st: *mut c_void, request: c_int, ptr: *mut c_void) -> c_int;
    type SpeexRunFn = unsafe extern "C" fn(st: *mut c_void, x: *mut i16) -> c_int;

    struct DynDspLib {
        handle: *mut c_void,
    }

    impl DynDspLib {
        fn open_paths(candidates: &[CString]) -> Result<Self, String> {
            for c in candidates {
                let h = unsafe { libc::dlopen(c.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
                if !h.is_null() {
                    return Ok(Self { handle: h });
                }
            }
            Err("DSP library not found".to_owned())
        }

        fn symbol<T: Copy>(&self, name: &CStr) -> Result<T, String> {
            let ptr = unsafe { libc::dlsym(self.handle, name.as_ptr()) };
            if ptr.is_null() {
                return Err(format!("Missing symbol {name:?}"));
            }
            if core::mem::size_of::<T>() != core::mem::size_of::<*mut c_void>() {
                return Err("Invalid symbol size".to_owned());
            }
            Ok(unsafe { core::mem::transmute_copy::<*mut c_void, T>(&ptr) })
        }
    }

    impl Drop for DynDspLib {
        fn drop(&mut self) {
            if !self.handle.is_null() {
                unsafe {
                    libc::dlclose(self.handle);
                }
            }
        }
    }

    pub struct RnnoiseFfi {
        _lib: DynDspLib,
        st: *mut c_void,
        process_fn: RnnoiseProcessFrameFn,
        destroy_fn: RnnoiseDestroyFn,
        in_sub: [f32; RNNOISE_FRAME_SIZE],
        out_sub: [f32; RNNOISE_FRAME_SIZE],
    }

    unsafe impl Send for RnnoiseFfi {}

    impl RnnoiseFfi {
        pub fn try_open() -> Option<Self> {
            let mut paths: Vec<CString> = Vec::new();
            for name in [
                "librnnoise.so.0",
                "librnnoise.so",
                "config/hzn_voice/librnnoise.so",
            ] {
                if let Ok(c) = CString::new(name) {
                    paths.push(c);
                }
            }
            if let Ok(home) = std::env::var("HOME") {
                for rel in [
                    ".local/share/horizon/config/hzn_voice/librnnoise.so",
                    ".local/lib/librnnoise.so",
                ] {
                    if let Ok(c) = CString::new(format!("{home}/{rel}")) {
                        paths.push(c);
                    }
                }
            }
            let lib = DynDspLib::open_paths(&paths).ok()?;
            let create_fn: RnnoiseCreateFn = lib.symbol(c"rnnoise_create").ok()?;
            let process_fn: RnnoiseProcessFrameFn = lib.symbol(c"rnnoise_process_frame").ok()?;
            let destroy_fn: RnnoiseDestroyFn = lib.symbol(c"rnnoise_destroy").ok()?;
            let st = unsafe { create_fn(core::ptr::null_mut()) };
            if st.is_null() {
                return None;
            }
            Some(Self {
                _lib: lib,
                st,
                process_fn,
                destroy_fn,
                in_sub: [0.0; RNNOISE_FRAME_SIZE],
                out_sub: [0.0; RNNOISE_FRAME_SIZE],
            })
        }

        /// Runs RNNoise on two 480-sample (10 ms) subframes, returning average speech probability.
        pub fn process_960(&mut self, samples: &mut [f32], apply_denoise: bool) -> f32 {
            let mut prob_sum = 0.0f32;
            let mut count = 0u32;
            for chunk in samples.chunks_exact_mut(RNNOISE_FRAME_SIZE) {
                for (dst, &src) in self.in_sub.iter_mut().zip(chunk.iter()) {
                    *dst = (if src.is_finite() { src } else { 0.0 }) * 32768.0;
                }
                let p = unsafe {
                    (self.process_fn)(self.st, self.out_sub.as_mut_ptr(), self.in_sub.as_ptr())
                };
                prob_sum += p.clamp(0.0, 1.0);
                count += 1;
                if apply_denoise {
                    for (dst, &src) in chunk.iter_mut().zip(self.out_sub.iter()) {
                        *dst = (src / 32768.0).clamp(-1.0, 1.0);
                    }
                }
            }
            if count > 0 {
                prob_sum / count as f32
            } else {
                0.0
            }
        }
    }

    impl Drop for RnnoiseFfi {
        fn drop(&mut self) {
            if !self.st.is_null() {
                unsafe {
                    (self.destroy_fn)(self.st);
                }
                self.st = core::ptr::null_mut();
            }
        }
    }

    pub struct SpeexAgcFfi {
        _lib: DynDspLib,
        st: *mut c_void,
        ctl_fn: SpeexCtlFn,
        run_fn: SpeexRunFn,
        destroy_fn: SpeexDestroyFn,
        pcm_i16: Vec<i16>,
    }

    unsafe impl Send for SpeexAgcFfi {}

    impl SpeexAgcFfi {
        pub fn try_open(frame_size: usize) -> Option<Self> {
            let paths: Vec<CString> = ["libspeexdsp.so.1", "libspeexdsp.so"]
                .iter()
                .filter_map(|s| CString::new(*s).ok())
                .collect();
            let lib = DynDspLib::open_paths(&paths).ok()?;
            let init_fn: SpeexInitFn = lib.symbol(c"speex_preprocess_state_init").ok()?;
            let ctl_fn: SpeexCtlFn = lib.symbol(c"speex_preprocess_ctl").ok()?;
            let run_fn: SpeexRunFn = lib.symbol(c"speex_preprocess_run").ok()?;
            let destroy_fn: SpeexDestroyFn = lib.symbol(c"speex_preprocess_state_destroy").ok()?;

            let st = unsafe { init_fn(frame_size as c_int, 48_000) };
            if st.is_null() {
                return None;
            }
            unsafe {
                let mut off: c_int = 0;
                let mut on: c_int = 1;
                let mut target: c_int = SVC_AGC_TARGET;
                let mut dec: c_int = -40;
                let mut max_gain: c_int = 30;
                let _ = ctl_fn(
                    st,
                    SPEEX_PREPROCESS_SET_DENOISE,
                    (&raw mut off).cast::<c_void>(),
                );
                let _ = ctl_fn(st, SPEEX_PREPROCESS_SET_AGC, (&raw mut on).cast::<c_void>());
                let _ = ctl_fn(
                    st,
                    SPEEX_PREPROCESS_SET_AGC_TARGET,
                    (&raw mut target).cast::<c_void>(),
                );
                let _ = ctl_fn(
                    st,
                    SPEEX_PREPROCESS_SET_AGC_DECREMENT,
                    (&raw mut dec).cast::<c_void>(),
                );
                let _ = ctl_fn(
                    st,
                    SPEEX_PREPROCESS_SET_AGC_MAX_GAIN,
                    (&raw mut max_gain).cast::<c_void>(),
                );
            }

            Some(Self {
                _lib: lib,
                st,
                ctl_fn,
                run_fn,
                destroy_fn,
                pcm_i16: vec![0i16; frame_size],
            })
        }

        pub fn process(&mut self, samples: &mut [f32], allow_increment: bool) {
            if samples.len() != self.pcm_i16.len() {
                return;
            }
            let mut inc: c_int = if allow_increment { 12 } else { 0 };
            unsafe {
                let _ = (self.ctl_fn)(
                    self.st,
                    SPEEX_PREPROCESS_SET_AGC_INCREMENT,
                    (&raw mut inc).cast::<c_void>(),
                );
            }
            for (dst, &s) in self.pcm_i16.iter_mut().zip(samples.iter()) {
                let c = if s.is_finite() {
                    s.clamp(-1.0, 1.0)
                } else {
                    0.0
                };
                *dst = (c * 32767.0).round() as i16;
            }
            unsafe {
                let _ = (self.run_fn)(self.st, self.pcm_i16.as_mut_ptr());
            }
            for (dst, &s) in samples.iter_mut().zip(self.pcm_i16.iter()) {
                *dst = f32::from(s) / 32768.0;
            }
        }
    }

    impl Drop for SpeexAgcFfi {
        fn drop(&mut self) {
            if !self.st.is_null() {
                unsafe {
                    (self.destroy_fn)(self.st);
                }
                self.st = core::ptr::null_mut();
            }
        }
    }
}

enum DenoiserBackend {
    #[cfg(target_os = "linux")]
    Rnnoise(Box<linux_dsp_ffi::RnnoiseFfi>),
    Spectral(Box<SpectralDenoiser>),
}

/// Complete Simple-Voice-Chat-style microphone DSP: Denoiser + Speech Probability + Speex AGC.
pub struct MicrophoneDsp {
    denoiser: DenoiserBackend,
    #[cfg(target_os = "linux")]
    speex_agc: Option<linux_dsp_ffi::SpeexAgcFfi>,
}

impl Default for MicrophoneDsp {
    fn default() -> Self {
        Self::new()
    }
}

impl MicrophoneDsp {
    pub fn new() -> Self {
        #[cfg(target_os = "linux")]
        let denoiser = if let Some(rn) = linux_dsp_ffi::RnnoiseFfi::try_open() {
            DenoiserBackend::Rnnoise(Box::new(rn))
        } else {
            DenoiserBackend::Spectral(Box::new(SpectralDenoiser::new()))
        };
        #[cfg(not(target_os = "linux"))]
        let denoiser = DenoiserBackend::Spectral(Box::new(SpectralDenoiser::new()));

        Self {
            denoiser,
            #[cfg(target_os = "linux")]
            speex_agc: linux_dsp_ffi::SpeexAgcFfi::try_open(FRAME_SAMPLES),
        }
    }

    pub fn is_rnnoise(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            matches!(self.denoiser, DenoiserBackend::Rnnoise(_))
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }

    pub fn has_agc(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            self.speex_agc.is_some()
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }

    /// Runs noise suppression (if `apply_denoise`) and returns estimated speech probability `[0, 1]`.
    pub fn denoise(&mut self, samples: &mut [f32], apply_denoise: bool) -> f32 {
        match &mut self.denoiser {
            #[cfg(target_os = "linux")]
            DenoiserBackend::Rnnoise(rn) => rn.process_960(samples, apply_denoise),
            DenoiserBackend::Spectral(sp) => sp.process_in_place(samples, apply_denoise),
        }
    }

    /// Applies SpeexDSP AGC when available (matching `MicrophoneProcessor.java`:
    /// only increments gain when `speech_prob >= 0.95 && should_adjust_gain`).
    pub fn apply_agc(
        &mut self,
        samples: &mut [f32],
        speech_prob: f32,
        should_adjust_gain: bool,
    ) -> bool {
        #[cfg(target_os = "linux")]
        if let Some(agc) = self.speex_agc.as_mut() {
            agc.process(samples, speech_prob >= 0.95 && should_adjust_gain);
            return true;
        }
        let _ = (samples, speech_prob, should_adjust_gain);
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spectral_denoiser_suppresses_stationary_hiss_and_preserves_voice() {
        let mut dn = SpectralDenoiser::new();

        // Simple deterministic pseudo-random generator for broadband analog hiss.
        let mut seed = 0x1234_5678_u32;
        let mut next_noise = || {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let f = ((seed >> 8) as f32 / 8_388_608.0) - 1.0;
            f * 0.08 // ~ -22 dB broadband hiss
        };

        // Feed 15 frames (300 ms) of stationary hiss so noise PSD adapts.
        let mut frame = [0.0f32; FRAME_SAMPLES];
        let mut raw_rms = 0.0f32;
        let mut out_rms = 0.0f32;
        let mut noise_prob = 0.0f32;
        for _ in 0..15 {
            for s in &mut frame {
                *s = next_noise();
            }
            raw_rms = (frame.iter().map(|s| s * s).sum::<f32>() / FRAME_SAMPLES as f32).sqrt();
            noise_prob = dn.process_in_place(&mut frame, true);
            out_rms = (frame.iter().map(|s| s * s).sum::<f32>() / FRAME_SAMPLES as f32).sqrt();
        }
        assert!(
            out_rms < raw_rms * 0.30,
            "expected >=10 dB hiss suppression: raw={raw_rms}, out={out_rms}"
        );
        assert!(
            noise_prob < 0.35,
            "stationary hiss should have low speech_prob, got {noise_prob}"
        );

        // Now feed 6 frames of 440 Hz + 880 Hz voice + the same hiss.
        let mut phase = 0usize;
        let mut voice_prob = 0.0f32;
        let mut voice_rms = 0.0f32;
        for _ in 0..6 {
            for s in &mut frame {
                let t = phase as f32 / 48_000.0;
                *s = 0.30 * (2.0 * PI * 440.0 * t).sin()
                    + 0.15 * (2.0 * PI * 880.0 * t).sin()
                    + next_noise();
                phase += 1;
            }
            voice_prob = dn.process_in_place(&mut frame, true);
            voice_rms = (frame.iter().map(|s| s * s).sum::<f32>() / FRAME_SAMPLES as f32).sqrt();
        }
        assert!(
            voice_prob > 0.65,
            "voice should have high speech_prob, got {voice_prob}"
        );
        assert!(
            voice_rms > 0.15,
            "voice energy should be preserved cleanly, got {voice_rms}"
        );
    }
}
