//! Cross-platform native microphone capture and stereo playback backends
//! with runtime dynamic loading (PulseAudio Simple / ALSA on Linux, WinMM on Windows)
//! so Horizon requires no extra C build-time link libraries or SDK `native_links` overrides.

pub const SAMPLE_RATE: u32 = 48_000;
pub const FRAME_SAMPLES: usize = 960; // 20 ms at 48 kHz

pub trait AudioCaptureStream: Send {
    fn read_frame(&mut self, out: &mut [f32; FRAME_SAMPLES]) -> Result<(), String>;
}

pub trait AudioPlaybackStream: Send {
    fn write_frame(&mut self, stereo: &[f32; FRAME_SAMPLES * 2]) -> Result<(), String>;
}

/// Push-driven per-channel speaker engine (matching Simple Voice Chat's OpenAL
/// `SoundManager` + `ALSpeakerBase`): each speaker owns a 32-buffer ring and
/// pre-fills 5 silence frames (100 ms) on start so playback never races a 20 ms
/// polling loop or stutters on PipeWire quantum boundaries.
pub trait PushSpeakerEngine: Send {
    fn play_frame(
        &mut self,
        channel_id: u128,
        stereo: &[f32; FRAME_SAMPLES * 2],
    ) -> Result<(), String>;
    fn close_channel(&mut self, channel_id: u128);
    fn cleanup_idle(&mut self);
    fn clear_all(&mut self);
}

#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
mod linux_imp {
    use super::{
        AudioCaptureStream, AudioPlaybackStream, FRAME_SAMPLES, PushSpeakerEngine, SAMPLE_RATE,
    };
    use core::ffi::{CStr, c_char, c_int, c_long, c_uint, c_ulong, c_void};
    use std::collections::HashMap;
    use std::time::{Duration, Instant};

    const AL_FALSE: c_int = 0;
    const AL_TRUE: c_int = 1;
    const AL_FORMAT_MONO16: c_int = 0x1101;
    const AL_FORMAT_STEREO16: c_int = 0x1103;
    const AL_FORMAT_MONO_FLOAT32: c_int = 0x10010;
    const AL_SOURCE_RELATIVE: c_int = 0x0202;
    const AL_LOOPING: c_int = 0x1007;
    const AL_GAIN: c_int = 0x100A;
    const AL_SOURCE_STATE: c_int = 0x1010;
    const AL_INITIAL: c_int = 0x1011;
    const AL_PLAYING: c_int = 0x1012;
    const AL_STOPPED: c_int = 0x1014;
    const AL_BUFFERS_QUEUED: c_int = 0x1015;
    const AL_BUFFERS_PROCESSED: c_int = 0x1016;
    const AL_SAMPLE_OFFSET: c_int = 0x1025;
    const ALC_CAPTURE_SAMPLES: c_int = 0x0312;

    const AL_RING_BUFFERS: usize = 32;
    const AL_OUTPUT_BUFFER_SIZE: usize = 5; // 100 ms pre-fill, matching SVC outputBufferSize
    const AL_SPEAKER_IDLE_TTL: Duration = Duration::from_secs(15);

    const PA_STREAM_PLAYBACK: c_int = 1;
    const PA_STREAM_RECORD: c_int = 2;
    const PA_SAMPLE_FLOAT32LE: c_int = 5;

    const SND_PCM_STREAM_PLAYBACK: c_int = 0;
    const SND_PCM_STREAM_CAPTURE: c_int = 1;
    const SND_PCM_ACCESS_RW_INTERLEAVED: c_int = 3;
    const SND_PCM_FORMAT_FLOAT_LE: c_int = 14;

    #[repr(C)]
    #[allow(dead_code)]
    struct PaSampleSpec {
        format: c_int,
        rate: u32,
        channels: u8,
    }

    #[repr(C)]
    #[allow(dead_code)]
    struct PaBufferAttr {
        maxlength: u32,
        tlength: u32,
        prebuf: u32,
        minreq: u32,
        fragsize: u32,
    }

    struct DynLib {
        handle: *mut c_void,
    }

    impl DynLib {
        fn open(candidates: &[&CStr]) -> Result<Self, String> {
            for name in candidates {
                let handle = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
                if !handle.is_null() {
                    return Ok(Self { handle });
                }
            }
            Err(format!("Failed to load any of {:?}", candidates))
        }

        fn symbol<T: Copy>(&self, name: &CStr) -> Result<T, String> {
            let ptr = unsafe { libc::dlsym(self.handle, name.as_ptr()) };
            if ptr.is_null() {
                return Err(format!("Missing symbol {:?}", name));
            }
            if core::mem::size_of::<T>() != core::mem::size_of::<*mut c_void>() {
                return Err("Invalid symbol size".to_owned());
            }
            let val = unsafe { core::mem::transmute_copy::<*mut c_void, T>(&ptr) };
            Ok(val)
        }
    }

    impl Drop for DynLib {
        fn drop(&mut self) {
            if !self.handle.is_null() {
                unsafe {
                    libc::dlclose(self.handle);
                }
            }
        }
    }

    type PaSimpleNewFn = unsafe extern "C" fn(
        server: *const c_char,
        name: *const c_char,
        dir: c_int,
        dev: *const c_char,
        stream_name: *const c_char,
        ss: *const PaSampleSpec,
        map: *const c_void,
        attr: *const PaBufferAttr,
        error: *mut c_int,
    ) -> *mut c_void;
    type PaSimpleReadFn =
        unsafe extern "C" fn(s: *mut c_void, data: *mut c_void, bytes: usize, error: *mut c_int) -> c_int;
    type PaSimpleWriteFn = unsafe extern "C" fn(
        s: *mut c_void,
        data: *const c_void,
        bytes: usize,
        error: *mut c_int,
    ) -> c_int;
    type PaSimpleFreeFn = unsafe extern "C" fn(s: *mut c_void);
    type PaStrerrorFn = unsafe extern "C" fn(error: c_int) -> *const c_char;

    struct PulseStream {
        _lib: DynLib,
        handle: *mut c_void,
        read_fn: PaSimpleReadFn,
        write_fn: PaSimpleWriteFn,
        free_fn: PaSimpleFreeFn,
        strerror_fn: Option<PaStrerrorFn>,
    }

    unsafe impl Send for PulseStream {}

