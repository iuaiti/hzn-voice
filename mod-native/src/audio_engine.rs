//! Simple-Voice-Chat-faithful 48 kHz audio engine:
//! - Capture via OpenAL (`ALMicrophone`) / PulseAudio / ALSA / WinMM
//! - Linear sliding peak limiter (`VolumeManager`, 50-frame window, zero `tanh` distortion)
//! - Peak dBFS VAD (`AudioUtils.getHighestAudioLevel`) + PTT gating
//! - Native `libopus` (with in-band FEC + `OPUS_RESET_STATE`) and `rusty-opus` fallback
//! - Sequence-ordered `AudioPacketBuffer` + FEC/PLC decoding
//! - Push-driven per-channel OpenAL playback (32-buffer ring, 5-frame silence pre-fill)
//!   with smooth fallback stream mixer on Windows / non-OpenAL systems
//! - Direct Mic Test (`MicTestButton`) without double-clock loopback jitter

use crate::audio_backend::{
    FRAME_SAMPLES, PushSpeakerEngine, open_capture_stream, open_playback_stream,
    open_push_speaker_engine,
};
use crate::dsp::MicrophoneDsp;
use crate::opus_codec::{VoiceOpusDecoder, VoiceOpusEncoder};
use crate::spatial::{ListenerPose, Vec3, compute_distance_attenuation, compute_stereo_pan_gains};
use crate::svc_packets::SvcCodecMode;
use crate::wire::format_uuid;
use core::f32::consts::FRAC_1_SQRT_2;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const VAD_HANGOVER_FRAMES: u8 = 13; // ~260 ms at 20 ms/frame
const PACKET_BUFFER_THRESHOLD: usize = 2;
const OUTPUT_BUFFER_SIZE: usize = 5; // 100 ms, matching SVC outputBufferSize
const FALLBACK_MAX_PCM_QUEUE: usize = 16;
const CHANNEL_IDLE_EVICT: Duration = Duration::from_secs(30);
const TALKING_HOLD: Duration = Duration::from_millis(450);
const PLAYBACK_IDLE_WAIT: Duration = Duration::from_millis(25);
const MIC_TEST_CHANNEL_ID: u128 = u128::MAX;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActivationMode {
    Vad,
    Ptt,
}

impl ActivationMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Vad => "vad",
            Self::Ptt => "ptt",
        }
    }
}

#[derive(Clone, Debug)]
pub struct ControlSnapshot {
    pub activation_mode: ActivationMode,
    pub ptt_active: bool,
    pub whispering: bool,
    pub muted: bool,
    pub deafened: bool,
    pub disabled: bool,
    pub mic_test: bool,
    pub vad_threshold_db: f32,
    pub mic_gain: f32,
    pub noise_suppression: bool,
    pub codec_mode: SvcCodecMode,
    pub default_voice_distance: f32,
}

