//! Opus encoder/decoder wrapper matching Simple Voice Chat's `OpusManager`:
//! - On Linux, dynamically loads system `libopus.so.0` (official reference C libopus)
//!   with in-band FEC enabled (`packet_loss_perc = 5`), default `OPUS_AUTO` bitrate,
//!   and `OPUS_RESET_STATE` on silence/stop boundaries.
//! - Falls back seamlessly to pure-Rust `rusty-opus` on Windows or when `libopus.so.0`
//!   is unavailable.

use crate::svc_packets::SvcCodecMode;
use rusty_opus::{Application, OpusDecoder as RustyDecoder, OpusEncoder as RustyEncoder};

fn codec_to_rusty_app(mode: SvcCodecMode) -> Application {
    match mode {
        SvcCodecMode::Voip => Application::Voip,
        SvcCodecMode::Audio => Application::Audio,
        SvcCodecMode::RestrictedLowDelay => Application::RestrictedLowDelay,
    }
}

fn new_rusty_encoder(mode: SvcCodecMode) -> Result<RustyEncoder, String> {
    let mut enc =
        RustyEncoder::new(48_000, 1, codec_to_rusty_app(mode)).map_err(|e| format!("{e}"))?;
    enc.use_inband_fec = true;
    enc.packet_loss_perc = 5;
    Ok(enc)
}

#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
mod libopus_ffi {
    use crate::svc_packets::SvcCodecMode;
    use core::ffi::{CStr, c_int, c_void};

    const OPUS_APPLICATION_VOIP: c_int = 2048;
    const OPUS_APPLICATION_AUDIO: c_int = 2049;
    const OPUS_APPLICATION_RESTRICTED_LOWDELAY: c_int = 2051;
    const OPUS_SET_INBAND_FEC_REQUEST: c_int = 4012;
    const OPUS_SET_PACKET_LOSS_PERC_REQUEST: c_int = 4014;
    const OPUS_RESET_STATE: c_int = 4028;

    type OpusEncoderCreateFn = unsafe extern "C" fn(
        fs: i32,
        channels: c_int,
        application: c_int,
        error: *mut c_int,
    ) -> *mut c_void;
    type OpusEncoderDestroyFn = unsafe extern "C" fn(st: *mut c_void);
    type OpusEncodeFloatFn = unsafe extern "C" fn(
        st: *mut c_void,
        pcm: *const f32,
        frame_size: c_int,
        data: *mut u8,
        max_data_bytes: i32,
    ) -> i32;
    type OpusEncoderCtlFn = unsafe extern "C" fn(st: *mut c_void, request: c_int, ...) -> c_int;

    type OpusDecoderCreateFn =
        unsafe extern "C" fn(fs: i32, channels: c_int, error: *mut c_int) -> *mut c_void;
    type OpusDecoderDestroyFn = unsafe extern "C" fn(st: *mut c_void);
    type OpusDecodeFloatFn = unsafe extern "C" fn(
        st: *mut c_void,
        data: *const u8,
        len: i32,
        pcm: *mut f32,
        frame_size: c_int,
        decode_fec: c_int,
    ) -> c_int;
    type OpusDecoderCtlFn = unsafe extern "C" fn(st: *mut c_void, request: c_int, ...) -> c_int;

    struct DynOpus {
        handle: *mut c_void,
    }

    impl DynOpus {
        fn open() -> Result<Self, String> {
            for name in [c"libopus.so.0", c"libopus.so"] {
                let handle =
                    unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
                if !handle.is_null() {
                    return Ok(Self { handle });
                }
            }
            Err("libopus.so.0 not found".to_owned())
        }

        fn symbol<T: Copy>(&self, name: &CStr) -> Result<T, String> {
            let ptr = unsafe { libc::dlsym(self.handle, name.as_ptr()) };
            if ptr.is_null() {
                return Err(format!("Missing libopus symbol {name:?}"));
            }
            if core::mem::size_of::<T>() != core::mem::size_of::<*mut c_void>() {
                return Err("Invalid symbol size".to_owned());
            }
            Ok(unsafe { core::mem::transmute_copy::<*mut c_void, T>(&ptr) })
        }
    }

    impl Drop for DynOpus {
        fn drop(&mut self) {
            if !self.handle.is_null() {
                unsafe {
                    libc::dlclose(self.handle);
                }
            }
        }
    }

    pub struct LibOpusEncoder {
        _lib: DynOpus,
        st: *mut c_void,
        encode_fn: OpusEncodeFloatFn,
        ctl_fn: OpusEncoderCtlFn,
        destroy_fn: OpusEncoderDestroyFn,
    }

    unsafe impl Send for LibOpusEncoder {}