    impl PulseStream {
        fn open(record: bool) -> Result<Self, String> {
            let lib = DynLib::open(&[c"libpulse-simple.so.0", c"libpulse-simple.so"])?;
            let new_fn: PaSimpleNewFn = lib.symbol(c"pa_simple_new")?;
            let read_fn: PaSimpleReadFn = lib.symbol(c"pa_simple_read")?;
            let write_fn: PaSimpleWriteFn = lib.symbol(c"pa_simple_write")?;
            let free_fn: PaSimpleFreeFn = lib.symbol(c"pa_simple_free")?;
            let strerror_fn = lib.symbol::<PaStrerrorFn>(c"pa_strerror").ok();

            let channels = if record { 1u8 } else { 2u8 };
            let ss = PaSampleSpec {
                format: PA_SAMPLE_FLOAT32LE,
                rate: SAMPLE_RATE,
                channels,
            };
            let frame_bytes = (FRAME_SAMPLES * usize::from(channels) * 4) as u32;
            let attr = PaBufferAttr {
                maxlength: if record {
                    frame_bytes * 6
                } else {
                    frame_bytes * 8
                },
                tlength: if record { u32::MAX } else { frame_bytes * 5 },
                prebuf: if record { u32::MAX } else { frame_bytes * 2 },
                minreq: if record { u32::MAX } else { frame_bytes },
                fragsize: if record { frame_bytes } else { u32::MAX },
            };
            let dir = if record {
                PA_STREAM_RECORD
            } else {
                PA_STREAM_PLAYBACK
            };
            let stream_name = if record { c"Microphone" } else { c"Voice Output" };
            let mut err: c_int = 0;
            let handle = unsafe {
                new_fn(
                    core::ptr::null(),
                    c"Horizon Voice".as_ptr(),
                    dir,
                    core::ptr::null(),
                    stream_name.as_ptr(),
                    &ss,
                    core::ptr::null(),
                    &attr,
                    &mut err,
                )
            };
            if handle.is_null() {
                return Err(Self::format_pa_error(strerror_fn, err));
            }
            Ok(Self {
                _lib: lib,
                handle,
                read_fn,
                write_fn,
                free_fn,
                strerror_fn,
            })
        }

        fn format_pa_error(strerror_fn: Option<PaStrerrorFn>, err: c_int) -> String {
            if let Some(f) = strerror_fn {
                let ptr = unsafe { f(err) };
                if !ptr.is_null() {
                    let msg = unsafe { CStr::from_ptr(ptr) }.to_string_lossy();
                    return format!("PulseAudio error ({err}): {msg}");
                }
            }
            format!("PulseAudio error ({err})")
        }
    }

    impl Drop for PulseStream {
        fn drop(&mut self) {
            if !self.handle.is_null() {
                unsafe {
                    (self.free_fn)(self.handle);
                }
                self.handle = core::ptr::null_mut();
            }
        }
    }

    impl AudioCaptureStream for PulseStream {
        fn read_frame(&mut self, out: &mut [f32; FRAME_SAMPLES]) -> Result<(), String> {
            let mut err: c_int = 0;
            let bytes = FRAME_SAMPLES * core::mem::size_of::<f32>();
            let rc = unsafe {
                (self.read_fn)(
                    self.handle,
                    out.as_mut_ptr().cast::<c_void>(),
                    bytes,
                    &mut err,
                )
            };
            if rc < 0 {
                return Err(Self::format_pa_error(self.strerror_fn, err));
            }
            Ok(())
        }
    }

    impl AudioPlaybackStream for PulseStream {
        fn write_frame(&mut self, stereo: &[f32; FRAME_SAMPLES * 2]) -> Result<(), String> {
            let mut err: c_int = 0;
            let bytes = FRAME_SAMPLES * 2 * core::mem::size_of::<f32>();
            let rc = unsafe {
                (self.write_fn)(
                    self.handle,
                    stereo.as_ptr().cast::<c_void>(),
                    bytes,
                    &mut err,
                )
            };
            if rc < 0 {
                return Err(Self::format_pa_error(self.strerror_fn, err));
            }
            Ok(())
        }
    }

    type SndPcmOpenFn =
        unsafe extern "C" fn(pcmp: *mut *mut c_void, name: *const c_char, stream: c_int, mode: c_int) -> c_int;
    type SndPcmSetParamsFn = unsafe extern "C" fn(
        pcm: *mut c_void,
        format: c_int,
        access: c_int,
        channels: c_uint,
        rate: c_uint,
        soft_resample: c_int,
        latency: c_uint,
    ) -> c_int;
    type SndPcmReadiFn =
        unsafe extern "C" fn(pcm: *mut c_void, buffer: *mut c_void, size: c_ulong) -> c_long;
    type SndPcmWriteiFn =
        unsafe extern "C" fn(pcm: *mut c_void, buffer: *const c_void, size: c_ulong) -> c_long;
    type SndPcmPrepareFn = unsafe extern "C" fn(pcm: *mut c_void) -> c_int;
    type SndPcmCloseFn = unsafe extern "C" fn(pcm: *mut c_void) -> c_int;

    struct AlsaStream {
        _lib: DynLib,
        pcm: *mut c_void,
        channels: usize,
        readi_fn: SndPcmReadiFn,
        writei_fn: SndPcmWriteiFn,
        prepare_fn: SndPcmPrepareFn,
        close_fn: SndPcmCloseFn,
    }

    unsafe impl Send for AlsaStream {}

    impl AlsaStream {
        fn open(record: bool) -> Result<Self, String> {
            let lib = DynLib::open(&[c"libasound.so.2", c"libasound.so"])?;
            let open_fn: SndPcmOpenFn = lib.symbol(c"snd_pcm_open")?;
            let set_params_fn: SndPcmSetParamsFn = lib.symbol(c"snd_pcm_set_params")?;
            let readi_fn: SndPcmReadiFn = lib.symbol(c"snd_pcm_readi")?;
            let writei_fn: SndPcmWriteiFn = lib.symbol(c"snd_pcm_writei")?;
            let prepare_fn: SndPcmPrepareFn = lib.symbol(c"snd_pcm_prepare")?;
            let close_fn: SndPcmCloseFn = lib.symbol(c"snd_pcm_close")?;

            let stream = if record {
                SND_PCM_STREAM_CAPTURE
            } else {
                SND_PCM_STREAM_PLAYBACK
            };
            let channels = if record { 1usize } else { 2usize };

            let mut last_err = 0;
            let mut pcm: *mut c_void = core::ptr::null_mut();
            for dev in [c"pulse", c"pipewire", c"default"] {
                let mut candidate: *mut c_void = core::ptr::null_mut();
                let rc = unsafe { open_fn(&mut candidate, dev.as_ptr(), stream, 0) };
                if rc == 0 && !candidate.is_null() {
                    pcm = candidate;
                    break;
                }
                last_err = rc;
            }
            if pcm.is_null() {
                return Err(format!("ALSA snd_pcm_open failed ({last_err})"));
            }

            let rc = unsafe {
                set_params_fn(
                    pcm,
                    SND_PCM_FORMAT_FLOAT_LE,
                    SND_PCM_ACCESS_RW_INTERLEAVED,
                    channels as c_uint,
                    SAMPLE_RATE,
                    1,
                    80_000,
                )
            };
            if rc < 0 {
                unsafe {
                    close_fn(pcm);
                }
                return Err(format!("ALSA snd_pcm_set_params failed ({rc})"));
            }

            Ok(Self {
                _lib: lib,
                pcm,
                channels,
                readi_fn,
                writei_fn,
                prepare_fn,
                close_fn,
            })
        }
    }