impl Default for ControlSnapshot {
    fn default() -> Self {
        Self {
            activation_mode: ActivationMode::Vad,
            ptt_active: false,
            whispering: false,
            muted: false,
            deafened: false,
            disabled: false,
            mic_test: false,
            vad_threshold_db: -45.0,
            mic_gain: 1.0,
            noise_suppression: true,
            codec_mode: SvcCodecMode::Voip,
            default_voice_distance: 48.0,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct SpatialSnapshot {
    pub listener: Option<ListenerPose>,
    pub players: HashMap<u128, Vec3>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SoundKind {
    Player { distance: f32, whispering: bool },
    Group,
    Location { pos: Vec3, distance: f32 },
}

#[derive(Clone, Debug)]
pub struct IncomingAudioFrame {
    pub channel_id: u128,
    pub sender_uuid: u128,
    pub opus_data: Vec<u8>,
    pub sequence: i64,
    pub kind: SoundKind,
}

#[derive(Clone, Debug)]
pub struct AudioTelemetry {
    pub transmitting: bool,
    pub whispering: bool,
    pub mic_level_db: f32,
    pub talking_uuids: Vec<String>,
    pub whispering_uuids: Vec<String>,
    pub backend_name: String,
    pub last_audio_error: Option<String>,
}

impl Default for AudioTelemetry {
    fn default() -> Self {
        Self {
            transmitting: false,
            whispering: false,
            mic_level_db: -96.0,
            talking_uuids: Vec::new(),
            whispering_uuids: Vec::new(),
            backend_name: "Native".to_owned(),
            last_audio_error: None,
        }
    }
}

pub type MicPacketFn = Arc<dyn Fn(&[u8], bool) + Send + Sync>;
pub type StopTalkingFn = Arc<dyn Fn() + Send + Sync>;

/// Direct port of Simple Voice Chat's `VolumeManager`:
/// tracks the maximum non-clipping linear multiplier over the last 50 frames (1 second)
/// so voice gain is applied linearly with zero harmonic distortion or clipping.
pub struct VolumeManager {
    max_volumes: [f32; 50],
    index: usize,
}

impl Default for VolumeManager {
    fn default() -> Self {
        Self::new()
    }
}

impl VolumeManager {
    pub fn new() -> Self {
        Self {
            max_volumes: [-1.0; 50],
            index: 0,
        }
    }

    pub fn adjust_volume(&mut self, audio: &mut [f32], requested_gain: f32) {
        let max_multiplier = requested_gain.clamp(0.0, 4.0);
        let mut peak = 0.0f32;
        for &s in audio.iter() {
            if s.is_finite() {
                let a = s.abs();
                if a > peak {
                    peak = a;
                }
            }
        }
        let frame_max = if peak <= 1e-6 {
            max_multiplier
        } else {
            max_multiplier.min(0.9999 / peak)
        };
        self.max_volumes[self.index] = frame_max;
        self.index = (self.index + 1) % self.max_volumes.len();

        let mut min_mul = -1.0f32;
        for &m in &self.max_volumes {
            if m < 0.0 {
                continue;
            }
            if min_mul < 0.0 || m < min_mul {
                min_mul = m;
            }
        }
        let effective = if min_mul < 0.0 {
            max_multiplier
        } else {
            min_mul.min(max_multiplier)
        };

        for s in audio.iter_mut() {
            let v = if s.is_finite() { *s * effective } else { 0.0 };
            *s = v.clamp(-1.0, 1.0);
        }
    }
}

/// 2nd-order Butterworth high-pass filter at 80 Hz (`48 kHz`) in `f64` Direct Form II Transposed.
/// Optional (off by default); removes DC offset & 50/60 Hz AC mains hum when enabled.
pub struct HighPass80Hz {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    z1: f64,
    z2: f64,
}

impl Default for HighPass80Hz {
    fn default() -> Self {
        Self::new()
    }
}

impl HighPass80Hz {
    pub fn new() -> Self {
        let k = (core::f64::consts::PI * 80.0 / 48_000.0).tan();
        let sqrt2 = core::f64::consts::SQRT_2;
        let k2 = k * k;
        let norm = 1.0 / (1.0 + sqrt2 * k + k2);
        Self {
            b0: norm,
            b1: -2.0 * norm,
            b2: norm,
            a1: 2.0 * (k2 - 1.0) * norm,
            a2: (1.0 - sqrt2 * k + k2) * norm,
            z1: 0.0,
            z2: 0.0,
        }
    }

    pub fn process_in_place(&mut self, samples: &mut [f32]) {
        for s in samples.iter_mut() {
            let x = if s.is_finite() { f64::from(*s) } else { 0.0 };
            let y = self.b0 * x + self.z1;
            self.z1 = self.b1 * x - self.a1 * y + self.z2;
            self.z2 = self.b2 * x - self.a2 * y;
            *s = y as f32;
        }
    }
}

/// Peak dBFS matching Simple Voice Chat's `AudioUtils.getHighestAudioLevel`.
pub fn compute_peak_dbfs(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return -96.0;
    }
    let mut peak = 0.0f32;
    for &s in samples {
        if s.is_finite() {
            let a = s.abs();
            if a > peak {
                peak = a;
            }
        }
    }
    if peak <= 1e-6 {
        -96.0
    } else {
        (20.0 * peak.log10()).clamp(-96.0, 0.0)
    }
}

pub fn vad_gate_step(db: f32, threshold_db: f32, hangover: &mut u8) -> bool {
    if db >= threshold_db {
        *hangover = VAD_HANGOVER_FRAMES;
        true
    } else if *hangover > 0 {
        *hangover -= 1;
        true
    } else {
        false
    }
}

/// Direct port of Simple Voice Chat's `AudioPacketBuffer`:
/// delivers in-order packets with zero added delay and sorts out-of-order packets
/// up to `threshold` before flushing.
struct AudioPacketBuffer {
    threshold: usize,
    buffer: Vec<IncomingAudioFrame>,
    last_seq: Option<i64>,
    flushing: bool,
}

impl AudioPacketBuffer {
    fn new(threshold: usize) -> Self {
        Self {
            threshold,
            buffer: Vec::with_capacity(threshold + 2),
            last_seq: None,
            flushing: false,
        }
    }

    fn push_and_drain(&mut self, packet: IncomingAudioFrame, out: &mut Vec<IncomingAudioFrame>) {
        if self.threshold == 0 {
            self.last_seq = Some(packet.sequence);
            out.push(packet);
            return;
        }

        let in_order = match self.last_seq {
            None => true,
            Some(prev) => packet.sequence == prev + 1,
        };
        if in_order && self.buffer.is_empty() && !self.flushing {
            self.last_seq = Some(packet.sequence);
            out.push(packet);
            return;
        }

        if packet.opus_data.is_empty() {
            self.flushing = true;
        }
        self.buffer.push(packet);
        self.buffer.sort_by_key(|p| p.sequence);

        loop {
            let pop_next = if self.flushing {
                if self.buffer.is_empty() {
                    self.flushing = false;
                    false
                } else {
                    true
                }
            } else if self.buffer.len() > self.threshold {
                true
            } else if let Some(first) = self.buffer.first() {
                match self.last_seq {
                    None => true,
                    Some(prev) => first.sequence <= prev + 1,
                }
            } else {
                false
            };

            if !pop_next {
                break;
            }
            let next = self.buffer.remove(0);
            self.last_seq = Some(next.sequence);
            out.push(next);
        }
    }

    fn clear(&mut self) {
        self.buffer.clear();
        self.last_seq = None;
        self.flushing = false;
    }
}

/// Per-channel Opus decoder + sequence tracker matching Simple Voice Chat's `AudioChannel`.
struct DecodedChannel {
    sender_uuid: u128,
    decoder: VoiceOpusDecoder,
    packet_buffer: AudioPacketBuffer,
    last_seq: Option<i64>,
    last_packet_at: Instant,
}

impl DecodedChannel {
    fn new(sender_uuid: u128) -> Result<Self, String> {
        Ok(Self {
            sender_uuid,
            decoder: VoiceOpusDecoder::new()?,
            packet_buffer: AudioPacketBuffer::new(PACKET_BUFFER_THRESHOLD),
            last_seq: None,
            last_packet_at: Instant::now(),
        })
    }

    /// Feeds one incoming UDP packet and appends 0..=(OUTPUT_BUFFER_SIZE+1) decoded
    /// mono frames (with FEC / PLC compensation matching `AudioChannel.run()`).
    fn process_packet(
        &mut self,
        frame: IncomingAudioFrame,
        decoded_out: &mut Vec<([f32; FRAME_SAMPLES], SoundKind, bool)>,
    ) {
        self.last_packet_at = Instant::now();
        let mut ready = Vec::new();
        self.packet_buffer.push_and_drain(frame, &mut ready);

        for pkt in ready {
            if let Some(prev) = self.last_seq
                && pkt.sequence <= prev
            {
                continue;
            }

            if pkt.opus_data.is_empty() {
                self.last_seq = None;
                self.packet_buffer.clear();
                self.decoder.reset_state();
                continue;
            }

            let mut compensate = 0usize;
            if let Some(prev) = self.last_seq {
                let diff = pkt.sequence - (prev + 1);
                if diff > OUTPUT_BUFFER_SIZE as i64 {
                    self.decoder.reset_state();
                } else if diff > 0 {
                    compensate = diff as usize;
                }
            }
            self.last_seq = Some(pkt.sequence);

            if compensate > 0 {
                // Multi-packet gap: PLC for earlier missing frames, then in-band FEC for the
                // frame immediately preceding `pkt` (matching opus4j `decode(input, frames)`).
                for _ in 0..compensate.saturating_sub(1) {
                    let mut mono = [0.0f32; FRAME_SAMPLES];
                    if self.decoder.decode(&[], FRAME_SAMPLES, &mut mono).is_ok() {
                        decoded_out.push((mono, pkt.kind, false));
                    }
                }
                let mut fec_mono = [0.0f32; FRAME_SAMPLES];
                if self
                    .decoder
                    .decode_fec(&pkt.opus_data, FRAME_SAMPLES, &mut fec_mono)
                    .is_ok()
                {
                    decoded_out.push((fec_mono, pkt.kind, false));
                }
            }

            let mut mono = [0.0f32; FRAME_SAMPLES];
            if self
                .decoder
                .decode(&pkt.opus_data, FRAME_SAMPLES, &mut mono)
                .is_ok()
            {
                decoded_out.push((mono, pkt.kind, true));
            }
        }
    }
}

enum PlaybackCmd {
    Incoming(IncomingAudioFrame),
    MicTest(Box<[f32; FRAME_SAMPLES]>),
    StopMicTest,
    ClearAll,
    Wake,
}

struct PlaybackMailbox {
    queue: VecDeque<PlaybackCmd>,
}

struct SharedAudioState {
    control: ControlSnapshot,
    spatial: SpatialSnapshot,
    talking_until: HashMap<u128, Instant>,
    talking_whisper: HashMap<u128, bool>,
    transmitting: bool,
    whispering: bool,
    mic_level_db: f32,
    capture_backend: Option<&'static str>,
    playback_backend: Option<&'static str>,
    codec_backend: Option<&'static str>,
    last_audio_error: Option<String>,
}

impl Default for SharedAudioState {
    fn default() -> Self {
        Self {
            control: ControlSnapshot::default(),
            spatial: SpatialSnapshot::default(),
            talking_until: HashMap::new(),
            talking_whisper: HashMap::new(),
            transmitting: false,
            whispering: false,
            mic_level_db: -96.0,
            capture_backend: None,
            playback_backend: None,
            codec_backend: None,
            last_audio_error: None,
        }
    }
}

struct AudioWorkers {
    stop_flag: Arc<AtomicBool>,
    capture_thread: Option<JoinHandle<()>>,
    playback_thread: Option<JoinHandle<()>>,
}

impl Default for AudioWorkers {
    fn default() -> Self {
        Self {
            stop_flag: Arc::new(AtomicBool::new(false)),
            capture_thread: None,
            playback_thread: None,
        }
    }
}

pub struct AudioEngine {
    shared: Arc<Mutex<SharedAudioState>>,
    mailbox: Arc<(Mutex<PlaybackMailbox>, Condvar)>,
    workers: Mutex<AudioWorkers>,
}

impl Default for AudioEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioEngine {
    pub fn new() -> Self {
        Self {
            shared: Arc::new(Mutex::new(SharedAudioState::default())),
            mailbox: Arc::new((
                Mutex::new(PlaybackMailbox {
                    queue: VecDeque::with_capacity(64),
                }),
                Condvar::new(),
            )),
            workers: Mutex::new(AudioWorkers::default()),
        }
    }

    fn send_playback_cmd(&self, cmd: PlaybackCmd) {
        let (lock, cv) = &*self.mailbox;
        if let Ok(mut mb) = lock.lock() {
            if mb.queue.len() >= 256 {
                mb.queue.pop_front();
            }
            mb.queue.push_back(cmd);
            cv.notify_one();
        }
    }

    pub fn start(&self, on_mic_packet: MicPacketFn, on_stop_talking: StopTalkingFn) {
        self.stop();
        let stop = Arc::new(AtomicBool::new(false));

        let shared_cap = Arc::clone(&self.shared);
        let mailbox_cap = Arc::clone(&self.mailbox);
        let stop_cap = Arc::clone(&stop);
        let cap_handle = std::thread::Builder::new()
            .name("hzn-voice-capture".to_owned())
            .spawn(move || {
                run_capture_loop(shared_cap, mailbox_cap, stop_cap, on_mic_packet, on_stop_talking)
            })
            .ok();

        let shared_play = Arc::clone(&self.shared);
        let mailbox_play = Arc::clone(&self.mailbox);
        let stop_play = Arc::clone(&stop);
        let play_handle = std::thread::Builder::new()
            .name("hzn-voice-playback".to_owned())
            .spawn(move || run_playback_loop(shared_play, mailbox_play, stop_play))
            .ok();

        if let Ok(mut w) = self.workers.lock() {
            w.stop_flag = stop;
            w.capture_thread = cap_handle;
            w.playback_thread = play_handle;
        }
    }

    pub fn stop(&self) {
        let (cap, play) = if let Ok(mut w) = self.workers.lock() {
            w.stop_flag.store(true, Ordering::Release);
            (w.capture_thread.take(), w.playback_thread.take())
        } else {
            (None, None)
        };
        self.send_playback_cmd(PlaybackCmd::Wake);
        if let Some(h) = cap {
            let _ = h.join();
        }
        if let Some(h) = play {
            let _ = h.join();
        }
        if let Ok(mut mb) = self.mailbox.0.lock() {
            mb.queue.clear();
        }
        if let Ok(mut st) = self.shared.lock() {
            st.talking_until.clear();
            st.talking_whisper.clear();
            st.transmitting = false;
            st.whispering = false;
            st.mic_level_db = -96.0;
        }
    }

    pub fn update_control(&self, ctrl: ControlSnapshot) {
        if let Ok(mut st) = self.shared.lock() {
            st.control = ctrl;
        }
    }

    pub fn update_spatial(&self, spatial: SpatialSnapshot) {
        if let Ok(mut st) = self.shared.lock() {
            st.spatial = spatial;
        }
    }

    pub fn push_incoming(&self, frame: IncomingAudioFrame) {
        if let Ok(mut st) = self.shared.lock() {
            if st.control.deafened || st.control.disabled {
                return;
            }
            if !frame.opus_data.is_empty() {
                st.talking_until
                    .insert(frame.sender_uuid, Instant::now() + TALKING_HOLD);
                st.talking_whisper.insert(
                    frame.sender_uuid,
                    matches!(frame.kind, SoundKind::Player { whispering: true, .. }),
                );
            }
        }
        self.send_playback_cmd(PlaybackCmd::Incoming(frame));
    }

    pub fn clear_channels(&self) {
        if let Ok(mut st) = self.shared.lock() {
            st.talking_until.clear();
            st.talking_whisper.clear();
        }
        self.send_playback_cmd(PlaybackCmd::ClearAll);
    }

    pub fn get_telemetry(&self) -> AudioTelemetry {
        let Ok(mut st) = self.shared.lock() else {
            return AudioTelemetry::default();
        };
        let now = Instant::now();
        st.talking_until.retain(|_, until| *until > now);
        let active_keys: Vec<u128> = st.talking_until.keys().copied().collect();
        st.talking_whisper.retain(|u, _| active_keys.contains(u));

        let mut talking_uuids: Vec<String> =
            active_keys.iter().map(|&u| format_uuid(u)).collect();
        talking_uuids.sort();

        let mut whispering_uuids: Vec<String> = active_keys
            .iter()
            .filter(|u| st.talking_whisper.get(u).copied().unwrap_or(false))
            .map(|&u| format_uuid(u))
            .collect();
        whispering_uuids.sort();

        let audio_name = match (st.capture_backend, st.playback_backend) {
            (Some(c), Some(p)) if c == p => c.to_owned(),
            (Some(c), Some(p)) => format!("{c}/{p}"),
            (Some(c), None) => c.to_owned(),
            (None, Some(p)) => p.to_owned(),
            (None, None) => "Native".to_owned(),
        };
        let backend_name = match st.codec_backend {
            Some(codec) => format!("{audio_name}/{codec}"),
            None => audio_name,
        };

        AudioTelemetry {
            transmitting: st.transmitting,
            whispering: st.whispering,
            mic_level_db: st.mic_level_db,
            talking_uuids,
            whispering_uuids,
            backend_name,
            last_audio_error: st.last_audio_error.clone(),
        }
    }
}

impl Drop for AudioEngine {
    fn drop(&mut self) {
        self.stop();
    }
}

fn sleep_interruptible(stop: &AtomicBool, total: Duration) {
    let mut waited = Duration::ZERO;
    while waited < total && !stop.load(Ordering::Acquire) {
        let step = (total - waited).min(Duration::from_millis(50));
        std::thread::sleep(step);
        waited += step;
    }
}

fn push_mailbox(mailbox: &(Mutex<PlaybackMailbox>, Condvar), cmd: PlaybackCmd) {
    if let Ok(mut mb) = mailbox.0.lock() {
        if mb.queue.len() >= 256 {
            mb.queue.pop_front();
        }
        mb.queue.push_back(cmd);
        mailbox.1.notify_one();
    }
}

fn run_capture_loop(
    shared: Arc<Mutex<SharedAudioState>>,
    mailbox: Arc<(Mutex<PlaybackMailbox>, Condvar)>,
    stop: Arc<AtomicBool>,
    on_mic_packet: MicPacketFn,
    on_stop_talking: StopTalkingFn,
) {
    let mut active_mode = SvcCodecMode::Voip;
    let mut encoder = match VoiceOpusEncoder::new(active_mode) {
        Ok(e) => {
            if let Ok(mut st) = shared.lock() {
                st.codec_backend = Some(e.backend_name());
            }
            e
        }
        Err(err) => {
            if let Ok(mut st) = shared.lock() {
                st.last_audio_error = Some(format!("OpusEncoder init failed: {err}"));
            }
            return;
        }
    };

    let mut dsp = MicrophoneDsp::new();
    let mut volume_manager = VolumeManager::new();
    let mut stream_opt = None;
    let mut raw = [0.0f32; FRAME_SAMPLES];
    let mut processed = [0.0f32; FRAME_SAMPLES];
    let mut opus_out = [0u8; 1275];
    let mut vad_hangover = 0u8;
    let mut was_transmitting = false;
    let mut was_mic_test = false;

    while !stop.load(Ordering::Acquire) {
        if stream_opt.is_none() {
            match open_capture_stream() {
                Ok((stream, backend_name)) => {
                    if let Ok(mut st) = shared.lock() {
                        st.capture_backend = Some(backend_name);
                        if st
                            .last_audio_error
                            .as_deref()
                            .is_some_and(|e| e.starts_with("Mic "))
                        {
                            st.last_audio_error = None;
                        }
                    }
                    stream_opt = Some(stream);
                }
                Err(err) => {
                    if let Ok(mut st) = shared.lock() {
                        st.last_audio_error = Some(format!("Mic unavailable: {err}"));
                    }
                    sleep_interruptible(&stop, Duration::from_secs(3));
                    continue;
                }
            }
        }

        let Some(stream) = stream_opt.as_mut() else {
            continue;
        };
        if let Err(err) = stream.read_frame(&mut raw) {
            stream_opt = None;
            if let Ok(mut st) = shared.lock() {
                st.transmitting = false;
                st.whispering = false;
                st.last_audio_error = Some(format!("Mic stream reset: {err}"));
            }
            sleep_interruptible(&stop, Duration::from_secs(2));
            continue;
        }

        let ctrl = if let Ok(st) = shared.lock() {
            st.control.clone()
        } else {
            ControlSnapshot::default()
        };

        if ctrl.codec_mode != active_mode
            && let Ok(e) = VoiceOpusEncoder::new(ctrl.codec_mode)
        {
            encoder = e;
            active_mode = ctrl.codec_mode;
        }

        // 1. Simple-Voice-Chat-style preprocessing (`MicrophoneProcessor.java`):
        //    - Denoiser (RNNoise if available, else built-in 512-pt STFT Wiener suppressor)
        //      returns `speech_prob` in [0, 1] and removes stationary analog hiss/hum.
        //    - SpeexDSP AGC (when available & enabled) levels voice to -5 dBFS without
        //      boosting background noise (`speech_prob >= 0.95`).
        //    - `VolumeManager` applies user `mic_gain` linearly with zero `tanh` distortion.
        processed.copy_from_slice(&raw);
        let speech_prob = dsp.denoise(&mut processed, ctrl.noise_suppression);
        let should_adjust_gain = !ctrl.muted || ctrl.mic_test;
        if ctrl.noise_suppression && dsp.has_agc() {
            dsp.apply_agc(&mut processed, speech_prob, should_adjust_gain);
            if (ctrl.mic_gain - 1.0).abs() >= 0.01 {
                volume_manager.adjust_volume(&mut processed, ctrl.mic_gain);
            }
        } else {
            volume_manager.adjust_volume(&mut processed, ctrl.mic_gain);
        }

        // 2. Peak dBFS matching Simple Voice Chat's `AudioUtils.getHighestAudioLevel`.
        let db = if ctrl.disabled || (ctrl.muted && !ctrl.mic_test) {
            -96.0
        } else {
            compute_peak_dbfs(&processed)
        };

        let mic_active = if ctrl.disabled || ctrl.deafened || (ctrl.muted && !ctrl.mic_test) {
            vad_hangover = 0;
            false
        } else if ctrl.activation_mode == ActivationMode::Ptt {
            vad_hangover = 0;
            ctrl.ptt_active
        } else if ctrl.noise_suppression {
            // Match `VoiceMicrophoneProcessor.java`: speech probability gate (>= 0.50)
            // so stationary analog mic hiss never holds VAD open.
            let speech_detected = if dsp.is_rnnoise() {
                speech_prob >= 0.50
            } else {
                speech_prob >= 0.50 && db >= ctrl.vad_threshold_db
            };
            if speech_detected {
                vad_hangover = VAD_HANGOVER_FRAMES;
                true
            } else if vad_hangover > 0 {
                vad_hangover -= 1;
                true
            } else {
                false
            }
        } else {
            vad_gate_step(db, ctrl.vad_threshold_db, &mut vad_hangover)
        };

        let should_mic_test = ctrl.mic_test && mic_active;
        let should_send_server = !ctrl.mic_test && mic_active;

        if !ctrl.mic_test && was_mic_test {
            push_mailbox(&mailbox, PlaybackCmd::StopMicTest);
        }

        if should_mic_test {
            // Direct playback matching Simple Voice Chat's `MicTestButton`:
            // no extra Opus double-encoding or loopback clock drift.
            push_mailbox(&mailbox, PlaybackCmd::MicTest(Box::new(processed)));
        }

        if should_send_server
            && let Ok(n) = encoder.encode(&processed, FRAME_SAMPLES, &mut opus_out)
        {
            on_mic_packet(&opus_out[..n], ctrl.whispering);
        }

        if !should_send_server && was_transmitting {
            on_stop_talking();
            encoder.reset_state();
        }

        was_transmitting = should_send_server;
        was_mic_test = ctrl.mic_test;

        if let Ok(mut st) = shared.lock() {
            st.transmitting = should_send_server;
            st.whispering = should_send_server && ctrl.whispering;
            st.mic_level_db = db;
        }
    }

    if was_transmitting {
        on_stop_talking();
    }
}

fn compute_stereo_gains(
    kind: SoundKind,
    sender_uuid: u128,
    default_dist: f32,
    listener: Option<ListenerPose>,
    players: &HashMap<u128, Vec3>,
) -> [f32; 2] {
    match kind {
        SoundKind::Group => [FRAC_1_SQRT_2, FRAC_1_SQRT_2],
        SoundKind::Player {
            distance,
            whispering,
        } => {
            let base = if distance > 0.0 {
                distance
            } else {
                default_dist
            };
            let max_d = if whispering { base * 0.5 } else { base };
            if let (Some(l), Some(&src)) = (listener, players.get(&sender_uuid)) {
                let atten = compute_distance_attenuation(l.pos(), src, max_d);
                let [gl, gr] = compute_stereo_pan_gains(l, src);
                [atten * gl, atten * gr]
            } else {
                [FRAC_1_SQRT_2, FRAC_1_SQRT_2]
            }
        }
        SoundKind::Location { pos, distance } => {
            let max_d = if distance > 0.0 {
                distance
            } else {
                default_dist
            };
            if let Some(l) = listener {
                let atten = compute_distance_attenuation(l.pos(), pos, max_d);
                let [gl, gr] = compute_stereo_pan_gains(l, pos);
                [atten * gl, atten * gr]
            } else {
                [FRAC_1_SQRT_2, FRAC_1_SQRT_2]
            }
        }
    }
}

fn run_playback_loop(
    shared: Arc<Mutex<SharedAudioState>>,
    mailbox: Arc<(Mutex<PlaybackMailbox>, Condvar)>,
    stop: Arc<AtomicBool>,
) {
    // Prefer push-driven OpenAL per-channel speaker engine (identical to Simple Voice Chat).
    if let Ok((mut engine, backend_name)) = open_push_speaker_engine() {
        if let Ok(mut st) = shared.lock() {
            st.playback_backend = Some(backend_name);
        }
        run_openal_push_playback(shared, mailbox, stop, &mut *engine);
        return;
    }

    // Fallback: continuous stream mixer (Windows WinMM or Linux without libopenal.so.1).
    run_stream_fallback_playback(shared, mailbox, stop);
}

fn run_openal_push_playback(
    shared: Arc<Mutex<SharedAudioState>>,
    mailbox: Arc<(Mutex<PlaybackMailbox>, Condvar)>,
    stop: Arc<AtomicBool>,
    engine: &mut dyn PushSpeakerEngine,
) {
    let mut channels: HashMap<u128, DecodedChannel> = HashMap::new();
    let mut decoded_scratch: Vec<([f32; FRAME_SAMPLES], SoundKind, bool)> = Vec::with_capacity(8);
    let mut stereo_buf = [0.0f32; FRAME_SAMPLES * 2];
    let mut pending_cmds: Vec<PlaybackCmd> = Vec::with_capacity(32);
    let mut last_cleanup = Instant::now();

    while !stop.load(Ordering::Acquire) {
        pending_cmds.clear();
        {
            let (lock, cv) = &*mailbox;
            if let Ok(mut mb) = lock.lock() {
                if mb.queue.is_empty() && !stop.load(Ordering::Acquire) {
                    let res = cv.wait_timeout(mb, PLAYBACK_IDLE_WAIT);
                    if let Ok((mut guard, _)) = res {
                        pending_cmds.extend(guard.queue.drain(..));
                    }
                } else {
                    pending_cmds.extend(mb.queue.drain(..));
                }
            }
        }

        if stop.load(Ordering::Acquire) {
            break;
        }

        if !pending_cmds.is_empty() {
            let (deaf_or_off, default_dist, listener, players) = if let Ok(st) = shared.lock() {
                (
                    st.control.deafened || st.control.disabled,
                    st.control.default_voice_distance,
                    st.spatial.listener,
                    st.spatial.players.clone(),
                )
            } else {
                (false, 48.0, None, HashMap::new())
            };

            let now = Instant::now();
            let mut newly_talking: Vec<(u128, bool)> = Vec::new();
            let mut playback_err: Option<String> = None;

            for cmd in pending_cmds.drain(..) {
                match cmd {
                    PlaybackCmd::Wake => {}
                    PlaybackCmd::ClearAll => {
                        channels.clear();
                        engine.clear_all();
                    }
                    PlaybackCmd::StopMicTest => {
                        engine.close_channel(MIC_TEST_CHANNEL_ID);
                    }
                    PlaybackCmd::MicTest(pcm) => {
                        if !deaf_or_off {
                            for (i, &s) in pcm.iter().enumerate() {
                                let v = s * FRAC_1_SQRT_2;
                                stereo_buf[i * 2] = v;
                                stereo_buf[i * 2 + 1] = v;
                            }
                            if let Err(err) = engine.play_frame(MIC_TEST_CHANNEL_ID, &stereo_buf) {
                                playback_err = Some(err);
                            }
                        }
                    }
                    PlaybackCmd::Incoming(frame) => {
                        if deaf_or_off {
                            continue;
                        }
                        let ch_id = frame.channel_id;
                        let sender = frame.sender_uuid;
                        let ch = match channels.entry(ch_id) {
                            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                            std::collections::hash_map::Entry::Vacant(e) => {
                                match DecodedChannel::new(sender) {
                                    Ok(c) => e.insert(c),
                                    Err(err) => {
                                        playback_err = Some(err);
                                        continue;
                                    }
                                }
                            }
                        };
                        decoded_scratch.clear();
                        ch.process_packet(frame, &mut decoded_scratch);
                        let ch_sender = ch.sender_uuid;
                        for (mono, kind, is_real) in decoded_scratch.drain(..) {
                            let [gl, gr] = compute_stereo_gains(
                                kind,
                                ch_sender,
                                default_dist,
                                listener,
                                &players,
                            );
                            if gl > 0.001 || gr > 0.001 {
                                for (i, &s) in mono.iter().enumerate() {
                                    stereo_buf[i * 2] = (s * gl).clamp(-1.0, 1.0);
                                    stereo_buf[i * 2 + 1] = (s * gr).clamp(-1.0, 1.0);
                                }
                                if let Err(err) = engine.play_frame(ch_id, &stereo_buf) {
                                    playback_err = Some(err);
                                }
                            }
                            if is_real {
                                let is_whisper =
                                    matches!(kind, SoundKind::Player { whispering: true, .. });
                                newly_talking.push((ch_sender, is_whisper));
                            }
                        }
                    }
                }
            }

            if (!newly_talking.is_empty() || playback_err.is_some())
                && let Ok(mut st) = shared.lock()
            {
                for (uuid, is_whisper) in newly_talking {
                    st.talking_until.insert(uuid, now + TALKING_HOLD);
                    st.talking_whisper.insert(uuid, is_whisper);
                }
                if let Some(err) = playback_err {
                    st.last_audio_error = Some(err);
                }
            }
        }

        if last_cleanup.elapsed() >= Duration::from_secs(1) {
            last_cleanup = Instant::now();
            let now = Instant::now();
            channels.retain(|&id, ch| {
                let keep = now.duration_since(ch.last_packet_at) < CHANNEL_IDLE_EVICT;
                if !keep {
                    engine.close_channel(id);
                }
                keep
            });
            engine.cleanup_idle();
        }
    }

    engine.clear_all();
}

struct FallbackChannelQueue {
    decoder: DecodedChannel,
    pcm_queue: VecDeque<([f32; FRAME_SAMPLES], SoundKind)>,
    primed: bool,
}

fn run_stream_fallback_playback(
    shared: Arc<Mutex<SharedAudioState>>,
    mailbox: Arc<(Mutex<PlaybackMailbox>, Condvar)>,
    stop: Arc<AtomicBool>,
) {
    let mut stream_opt = None;
    let mut channels: HashMap<u128, FallbackChannelQueue> = HashMap::new();
    let mut mic_test_queue: VecDeque<[f32; FRAME_SAMPLES]> = VecDeque::new();
    let mut mic_test_primed = false;
    let mut decoded_scratch: Vec<([f32; FRAME_SAMPLES], SoundKind, bool)> = Vec::with_capacity(8);
    let mut stereo_out = [0.0f32; FRAME_SAMPLES * 2];

    while !stop.load(Ordering::Acquire) {
        if stream_opt.is_none() {
            match open_playback_stream() {
                Ok((stream, backend_name)) => {
                    if let Ok(mut st) = shared.lock() {
                        st.playback_backend = Some(backend_name);
                    }
                    stream_opt = Some(stream);
                }
                Err(err) => {
                    if let Ok(mut st) = shared.lock() {
                        st.last_audio_error = Some(format!("Speaker unavailable: {err}"));
                    }
                    sleep_interruptible(&stop, Duration::from_secs(3));
                    continue;
                }
            }
        }

        let cmds: Vec<PlaybackCmd> = if let Ok(mut mb) = mailbox.0.lock() {
            mb.queue.drain(..).collect()
        } else {
            Vec::new()
        };

        let (deaf_or_off, default_dist, listener, players) = if let Ok(st) = shared.lock() {
            (
                st.control.deafened || st.control.disabled,
                st.control.default_voice_distance,
                st.spatial.listener,
                st.spatial.players.clone(),
            )
        } else {
            (false, 48.0, None, HashMap::new())
        };

        let now = Instant::now();
        let mut newly_talking: Vec<(u128, bool)> = Vec::new();

        for cmd in cmds {
            match cmd {
                PlaybackCmd::Wake => {}
                PlaybackCmd::ClearAll => {
                    channels.clear();
                    mic_test_queue.clear();
                    mic_test_primed = false;
                }
                PlaybackCmd::StopMicTest => {
                    mic_test_queue.clear();
                    mic_test_primed = false;
                }
                PlaybackCmd::MicTest(pcm) => {
                    if !deaf_or_off {
                        if mic_test_queue.len() >= FALLBACK_MAX_PCM_QUEUE {
                            mic_test_queue.pop_front();
                        }
                        mic_test_queue.push_back(*pcm);
                    }
                }
                PlaybackCmd::Incoming(frame) => {
                    if deaf_or_off {
                        continue;
                    }
                    let ch_id = frame.channel_id;
                    let sender = frame.sender_uuid;
                    let entry = match channels.entry(ch_id) {
                        std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                        std::collections::hash_map::Entry::Vacant(e) => {
                            let Ok(dec) = DecodedChannel::new(sender) else {
                                continue;
                            };
                            e.insert(FallbackChannelQueue {
                                decoder: dec,
                                pcm_queue: VecDeque::with_capacity(FALLBACK_MAX_PCM_QUEUE),
                                primed: false,
                            })
                        }
                    };
                    decoded_scratch.clear();
                    entry.decoder.process_packet(frame, &mut decoded_scratch);
                    for (mono, kind, is_real) in decoded_scratch.drain(..) {
                        if entry.pcm_queue.len() >= FALLBACK_MAX_PCM_QUEUE {
                            entry.pcm_queue.pop_front();
                        }
                        entry.pcm_queue.push_back((mono, kind));
                        if is_real {
                            let is_whisper =
                                matches!(kind, SoundKind::Player { whispering: true, .. });
                            newly_talking.push((sender, is_whisper));
                        }
                    }
                }
            }
        }

        channels.retain(|_, ch| now.duration_since(ch.decoder.last_packet_at) < CHANNEL_IDLE_EVICT);
        stereo_out.fill(0.0);

        if !deaf_or_off {
            for ch in channels.values_mut() {
                if !ch.primed && ch.pcm_queue.len() >= OUTPUT_BUFFER_SIZE {
                    ch.primed = true;
                }
                if ch.primed {
                    if let Some((mono, kind)) = ch.pcm_queue.pop_front() {
                        let [gl, gr] = compute_stereo_gains(
                            kind,
                            ch.decoder.sender_uuid,
                            default_dist,
                            listener,
                            &players,
                        );
                        if gl > 0.001 || gr > 0.001 {
                            for (i, &s) in mono.iter().enumerate() {
                                stereo_out[i * 2] += s * gl;
                                stereo_out[i * 2 + 1] += s * gr;
                            }
                        }
                    } else {
                        ch.primed = false;
                    }
                }
            }

            if !mic_test_primed && mic_test_queue.len() >= OUTPUT_BUFFER_SIZE {
                mic_test_primed = true;
            }
            if mic_test_primed {
                if let Some(pcm) = mic_test_queue.pop_front() {
                    for (i, &s) in pcm.iter().enumerate() {
                        let v = s * FRAC_1_SQRT_2;
                        stereo_out[i * 2] += v;
                        stereo_out[i * 2 + 1] += v;
                    }
                } else {
                    mic_test_primed = false;
                }
            }
        } else {
            channels.clear();
            mic_test_queue.clear();
            mic_test_primed = false;
        }

        for s in &mut stereo_out {
            *s = s.clamp(-1.0, 1.0);
        }

        if !newly_talking.is_empty()
            && let Ok(mut st) = shared.lock()
        {
            for (uuid, is_whisper) in newly_talking {
                st.talking_until.insert(uuid, now + TALKING_HOLD);
                st.talking_whisper.insert(uuid, is_whisper);
            }
        }

        if let Some(stream) = stream_opt.as_mut() {
            if let Err(err) = stream.write_frame(&stereo_out) {
                stream_opt = None;
                if let Ok(mut st) = shared.lock() {
                    st.last_audio_error = Some(format!("Playback reset: {err}"));
                }
                sleep_interruptible(&stop, Duration::from_secs(2));
            }
        } else {
            sleep_interruptible(&stop, Duration::from_millis(20));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volume_manager_scales_linearly_without_clipping() {
        let mut vm = VolumeManager::new();
        let mut samples = [0.0f32; FRAME_SAMPLES];
        for (i, s) in samples.iter_mut().enumerate() {
            *s = 0.6 * (2.0 * core::f32::consts::PI * 440.0 * (i as f32) / 48_000.0).sin();
        }
        vm.adjust_volume(&mut samples, 3.0);
        let peak = samples.iter().fold(0.0f32, |m, &s| m.max(s.abs()));
        assert!(peak <= 1.0 && peak > 0.95, "expected clean peak limit, got {peak}");
    }

    #[test]
    fn peak_dbfs_matches_svc_threshold_scale() {
        let mut samples = [0.0f32; FRAME_SAMPLES];
        samples[10] = 0.5; // -6.02 dBFS
        let db = compute_peak_dbfs(&samples);
        assert!((db - (-6.02)).abs() < 0.1, "expected ~-6.02 dBFS, got {db}");

        let silence = [0.0f32; FRAME_SAMPLES];
        assert_eq!(compute_peak_dbfs(&silence), -96.0);
    }

    #[test]
    fn vad_hangover_and_packet_buffer_reorder_correctly() {
        let mut hangover = 0u8;
        assert!(vad_gate_step(-30.0, -45.0, &mut hangover));
        assert_eq!(hangover, VAD_HANGOVER_FRAMES);
        assert!(vad_gate_step(-80.0, -45.0, &mut hangover));
        assert_eq!(hangover, VAD_HANGOVER_FRAMES - 1);

        let uuid = 0x1111_2222_3333_4444_5555_6666_7777_8888_u128;
        let mut enc = VoiceOpusEncoder::new(SvcCodecMode::Voip).unwrap();
        let mut pcm = [0.0f32; FRAME_SAMPLES];
        for (i, s) in pcm.iter_mut().enumerate() {
            *s = 0.2 * (2.0 * core::f32::consts::PI * 440.0 * (i as f32) / 48_000.0).sin();
        }
        let mut pkt = [0u8; 1275];
        let len = enc.encode(&pcm, FRAME_SAMPLES, &mut pkt).unwrap();

        let mut ch = DecodedChannel::new(uuid).unwrap();
        let mut out = Vec::new();
        // In-order packet seq 10 decodes immediately (zero added delay).
        ch.process_packet(
            IncomingAudioFrame {
                channel_id: uuid,
                sender_uuid: uuid,
                opus_data: pkt[..len].to_vec(),
                sequence: 10,
                kind: SoundKind::Group,
            },
            &mut out,
        );
        assert_eq!(out.len(), 1);
        assert!(out[0].2);

        // Out-of-order seq 12 buffers until seq 11 arrives, then both decode in order!
        out.clear();
        ch.process_packet(
            IncomingAudioFrame {
                channel_id: uuid,
                sender_uuid: uuid,
                opus_data: pkt[..len].to_vec(),
                sequence: 12,
                kind: SoundKind::Group,
            },
            &mut out,
        );
        assert!(out.is_empty());

        ch.process_packet(
            IncomingAudioFrame {
                channel_id: uuid,
                sender_uuid: uuid,
                opus_data: pkt[..len].to_vec(),
                sequence: 11,
                kind: SoundKind::Group,
            },
            &mut out,
        );
        assert_eq!(out.len(), 2);
        assert!(out[0].2 && out[1].2);
    }

    #[test]
    fn decoded_channel_compensates_lost_packet_with_fec() {
        let uuid = 0x1111_2222_3333_4444_8555_6666_7777_8888_u128;
        let mut enc = VoiceOpusEncoder::new(SvcCodecMode::Voip).unwrap();
        let mut pcm = [0.0f32; FRAME_SAMPLES];
        for (i, s) in pcm.iter_mut().enumerate() {
            *s = 0.2 * (2.0 * core::f32::consts::PI * 300.0 * (i as f32) / 48_000.0).sin();
        }
        let mut pkt = [0u8; 1275];
        let len1 = enc.encode(&pcm, FRAME_SAMPLES, &mut pkt).unwrap();
        let p1 = pkt[..len1].to_vec();
        let len2 = enc.encode(&pcm, FRAME_SAMPLES, &mut pkt).unwrap();
        let _p2_lost = pkt[..len2].to_vec();
        let len3 = enc.encode(&pcm, FRAME_SAMPLES, &mut pkt).unwrap();
        let p3 = pkt[..len3].to_vec();

        let mut ch = DecodedChannel::new(uuid).unwrap();
        let mut out = Vec::new();
        ch.process_packet(
            IncomingAudioFrame {
                channel_id: uuid,
                sender_uuid: uuid,
                opus_data: p1,
                sequence: 1,
                kind: SoundKind::Group,
            },
            &mut out,
        );
        assert_eq!(out.len(), 1);

        // seq 2 lost; push seq 3, 4, 5 to flush threshold -> seq 3 compensates 1 FEC frame + real frame.
        out.clear();
        for seq in 3..=5 {
            ch.process_packet(
                IncomingAudioFrame {
                    channel_id: uuid,
                    sender_uuid: uuid,
                    opus_data: p3.clone(),
                    sequence: seq,
                    kind: SoundKind::Group,
                },
                &mut out,
            );
        }
        assert!(out.len() >= 2, "expected FEC compensation + decoded frame, got {}", out.len());
    }

    #[test]
    fn highpass_80hz_rejects_dc_and_50hz_hum_while_passing_voice() {
        let mut hpf_dc = HighPass80Hz::new();
        let mut dc = [0.5f32; FRAME_SAMPLES];
        for _ in 0..8 {
            dc.fill(0.5);
            hpf_dc.process_in_place(&mut dc);
        }
        let dc_rms = (dc.iter().map(|s| s * s).sum::<f32>() / FRAME_SAMPLES as f32).sqrt();
        assert!(dc_rms < 0.01, "DC offset should be rejected, got rms={dc_rms}");

        let mut hpf_voice = HighPass80Hz::new();
        let mut voice = [0.0f32; FRAME_SAMPLES];
        let mut phase = 0usize;
        for _ in 0..6 {
            for s in &mut voice {
                *s = (2.0 * core::f32::consts::PI * 440.0 * (phase as f32) / 48_000.0).sin();
                phase += 1;
            }
            hpf_voice.process_in_place(&mut voice);
        }
        let voice_rms = (voice.iter().map(|s| s * s).sum::<f32>() / FRAME_SAMPLES as f32).sqrt();
        assert!(voice_rms > 0.68, "440 Hz voice should pass cleanly, got rms={voice_rms}");
    }
}
