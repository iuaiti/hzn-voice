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

#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
mod linux_imp {
    use super::{AudioCaptureStream, AudioPlaybackStream, FRAME_SAMPLES, SAMPLE_RATE};
    use core::ffi::{CStr, c_char, c_int, c_long, c_uint, c_ulong, c_void};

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

    pub fn open_capture() -> Result<(Box<dyn AudioCaptureStream>, &'static str), String> {
        match PulseStream::open(true) {
            Ok(s) => Ok((Box::new(s), "PulseAudio")),
            Err(pa_err) => match AlsaStream::open(true) {
                Ok(s) => Ok((Box::new(s), "ALSA")),
                Err(alsa_err) => Err(format!("{pa_err}; {alsa_err}")),
            },
        }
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