    impl Drop for AlsaStream {
        fn drop(&mut self) {
            if !self.pcm.is_null() {
                unsafe {
                    (self.close_fn)(self.pcm);
                }
                self.pcm = core::ptr::null_mut();
            }
        }
    }

    impl AudioCaptureStream for AlsaStream {
        fn read_frame(&mut self, out: &mut [f32; FRAME_SAMPLES]) -> Result<(), String> {
            let mut offset = 0usize;
            while offset < FRAME_SAMPLES {
                let remain = (FRAME_SAMPLES - offset) as c_ulong;
                let ptr = unsafe { out.as_mut_ptr().add(offset * self.channels) }.cast::<c_void>();
                let n = unsafe { (self.readi_fn)(self.pcm, ptr, remain) };
                if n == -c_long::from(libc::EPIPE) || n == -c_long::from(libc::ESTRPIPE) {
                    let prep = unsafe { (self.prepare_fn)(self.pcm) };
                    if prep < 0 {
                        return Err(format!("ALSA capture recover failed ({prep})"));
                    }
                    continue;
                }
                if n < 0 {
                    return Err(format!("ALSA snd_pcm_readi failed ({n})"));
                }
                offset += n as usize;
            }
            Ok(())
        }
    }

    impl AudioPlaybackStream for AlsaStream {
        fn write_frame(&mut self, stereo: &[f32; FRAME_SAMPLES * 2]) -> Result<(), String> {
            let mut offset = 0usize;
            while offset < FRAME_SAMPLES {
                let remain = (FRAME_SAMPLES - offset) as c_ulong;
                let ptr = unsafe { stereo.as_ptr().add(offset * self.channels) }.cast::<c_void>();
                let n = unsafe { (self.writei_fn)(self.pcm, ptr, remain) };
                if n == -c_long::from(libc::EPIPE) || n == -c_long::from(libc::ESTRPIPE) {
                    let prep = unsafe { (self.prepare_fn)(self.pcm) };
                    if prep < 0 {
                        return Err(format!("ALSA playback recover failed ({prep})"));
                    }
                    continue;
                }
                if n < 0 {
                    return Err(format!("ALSA snd_pcm_writei failed ({n})"));
                }
                offset += n as usize;
            }
            Ok(())
        }
    }

    type AlcOpenDeviceFn = unsafe extern "C" fn(devicename: *const c_char) -> *mut c_void;
    type AlcCloseDeviceFn = unsafe extern "C" fn(device: *mut c_void) -> i8;
    type AlcCreateContextFn =
        unsafe extern "C" fn(device: *mut c_void, attrlist: *const c_int) -> *mut c_void;
    type AlcDestroyContextFn = unsafe extern "C" fn(context: *mut c_void);
    type AlcMakeContextCurrentFn = unsafe extern "C" fn(context: *mut c_void) -> i8;
    type AlcCaptureOpenDeviceFn = unsafe extern "C" fn(
        devicename: *const c_char,
        frequency: c_uint,
        format: c_int,
        buffersize: c_int,
    ) -> *mut c_void;
    type AlcCaptureCloseDeviceFn = unsafe extern "C" fn(device: *mut c_void) -> i8;
    type AlcCaptureStartFn = unsafe extern "C" fn(device: *mut c_void);
    type AlcCaptureStopFn = unsafe extern "C" fn(device: *mut c_void);
    type AlcCaptureSamplesFn =
        unsafe extern "C" fn(device: *mut c_void, buffer: *mut c_void, samples: c_int);
    type AlcGetIntegervFn = unsafe extern "C" fn(
        device: *mut c_void,
        param: c_int,
        size: c_int,
        values: *mut c_int,
    );

    type AlGenSourcesFn = unsafe extern "C" fn(n: c_int, sources: *mut u32);
    type AlDeleteSourcesFn = unsafe extern "C" fn(n: c_int, sources: *const u32);
    type AlGenBuffersFn = unsafe extern "C" fn(n: c_int, buffers: *mut u32);
    type AlDeleteBuffersFn = unsafe extern "C" fn(n: c_int, buffers: *const u32);
    type AlBufferDataFn = unsafe extern "C" fn(
        buffer: u32,
        format: c_int,
        data: *const c_void,
        size: c_int,
        freq: c_int,
    );
    type AlSourceQueueBuffersFn =
        unsafe extern "C" fn(source: u32, nb: c_int, buffers: *const u32);
    type AlSourceUnqueueBuffersFn =
        unsafe extern "C" fn(source: u32, nb: c_int, buffers: *mut u32);
    type AlSourcePlayFn = unsafe extern "C" fn(source: u32);
    type AlSourceStopFn = unsafe extern "C" fn(source: u32);
    type AlGetSourceiFn = unsafe extern "C" fn(source: u32, param: c_int, value: *mut c_int);
    type AlSourceiFn = unsafe extern "C" fn(source: u32, param: c_int, value: c_int);
    type AlSourcefFn = unsafe extern "C" fn(source: u32, param: c_int, value: f32);

    #[derive(Clone, Copy)]
    enum AlCaptureFormat {
        MonoF32,
        MonoI16,
        StereoI16,
    }

    struct OpenAlCapture {
        _lib: DynLib,
        device: *mut c_void,
        format: AlCaptureFormat,
        scratch_i16: Vec<i16>,
        get_integerv: AlcGetIntegervFn,
        capture_samples: AlcCaptureSamplesFn,
        capture_stop: AlcCaptureStopFn,
        capture_close: AlcCaptureCloseDeviceFn,
    }

    unsafe impl Send for OpenAlCapture {}