    impl LibOpusEncoder {
        pub fn new(mode: SvcCodecMode) -> Result<Self, String> {
            let lib = DynOpus::open()?;
            let create_fn: OpusEncoderCreateFn = lib.symbol(c"opus_encoder_create")?;
            let encode_fn: OpusEncodeFloatFn = lib.symbol(c"opus_encode_float")?;
            let ctl_fn: OpusEncoderCtlFn = lib.symbol(c"opus_encoder_ctl")?;
            let destroy_fn: OpusEncoderDestroyFn = lib.symbol(c"opus_encoder_destroy")?;

            let app = match mode {
                SvcCodecMode::Voip => OPUS_APPLICATION_VOIP,
                SvcCodecMode::Audio => OPUS_APPLICATION_AUDIO,
                SvcCodecMode::RestrictedLowDelay => OPUS_APPLICATION_RESTRICTED_LOWDELAY,
            };
            let mut err: c_int = 0;
            let st = unsafe { create_fn(48_000, 1, app, &mut err) };
            if st.is_null() || err != 0 {
                return Err(format!("opus_encoder_create failed ({err})"));
            }
            unsafe {
                let _ = ctl_fn(st, OPUS_SET_INBAND_FEC_REQUEST, 1 as c_int);
                let _ = ctl_fn(st, OPUS_SET_PACKET_LOSS_PERC_REQUEST, 5 as c_int);
            }
            Ok(Self {
                _lib: lib,
                st,
                encode_fn,
                ctl_fn,
                destroy_fn,
            })
        }

        pub fn encode(
            &mut self,
            pcm: &[f32],
            frame_size: usize,
            out: &mut [u8],
        ) -> Result<usize, String> {
            if pcm.len() < frame_size {
                return Err("PCM buffer too small".to_owned());
            }
            let n = unsafe {
                (self.encode_fn)(
                    self.st,
                    pcm.as_ptr(),
                    frame_size as c_int,
                    out.as_mut_ptr(),
                    out.len() as i32,
                )
            };
            if n < 0 {
                return Err(format!("opus_encode_float failed ({n})"));
            }
            Ok(n as usize)
        }

        pub fn reset_state(&mut self) {
            unsafe {
                let _ = (self.ctl_fn)(self.st, OPUS_RESET_STATE);
            }
        }
    }

    impl Drop for LibOpusEncoder {
        fn drop(&mut self) {
            if !self.st.is_null() {
                unsafe {
                    (self.destroy_fn)(self.st);
                }
                self.st = core::ptr::null_mut();
            }
        }
    }

    pub struct LibOpusDecoder {
        _lib: DynOpus,
        st: *mut c_void,
        decode_fn: OpusDecodeFloatFn,
        ctl_fn: OpusDecoderCtlFn,
        destroy_fn: OpusDecoderDestroyFn,
    }

    unsafe impl Send for LibOpusDecoder {}

    impl LibOpusDecoder {
        pub fn new() -> Result<Self, String> {
            let lib = DynOpus::open()?;
            let create_fn: OpusDecoderCreateFn = lib.symbol(c"opus_decoder_create")?;
            let decode_fn: OpusDecodeFloatFn = lib.symbol(c"opus_decode_float")?;
            let ctl_fn: OpusDecoderCtlFn = lib.symbol(c"opus_decoder_ctl")?;
            let destroy_fn: OpusDecoderDestroyFn = lib.symbol(c"opus_decoder_destroy")?;

            let mut err: c_int = 0;
            let st = unsafe { create_fn(48_000, 1, &mut err) };
            if st.is_null() || err != 0 {
                return Err(format!("opus_decoder_create failed ({err})"));
            }
            Ok(Self {
                _lib: lib,
                st,
                decode_fn,
                ctl_fn,
                destroy_fn,
            })
        }

        pub fn decode(
            &mut self,
            pkt: &[u8],
            frame_size: usize,
            out: &mut [f32],
            fec: bool,
        ) -> Result<usize, String> {
            if out.len() < frame_size {
                return Err("Output buffer too small".to_owned());
            }
            let (ptr, len, decode_fec) = if pkt.is_empty() {
                (core::ptr::null(), 0i32, 0 as c_int)
            } else {
                (pkt.as_ptr(), pkt.len() as i32, c_int::from(fec))
            };
            let n = unsafe {
                (self.decode_fn)(
                    self.st,
                    ptr,
                    len,
                    out.as_mut_ptr(),
                    frame_size as c_int,
                    decode_fec,
                )
            };
            if n < 0 {
                return Err(format!("opus_decode_float failed ({n})"));
            }
            Ok(n as usize)
        }

        pub fn reset_state(&mut self) {
            unsafe {
                let _ = (self.ctl_fn)(self.st, OPUS_RESET_STATE);
            }
        }
    }

    impl Drop for LibOpusDecoder {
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

enum EncoderInner {
    #[cfg(target_os = "linux")]
    LibOpus(libopus_ffi::LibOpusEncoder),
    Rusty(Box<RustyEncoder>),
}

pub struct VoiceOpusEncoder {
    inner: EncoderInner,
    mode: SvcCodecMode,
}

impl VoiceOpusEncoder {
    pub fn new(mode: SvcCodecMode) -> Result<Self, String> {
        #[cfg(target_os = "linux")]
        if let Ok(enc) = libopus_ffi::LibOpusEncoder::new(mode) {
            return Ok(Self {
                inner: EncoderInner::LibOpus(enc),
                mode,
            });
        }
        let enc = new_rusty_encoder(mode)?;
        Ok(Self {
            inner: EncoderInner::Rusty(Box::new(enc)),
            mode,
        })
    }