    impl OpenAlCapture {
        fn open() -> Result<Self, String> {
            let lib = DynLib::open(&[c"libopenal.so.1", c"libopenal.so"])?;
            let capture_open: AlcCaptureOpenDeviceFn = lib.symbol(c"alcCaptureOpenDevice")?;
            let capture_start: AlcCaptureStartFn = lib.symbol(c"alcCaptureStart")?;
            let capture_stop: AlcCaptureStopFn = lib.symbol(c"alcCaptureStop")?;
            let capture_samples: AlcCaptureSamplesFn = lib.symbol(c"alcCaptureSamples")?;
            let capture_close: AlcCaptureCloseDeviceFn = lib.symbol(c"alcCaptureCloseDevice")?;
            let get_integerv: AlcGetIntegervFn = lib.symbol(c"alcGetIntegerv")?;

            // Prefer AL_FORMAT_MONO_FLOAT32 (exact match to Simple Voice Chat's ALMicrophone),
            // falling back to MONO16 and STEREO16 if EXT_float32 is unavailable.
            let ring_samples = SAMPLE_RATE as c_int;
            let (device, format) = {
                let mf = unsafe {
                    capture_open(
                        core::ptr::null(),
                        SAMPLE_RATE,
                        AL_FORMAT_MONO_FLOAT32,
                        ring_samples,
                    )
                };
                if !mf.is_null() {
                    (mf, AlCaptureFormat::MonoF32)
                } else {
                    let m16 = unsafe {
                        capture_open(
                            core::ptr::null(),
                            SAMPLE_RATE,
                            AL_FORMAT_MONO16,
                            ring_samples,
                        )
                    };
                    if !m16.is_null() {
                        (m16, AlCaptureFormat::MonoI16)
                    } else {
                        let s16 = unsafe {
                            capture_open(
                                core::ptr::null(),
                                SAMPLE_RATE,
                                AL_FORMAT_STEREO16,
                                ring_samples,
                            )
                        };
                        if s16.is_null() {
                            return Err("alcCaptureOpenDevice failed".to_owned());
                        }
                        (s16, AlCaptureFormat::StereoI16)
                    }
                }
            };

            unsafe {
                capture_start(device);
            }

            let scratch_i16 = match format {
                AlCaptureFormat::MonoF32 => Vec::new(),
                AlCaptureFormat::MonoI16 => vec![0i16; FRAME_SAMPLES],
                AlCaptureFormat::StereoI16 => vec![0i16; FRAME_SAMPLES * 2],
            };
            Ok(Self {
                _lib: lib,
                device,
                format,
                scratch_i16,
                get_integerv,
                capture_samples,
                capture_stop,
                capture_close,
            })
        }
    }

    impl Drop for OpenAlCapture {
        fn drop(&mut self) {
            if !self.device.is_null() {
                unsafe {
                    (self.capture_stop)(self.device);
                    let _ = (self.capture_close)(self.device);
                }
                self.device = core::ptr::null_mut();
            }
        }
    }

    impl AudioCaptureStream for OpenAlCapture {
        fn read_frame(&mut self, out: &mut [f32; FRAME_SAMPLES]) -> Result<(), String> {
            let mut waited_ms = 0u32;
            loop {
                let mut available: c_int = 0;
                unsafe {
                    (self.get_integerv)(self.device, ALC_CAPTURE_SAMPLES, 1, &mut available);
                }
                if available >= FRAME_SAMPLES as c_int {
                    break;
                }
                if waited_ms >= 2000 {
                    return Err("OpenAL capture timeout".to_owned());
                }
                std::thread::sleep(Duration::from_millis(5));
                waited_ms += 5;
            }
            match self.format {
                AlCaptureFormat::MonoF32 => unsafe {
                    (self.capture_samples)(
                        self.device,
                        out.as_mut_ptr().cast::<c_void>(),
                        FRAME_SAMPLES as c_int,
                    );
                },
                AlCaptureFormat::MonoI16 => {
                    unsafe {
                        (self.capture_samples)(
                            self.device,
                            self.scratch_i16.as_mut_ptr().cast::<c_void>(),
                            FRAME_SAMPLES as c_int,
                        );
                    }
                    for (dst, &s) in out.iter_mut().zip(self.scratch_i16.iter()) {
                        *dst = f32::from(s) / 32768.0;
                    }
                }
                AlCaptureFormat::StereoI16 => {
                    unsafe {
                        (self.capture_samples)(
                            self.device,
                            self.scratch_i16.as_mut_ptr().cast::<c_void>(),
                            FRAME_SAMPLES as c_int,
                        );
                    }
                    for (i, dst) in out.iter_mut().enumerate() {
                        let l = f32::from(self.scratch_i16[i * 2]);
                        let r = f32::from(self.scratch_i16[i * 2 + 1]);
                        *dst = (l + r) * (0.5 / 32768.0);
                    }
                }
            }
            Ok(())
        }
    }

    struct OpenAlSpeaker {
        source: u32,
        buffers: [u32; AL_RING_BUFFERS],
        buffer_index: usize,
        last_used: Instant,
    }

    struct OpenAlSoundEngine {
        _lib: DynLib,
        device: *mut c_void,
        context: *mut c_void,
        set_ctx: AlcMakeContextCurrentFn,
        destroy_ctx: AlcDestroyContextFn,
        close_dev: AlcCloseDeviceFn,
        gen_sources: AlGenSourcesFn,
        delete_sources: AlDeleteSourcesFn,
        gen_buffers: AlGenBuffersFn,
        delete_buffers: AlDeleteBuffersFn,
        buffer_data: AlBufferDataFn,
        queue_buffers: AlSourceQueueBuffersFn,
        unqueue_buffers: AlSourceUnqueueBuffersFn,
        source_play: AlSourcePlayFn,
        source_stop: AlSourceStopFn,
        get_sourcei: AlGetSourceiFn,
        sourcei: AlSourceiFn,
        sourcef: AlSourcefFn,
        speakers: HashMap<u128, OpenAlSpeaker>,
        pcm_scratch: Box<[i16; FRAME_SAMPLES * 2]>,
        silence_pcm: Box<[i16; FRAME_SAMPLES * 2]>,
    }

    unsafe impl Send for OpenAlSoundEngine {}

    impl OpenAlSoundEngine {
        fn open() -> Result<Self, String> {
            let lib = DynLib::open(&[c"libopenal.so.1", c"libopenal.so"])?;
            let open_dev: AlcOpenDeviceFn = lib.symbol(c"alcOpenDevice")?;
            let close_dev: AlcCloseDeviceFn = lib.symbol(c"alcCloseDevice")?;
            let create_ctx: AlcCreateContextFn = lib.symbol(c"alcCreateContext")?;
            let destroy_ctx: AlcDestroyContextFn = lib.symbol(c"alcDestroyContext")?;
            // Prefer ALC_EXT_thread_local_context so we never disturb any other thread's context.
            let set_ctx: AlcMakeContextCurrentFn = lib
                .symbol(c"alcSetThreadContext")
                .or_else(|_| lib.symbol(c"alcMakeContextCurrent"))?;

            let gen_sources: AlGenSourcesFn = lib.symbol(c"alGenSources")?;
            let delete_sources: AlDeleteSourcesFn = lib.symbol(c"alDeleteSources")?;
            let gen_buffers: AlGenBuffersFn = lib.symbol(c"alGenBuffers")?;
            let delete_buffers: AlDeleteBuffersFn = lib.symbol(c"alDeleteBuffers")?;
            let buffer_data: AlBufferDataFn = lib.symbol(c"alBufferData")?;
            let queue_buffers: AlSourceQueueBuffersFn = lib.symbol(c"alSourceQueueBuffers")?;
            let unqueue_buffers: AlSourceUnqueueBuffersFn =
                lib.symbol(c"alSourceUnqueueBuffers")?;
            let source_play: AlSourcePlayFn = lib.symbol(c"alSourcePlay")?;
            let source_stop: AlSourceStopFn = lib.symbol(c"alSourceStop")?;
            let get_sourcei: AlGetSourceiFn = lib.symbol(c"alGetSourcei")?;
            let sourcei: AlSourceiFn = lib.symbol(c"alSourcei")?;
            let sourcef: AlSourcefFn = lib.symbol(c"alSourcef")?;

            let device = unsafe { open_dev(core::ptr::null()) };
            if device.is_null() {
                return Err("alcOpenDevice failed".to_owned());
            }
            let context = unsafe { create_ctx(device, core::ptr::null()) };
            if context.is_null() {
                unsafe {
                    let _ = close_dev(device);
                }
                return Err("alcCreateContext failed".to_owned());
            }

            Ok(Self {
                _lib: lib,
                device,
                context,
                set_ctx,
                destroy_ctx,
                close_dev,
                gen_sources,
                delete_sources,
                gen_buffers,
                delete_buffers,
                buffer_data,
                queue_buffers,
                unqueue_buffers,
                source_play,
                source_stop,
                get_sourcei,
                sourcei,
                sourcef,
                speakers: HashMap::new(),
                pcm_scratch: Box::new([0i16; FRAME_SAMPLES * 2]),
                silence_pcm: Box::new([0i16; FRAME_SAMPLES * 2]),
            })
        }

        fn bind_context(&self) {
            unsafe {
                let _ = (self.set_ctx)(self.context);
            }
        }

        fn create_speaker(&self) -> Result<OpenAlSpeaker, String> {
            let mut source: u32 = 0;
            let mut buffers = [0u32; AL_RING_BUFFERS];
            unsafe {
                (self.gen_sources)(1, &mut source);
                if source == 0 {
                    return Err("alGenSources failed".to_owned());
                }
                (self.sourcei)(source, AL_LOOPING, AL_FALSE);
                (self.sourcei)(source, AL_SOURCE_RELATIVE, AL_TRUE);
                (self.sourcef)(source, AL_GAIN, 1.0);
                (self.gen_buffers)(AL_RING_BUFFERS as c_int, buffers.as_mut_ptr());
            }
            Ok(OpenAlSpeaker {
                source,
                buffers,
                buffer_index: 0,
                last_used: Instant::now(),
            })
        }

        fn destroy_speaker(&self, sp: OpenAlSpeaker) {
            unsafe {
                let mut state: c_int = 0;
                (self.get_sourcei)(sp.source, AL_SOURCE_STATE, &mut state);
                if state == AL_PLAYING {
                    (self.source_stop)(sp.source);
                }
                (self.delete_sources)(1, &sp.source);
                (self.delete_buffers)(AL_RING_BUFFERS as c_int, sp.buffers.as_ptr());
            }
        }

        fn remove_processed(&self, source: u32) {
            let mut processed: c_int = 0;
            unsafe {
                (self.get_sourcei)(source, AL_BUFFERS_PROCESSED, &mut processed);
            }
            if processed > 0 {
                let mut unqueued = [0u32; AL_RING_BUFFERS];
                let mut remaining = processed as usize;
                while remaining > 0 {
                    let batch = remaining.min(AL_RING_BUFFERS);
                    unsafe {
                        (self.unqueue_buffers)(source, batch as c_int, unqueued.as_mut_ptr());
                    }
                    remaining -= batch;
                }
            }
        }

        fn queue_pcm(&self, sp: &mut OpenAlSpeaker, pcm: &[i16; FRAME_SAMPLES * 2]) {
            let buf_id = sp.buffers[sp.buffer_index];
            let byte_len = (pcm.len() * core::mem::size_of::<i16>()) as c_int;
            unsafe {
                (self.buffer_data)(
                    buf_id,
                    AL_FORMAT_STEREO16,
                    pcm.as_ptr().cast::<c_void>(),
                    byte_len,
                    SAMPLE_RATE as c_int,
                );
                (self.queue_buffers)(sp.source, 1, &buf_id);
            }
            sp.buffer_index = (sp.buffer_index + 1) % AL_RING_BUFFERS;
        }
    }

    impl Drop for OpenAlSoundEngine {
        fn drop(&mut self) {
            self.bind_context();
            let speakers: Vec<OpenAlSpeaker> = self.speakers.drain().map(|(_, s)| s).collect();
            for sp in speakers {
                self.destroy_speaker(sp);
            }
            unsafe {
                let _ = (self.set_ctx)(core::ptr::null_mut());
                if !self.context.is_null() {
                    (self.destroy_ctx)(self.context);
                    self.context = core::ptr::null_mut();
                }
                if !self.device.is_null() {
                    let _ = (self.close_dev)(self.device);
                    self.device = core::ptr::null_mut();
                }
            }
        }
    }

    impl PushSpeakerEngine for OpenAlSoundEngine {
        fn play_frame(
            &mut self,
            channel_id: u128,
            stereo: &[f32; FRAME_SAMPLES * 2],
        ) -> Result<(), String> {
            self.bind_context();

            if !self.speakers.contains_key(&channel_id) {
                let sp = self.create_speaker()?;
                self.speakers.insert(channel_id, sp);
            }

            for (dst, &s) in self.pcm_scratch.iter_mut().zip(stereo.iter()) {
                let clamped = if s.is_finite() {
                    s.clamp(-1.0, 1.0)
                } else {
                    0.0
                };
                *dst = (clamped * 32767.0).round() as i16;
            }

            let source = self.speakers[&channel_id].source;
            self.remove_processed(source);

            let mut state: c_int = 0;
            let mut queued: c_int = 0;
            unsafe {
                (self.get_sourcei)(source, AL_SOURCE_STATE, &mut state);
                (self.get_sourcei)(source, AL_BUFFERS_QUEUED, &mut queued);
            }
            let stopped = state == AL_INITIAL || state == AL_STOPPED || queued <= 0;

            if !stopped && queued as usize >= AL_RING_BUFFERS {
                let mut sample_offset: c_int = 0;
                unsafe {
                    (self.get_sourcei)(source, AL_SAMPLE_OFFSET, &mut sample_offset);
                }
                let skip_offset =
                    ((queued as usize).saturating_sub(AL_OUTPUT_BUFFER_SIZE) * FRAME_SAMPLES)
                        as c_int;
                if sample_offset < skip_offset {
                    unsafe {
                        (self.sourcei)(source, AL_SAMPLE_OFFSET, skip_offset);
                    }
                }
                self.remove_processed(source);
            }

            let mut sp = self.speakers.remove(&channel_id).unwrap();
            sp.last_used = Instant::now();
            if stopped {
                for _ in 0..AL_OUTPUT_BUFFER_SIZE {
                    self.queue_pcm(&mut sp, &self.silence_pcm);
                }
            }
            self.queue_pcm(&mut sp, &self.pcm_scratch);
            if stopped {
                unsafe {
                    (self.source_play)(sp.source);
                }
            }
            self.speakers.insert(channel_id, sp);
            Ok(())
        }