    pub fn backend_name(&self) -> &'static str {
        match &self.inner {
            #[cfg(target_os = "linux")]
            EncoderInner::LibOpus(_) => "libopus",
            EncoderInner::Rusty(_) => "rusty-opus",
        }
    }

    pub fn encode(
        &mut self,
        pcm: &[f32],
        frame_size: usize,
        out: &mut [u8],
    ) -> Result<usize, String> {
        match &mut self.inner {
            #[cfg(target_os = "linux")]
            EncoderInner::LibOpus(enc) => enc.encode(pcm, frame_size, out),
            EncoderInner::Rusty(enc) => enc
                .encode(pcm, frame_size, out)
                .map_err(|e| format!("{e}")),
        }
    }

    pub fn reset_state(&mut self) {
        match &mut self.inner {
            #[cfg(target_os = "linux")]
            EncoderInner::LibOpus(enc) => enc.reset_state(),
            EncoderInner::Rusty(enc) => {
                if let Ok(fresh) = new_rusty_encoder(self.mode) {
                    **enc = fresh;
                }
            }
        }
    }
}

enum DecoderInner {
    #[cfg(target_os = "linux")]
    LibOpus(libopus_ffi::LibOpusDecoder),
    Rusty(Box<RustyDecoder>),
}

pub struct VoiceOpusDecoder {
    inner: DecoderInner,
}

impl VoiceOpusDecoder {
    pub fn new() -> Result<Self, String> {
        #[cfg(target_os = "linux")]
        if let Ok(dec) = libopus_ffi::LibOpusDecoder::new() {
            return Ok(Self {
                inner: DecoderInner::LibOpus(dec),
            });
        }
        let dec = RustyDecoder::new(48_000, 1).map_err(|e| format!("{e}"))?;
        Ok(Self {
            inner: DecoderInner::Rusty(Box::new(dec)),
        })
    }

    pub fn decode(
        &mut self,
        pkt: &[u8],
        frame_size: usize,
        out: &mut [f32],
    ) -> Result<usize, String> {
        match &mut self.inner {
            #[cfg(target_os = "linux")]
            DecoderInner::LibOpus(dec) => dec.decode(pkt, frame_size, out, false),
            DecoderInner::Rusty(dec) => dec
                .decode(pkt, frame_size, out)
                .map_err(|e| format!("{e}")),
        }
    }

    pub fn decode_fec(
        &mut self,
        pkt: &[u8],
        frame_size: usize,
        out: &mut [f32],
    ) -> Result<usize, String> {
        match &mut self.inner {
            #[cfg(target_os = "linux")]
            DecoderInner::LibOpus(dec) => dec.decode(pkt, frame_size, out, true),
            DecoderInner::Rusty(dec) => dec
                .decode_fec(pkt, frame_size, out)
                .map_err(|e| format!("{e}")),
        }
    }

    pub fn reset_state(&mut self) {
        match &mut self.inner {
            #[cfg(target_os = "linux")]
            DecoderInner::LibOpus(dec) => dec.reset_state(),
            DecoderInner::Rusty(dec) => {
                if let Ok(fresh) = RustyDecoder::new(48_000, 1) {
                    **dec = fresh;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio_backend::FRAME_SAMPLES;

    #[test]
    fn voice_opus_round_trip_fec_and_reset() {
        let mut enc = VoiceOpusEncoder::new(SvcCodecMode::Voip).unwrap();
        let mut dec = VoiceOpusDecoder::new().unwrap();

        let mut input = [0.0f32; FRAME_SAMPLES];
        for (i, sample) in input.iter_mut().enumerate() {
            *sample =
                0.25 * (2.0 * core::f32::consts::PI * 440.0 * (i as f32) / 48_000.0).sin();
        }
        let mut pkt = [0u8; 1275];
        let len = enc.encode(&input, FRAME_SAMPLES, &mut pkt).unwrap();
        assert!(len > 2 && len <= 1275);

        let mut out = [0.0f32; FRAME_SAMPLES];
        assert_eq!(dec.decode(&pkt[..len], FRAME_SAMPLES, &mut out).unwrap(), FRAME_SAMPLES);
        let energy: f32 = out.iter().map(|s| s * s).sum();
        assert!(energy > 1.0, "expected decoded tone energy, got {energy}");

        assert_eq!(dec.decode_fec(&pkt[..len], FRAME_SAMPLES, &mut out).unwrap(), FRAME_SAMPLES);
        assert_eq!(dec.decode(&[], FRAME_SAMPLES, &mut out).unwrap(), FRAME_SAMPLES);

        enc.reset_state();
        dec.reset_state();
        let len2 = enc.encode(&input, FRAME_SAMPLES, &mut pkt).unwrap();
        assert_eq!(dec.decode(&pkt[..len2], FRAME_SAMPLES, &mut out).unwrap(), FRAME_SAMPLES);
    }
}