        fn close_channel(&mut self, channel_id: u128) {
            if let Some(sp) = self.speakers.remove(&channel_id) {
                self.bind_context();
                self.destroy_speaker(sp);
            }
        }

        fn cleanup_idle(&mut self) {
            let now = Instant::now();
            let mut to_remove = Vec::new();
            self.bind_context();
            for (&id, sp) in &self.speakers {
                if now.duration_since(sp.last_used) >= AL_SPEAKER_IDLE_TTL {
                    let mut state: c_int = 0;
                    unsafe {
                        (self.get_sourcei)(sp.source, AL_SOURCE_STATE, &mut state);
                    }
                    if state != AL_PLAYING {
                        to_remove.push(id);
                    }
                }
            }
            for id in to_remove {
                if let Some(sp) = self.speakers.remove(&id) {
                    self.destroy_speaker(sp);
                }
            }
        }

        fn clear_all(&mut self) {
            if self.speakers.is_empty() {
                return;
            }
            self.bind_context();
            let all: Vec<OpenAlSpeaker> = self.speakers.drain().map(|(_, s)| s).collect();
            for sp in all {
                self.destroy_speaker(sp);
            }
        }
    }

    pub fn open_capture() -> Result<(Box<dyn AudioCaptureStream>, &'static str), String> {
        match OpenAlCapture::open() {
            Ok(s) => Ok((Box::new(s), "OpenAL")),
            Err(al_err) => match PulseStream::open(true) {
                Ok(s) => Ok((Box::new(s), "PulseAudio")),
                Err(pa_err) => match AlsaStream::open(true) {
                    Ok(s) => Ok((Box::new(s), "ALSA")),
                    Err(alsa_err) => Err(format!("{al_err}; {pa_err}; {alsa_err}")),
                },
            },
        }
    }

    pub fn open_push_speaker() -> Result<(Box<dyn PushSpeakerEngine>, &'static str), String> {
        OpenAlSoundEngine::open().map(|e| (Box::new(e) as Box<dyn PushSpeakerEngine>, "OpenAL"))
    }

    pub fn open_playback() -> Result<(Box<dyn AudioPlaybackStream>, &'static str), String> {
        match PulseStream::open(false) {
            Ok(s) => Ok((Box::new(s), "PulseAudio")),
            Err(pa_err) => match AlsaStream::open(false) {
                Ok(s) => Ok((Box::new(s), "ALSA")),
                Err(alsa_err) => Err(format!("{pa_err}; {alsa_err}")),
            },
        }
    }
}

#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
mod win_imp {
    use super::{AudioCaptureStream, AudioPlaybackStream, FRAME_SAMPLES, SAMPLE_RATE};
    use core::ffi::{CStr, c_char, c_void};

    const BUFFER_COUNT: usize = 4;
    const WAVE_MAPPER: u32 = u32::MAX;
    const WAVE_FORMAT_PCM: u16 = 1;
    const CALLBACK_EVENT: u32 = 0x0005_0000;
    const WHDR_DONE: u32 = 0x0000_0001;
    const WHDR_PREPARED: u32 = 0x0000_0002;
    const WAIT_OBJECT_0: u32 = 0;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LoadLibraryA(lp_lib_file_name: *const c_char) -> *mut c_void;
        fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const c_char) -> *mut c_void;
        fn FreeLibrary(h_lib_module: *mut c_void) -> i32;
        fn CreateEventW(
            lp_event_attributes: *const c_void,
            b_manual_reset: i32,
            b_initial_state: i32,
            lp_name: *const u16,
        ) -> *mut c_void;
        fn WaitForSingleObject(h_handle: *mut c_void, dw_milliseconds: u32) -> u32;
        fn CloseHandle(h_object: *mut c_void) -> i32;
    }

    #[repr(C)]
    #[allow(dead_code)]
    struct WaveFormatEx {
        w_format_tag: u16,
        n_channels: u16,
        n_samples_per_sec: u32,
        n_avg_bytes_per_sec: u32,
        n_block_align: u16,
        w_bits_per_sample: u16,
        cb_size: u16,
    }

    #[repr(C)]
    #[allow(dead_code)]
    struct WaveHdr {
        lp_data: *mut u8,
        dw_buffer_length: u32,
        dw_bytes_recorded: u32,
        dw_user: usize,
        dw_flags: u32,
        dw_loops: u32,
        lp_next: *mut c_void,
        reserved: usize,
    }

    impl Default for WaveHdr {
        fn default() -> Self {
            Self {
                lp_data: core::ptr::null_mut(),
                dw_buffer_length: 0,
                dw_bytes_recorded: 0,
                dw_user: 0,
                dw_flags: 0,
                dw_loops: 0,
                lp_next: core::ptr::null_mut(),
                reserved: 0,
            }
        }
    }

    type WaveInOpenFn = unsafe extern "system" fn(
        phwi: *mut *mut c_void,
        u_device_id: u32,
        pwfx: *const WaveFormatEx,
        dw_callback: usize,
        dw_instance: usize,
        fdw_open: u32,
    ) -> u32;
    type WaveInHdrFn = unsafe extern "system" fn(hwi: *mut c_void, pwh: *mut WaveHdr, cbwh: u32) -> u32;
    type WaveInCtrlFn = unsafe extern "system" fn(hwi: *mut c_void) -> u32;

    type WaveOutOpenFn = unsafe extern "system" fn(
        phwo: *mut *mut c_void,
        u_device_id: u32,
        pwfx: *const WaveFormatEx,
        dw_callback: usize,
        dw_instance: usize,
        fdw_open: u32,
    ) -> u32;
    type WaveOutHdrFn = unsafe extern "system" fn(hwo: *mut c_void, pwh: *mut WaveHdr, cbwh: u32) -> u32;
    type WaveOutCtrlFn = unsafe extern "system" fn(hwo: *mut c_void) -> u32;

    struct WinMmLib {
        module: *mut c_void,
    }

    impl WinMmLib {
        fn open() -> Result<Self, String> {
            let module = unsafe { LoadLibraryA(c"winmm.dll".as_ptr()) };
            if module.is_null() {
                return Err("LoadLibraryA(winmm.dll) failed".to_owned());
            }
            Ok(Self { module })
        }

        fn symbol<T: Copy>(&self, name: &CStr) -> Result<T, String> {
            let ptr = unsafe { GetProcAddress(self.module, name.as_ptr()) };
            if ptr.is_null() {
                return Err(format!("Missing winmm symbol {:?}", name));
            }
            if core::mem::size_of::<T>() != core::mem::size_of::<*mut c_void>() {
                return Err("Invalid symbol size".to_owned());
            }
            Ok(unsafe { core::mem::transmute_copy::<*mut c_void, T>(&ptr) })
        }
    }

    impl Drop for WinMmLib {
        fn drop(&mut self) {
            if !self.module.is_null() {
                unsafe {
                    FreeLibrary(self.module);
                }
            }
        }
    }

    fn pcm_format(channels: u16) -> WaveFormatEx {
        let block_align = channels * 2;
        WaveFormatEx {
            w_format_tag: WAVE_FORMAT_PCM,
            n_channels: channels,
            n_samples_per_sec: SAMPLE_RATE,
            n_avg_bytes_per_sec: SAMPLE_RATE * u32::from(block_align),
            n_block_align: block_align,
            w_bits_per_sample: 16,
            cb_size: 0,
        }
    }

    struct WinMmCapture {
        _lib: WinMmLib,
        hwi: *mut c_void,
        event: *mut c_void,
        buffers: Vec<Box<[i16; FRAME_SAMPLES]>>,
        hdrs: Vec<Box<WaveHdr>>,
        cursor: usize,
        add_buffer: WaveInHdrFn,
        reset: WaveInCtrlFn,
        unprepare: WaveInHdrFn,
        close: WaveInCtrlFn,
    }

    unsafe impl Send for WinMmCapture {}

    impl WinMmCapture {
        fn open() -> Result<Self, String> {
            let lib = WinMmLib::open()?;
            let in_open: WaveInOpenFn = lib.symbol(c"waveInOpen")?;
            let prepare: WaveInHdrFn = lib.symbol(c"waveInPrepareHeader")?;
            let add_buffer: WaveInHdrFn = lib.symbol(c"waveInAddBuffer")?;
            let start: WaveInCtrlFn = lib.symbol(c"waveInStart")?;
            let reset: WaveInCtrlFn = lib.symbol(c"waveInReset")?;
            let unprepare: WaveInHdrFn = lib.symbol(c"waveInUnprepareHeader")?;
            let close: WaveInCtrlFn = lib.symbol(c"waveInClose")?;

            let event = unsafe { CreateEventW(core::ptr::null(), 0, 0, core::ptr::null()) };
            if event.is_null() {
                return Err("CreateEventW failed".to_owned());
            }

            let fmt = pcm_format(1);
            let mut hwi: *mut c_void = core::ptr::null_mut();
            let rc = unsafe { in_open(&mut hwi, WAVE_MAPPER, &fmt, event as usize, 0, CALLBACK_EVENT) };
            if rc != 0 || hwi.is_null() {
                unsafe {
                    CloseHandle(event);
                }
                return Err(format!("waveInOpen failed ({rc})"));
            }

            let hdr_size = core::mem::size_of::<WaveHdr>() as u32;
            let byte_len = (FRAME_SAMPLES * 2) as u32;
            let mut buffers: Vec<Box<[i16; FRAME_SAMPLES]>> = Vec::with_capacity(BUFFER_COUNT);
            let mut hdrs: Vec<Box<WaveHdr>> = Vec::with_capacity(BUFFER_COUNT);
            for _ in 0..BUFFER_COUNT {
                let mut buf = Box::new([0i16; FRAME_SAMPLES]);
                let mut hdr = Box::new(WaveHdr {
                    lp_data: buf.as_mut_ptr().cast::<u8>(),
                    dw_buffer_length: byte_len,
                    ..WaveHdr::default()
                });
                let rc1 = unsafe { prepare(hwi, &mut *hdr, hdr_size) };
                let rc2 = unsafe { add_buffer(hwi, &mut *hdr, hdr_size) };
                if rc1 != 0 || rc2 != 0 {
                    unsafe {
                        reset(hwi);
                        for mut h in hdrs {
                            unprepare(hwi, &mut *h, hdr_size);
                        }
                        if (hdr.dw_flags & WHDR_PREPARED) != 0 {
                            unprepare(hwi, &mut *hdr, hdr_size);
                        }
                        close(hwi);
                        CloseHandle(event);
                    }
                    return Err(format!("waveIn buffer init failed ({rc1}/{rc2})"));
                }
                buffers.push(buf);
                hdrs.push(hdr);
            }

            let rc = unsafe { start(hwi) };
            if rc != 0 {
                unsafe {
                    reset(hwi);
                    for mut h in hdrs {
                        unprepare(hwi, &mut *h, hdr_size);
                    }
                    close(hwi);
                    CloseHandle(event);
                }
                return Err(format!("waveInStart failed ({rc})"));
            }

            Ok(Self {
                _lib: lib,
                hwi,
                event,
                buffers,
                hdrs,
                cursor: 0,
                add_buffer,
                reset,
                unprepare,
                close,
            })
        }
    }

    impl Drop for WinMmCapture {
        fn drop(&mut self) {
            let hdr_size = core::mem::size_of::<WaveHdr>() as u32;
            unsafe {
                (self.reset)(self.hwi);
                for h in &mut self.hdrs {
                    if (h.dw_flags & WHDR_PREPARED) != 0 {
                        (self.unprepare)(self.hwi, &mut **h, hdr_size);
                    }
                }
                (self.close)(self.hwi);
                CloseHandle(self.event);
            }
        }
    }

    impl AudioCaptureStream for WinMmCapture {
        fn read_frame(&mut self, out: &mut [f32; FRAME_SAMPLES]) -> Result<(), String> {
            let hdr_size = core::mem::size_of::<WaveHdr>() as u32;
            let idx = self.cursor;
            while (unsafe { core::ptr::read_volatile(&self.hdrs[idx].dw_flags) } & WHDR_DONE) == 0 {
                let wait = unsafe { WaitForSingleObject(self.event, 500) };
                if wait != WAIT_OBJECT_0
                    && (unsafe { core::ptr::read_volatile(&self.hdrs[idx].dw_flags) } & WHDR_DONE) == 0
                {
                    return Err("WinMM capture timeout".to_owned());
                }
            }
            for (dst, &src) in out.iter_mut().zip(self.buffers[idx].iter()) {
                *dst = f32::from(src) / 32768.0;
            }
            self.hdrs[idx].dw_bytes_recorded = 0;
            self.hdrs[idx].dw_flags &= !WHDR_DONE;
            let rc = unsafe { (self.add_buffer)(self.hwi, &mut *self.hdrs[idx], hdr_size) };
            if rc != 0 {
                return Err(format!("waveInAddBuffer failed ({rc})"));
            }
            self.cursor = (idx + 1) % BUFFER_COUNT;
            Ok(())
        }
    }

    struct WinMmPlayback {
        _lib: WinMmLib,
        hwo: *mut c_void,
        event: *mut c_void,
        buffers: Vec<Box<[i16; FRAME_SAMPLES * 2]>>,
        hdrs: Vec<Box<WaveHdr>>,
        cursor: usize,
        write: WaveOutHdrFn,
        reset: WaveOutCtrlFn,
        unprepare: WaveOutHdrFn,
        close: WaveOutCtrlFn,
    }

    unsafe impl Send for WinMmPlayback {}

    impl WinMmPlayback {
        fn open() -> Result<Self, String> {
            let lib = WinMmLib::open()?;
            let out_open: WaveOutOpenFn = lib.symbol(c"waveOutOpen")?;
            let prepare: WaveOutHdrFn = lib.symbol(c"waveOutPrepareHeader")?;
            let write: WaveOutHdrFn = lib.symbol(c"waveOutWrite")?;
            let reset: WaveOutCtrlFn = lib.symbol(c"waveOutReset")?;
            let unprepare: WaveOutHdrFn = lib.symbol(c"waveOutUnprepareHeader")?;
            let close: WaveOutCtrlFn = lib.symbol(c"waveOutClose")?;

            let event = unsafe { CreateEventW(core::ptr::null(), 0, 0, core::ptr::null()) };
            if event.is_null() {
                return Err("CreateEventW failed".to_owned());
            }

            let fmt = pcm_format(2);
            let mut hwo: *mut c_void = core::ptr::null_mut();
            let rc = unsafe { out_open(&mut hwo, WAVE_MAPPER, &fmt, event as usize, 0, CALLBACK_EVENT) };
            if rc != 0 || hwo.is_null() {
                unsafe {
                    CloseHandle(event);
                }
                return Err(format!("waveOutOpen failed ({rc})"));
            }

            let hdr_size = core::mem::size_of::<WaveHdr>() as u32;
            let byte_len = (FRAME_SAMPLES * 2 * 2) as u32;
            let mut buffers: Vec<Box<[i16; FRAME_SAMPLES * 2]>> = Vec::with_capacity(BUFFER_COUNT);
            let mut hdrs: Vec<Box<WaveHdr>> = Vec::with_capacity(BUFFER_COUNT);
            for _ in 0..BUFFER_COUNT {
                let mut buf = Box::new([0i16; FRAME_SAMPLES * 2]);
                let mut hdr = Box::new(WaveHdr {
                    lp_data: buf.as_mut_ptr().cast::<u8>(),
                    dw_buffer_length: byte_len,
                    dw_flags: WHDR_DONE,
                    ..WaveHdr::default()
                });
                let rc1 = unsafe { prepare(hwo, &mut *hdr, hdr_size) };
                if rc1 != 0 {
                    unsafe {
                        reset(hwo);
                        for mut h in hdrs {
                            unprepare(hwo, &mut *h, hdr_size);
                        }
                        close(hwo);
                        CloseHandle(event);
                    }
                    return Err(format!("waveOutPrepareHeader failed ({rc1})"));
                }
                hdr.dw_flags |= WHDR_DONE;
                buffers.push(buf);
                hdrs.push(hdr);
            }

            Ok(Self {
                _lib: lib,
                hwo,
                event,
                buffers,
                hdrs,
                cursor: 0,
                write,
                reset,
                unprepare,
                close,
            })
        }
    }

    impl Drop for WinMmPlayback {
        fn drop(&mut self) {
            let hdr_size = core::mem::size_of::<WaveHdr>() as u32;
            unsafe {
                (self.reset)(self.hwo);
                for h in &mut self.hdrs {
                    if (h.dw_flags & WHDR_PREPARED) != 0 {
                        (self.unprepare)(self.hwo, &mut **h, hdr_size);
                    }
                }
                (self.close)(self.hwo);
                CloseHandle(self.event);
            }
        }
    }

    impl AudioPlaybackStream for WinMmPlayback {
        fn write_frame(&mut self, stereo: &[f32; FRAME_SAMPLES * 2]) -> Result<(), String> {
            let hdr_size = core::mem::size_of::<WaveHdr>() as u32;
            let idx = self.cursor;
            while (unsafe { core::ptr::read_volatile(&self.hdrs[idx].dw_flags) } & WHDR_DONE) == 0 {
                let wait = unsafe { WaitForSingleObject(self.event, 500) };
                if wait != WAIT_OBJECT_0
                    && (unsafe { core::ptr::read_volatile(&self.hdrs[idx].dw_flags) } & WHDR_DONE) == 0
                {
                    return Err("WinMM playback timeout".to_owned());
                }
            }
            for (dst, &src) in self.buffers[idx].iter_mut().zip(stereo.iter()) {
                *dst = (src.clamp(-1.0, 1.0) * 32767.0) as i16;
            }
            self.hdrs[idx].dw_flags &= !WHDR_DONE;
            let rc = unsafe { (self.write)(self.hwo, &mut *self.hdrs[idx], hdr_size) };
            if rc != 0 {
                return Err(format!("waveOutWrite failed ({rc})"));
            }
            self.cursor = (idx + 1) % BUFFER_COUNT;
            Ok(())
        }
    }

    pub fn open_capture() -> Result<(Box<dyn AudioCaptureStream>, &'static str), String> {
        Ok((Box::new(WinMmCapture::open()?), "WinMM"))
    }

    pub fn open_playback() -> Result<(Box<dyn AudioPlaybackStream>, &'static str), String> {
        Ok((Box::new(WinMmPlayback::open()?), "WinMM"))
    }
}

pub fn open_capture_stream() -> Result<(Box<dyn AudioCaptureStream>, &'static str), String> {
    #[cfg(target_os = "linux")]
    {
        linux_imp::open_capture()
    }
    #[cfg(target_os = "windows")]
    {
        win_imp::open_capture()
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        Err("Native audio backend not implemented for this OS".to_owned())
    }
}

pub fn open_push_speaker_engine() -> Result<(Box<dyn PushSpeakerEngine>, &'static str), String> {
    #[cfg(target_os = "linux")]
    {
        linux_imp::open_push_speaker()
    }
    #[cfg(not(target_os = "linux"))]
    {
        Err("OpenAL push playback not used on this OS".to_owned())
    }
}

pub fn open_playback_stream() -> Result<(Box<dyn AudioPlaybackStream>, &'static str), String> {
    #[cfg(target_os = "linux")]
    {
        linux_imp::open_playback()
    }
    #[cfg(target_os = "windows")]
    {
        win_imp::open_playback()
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        Err("Native audio backend not implemented for this OS".to_owned())
    }
}
