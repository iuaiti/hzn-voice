//! Pure-Rust 48 kHz Opus capture, VAD/PTT gating, per-channel jitter buffer + PLC,
//! 3D proximity spatializer, and playback mixer powered by `rusty-opus`.

use crate::audio_backend::{FRAME_SAMPLES, open_capture_stream, open_playback_stream};
use crate::spatial::{ListenerPose, Vec3, compute_distance_attenuation, compute_stereo_pan_gains};
use crate::svc_packets::SvcCodecMode;
use crate::wire::format_uuid;
use core::f32::consts::FRAC_1_SQRT_2;
use rusty_opus::{Application, OpusDecoder, OpusEncoder};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const VAD_HANGOVER_FRAMES: u8 = 13; // ~260 ms at 20 ms/frame
const MAX_JITTER_BUFFER_FRAMES: usize = 8;
const TARGET_PLAYOUT_DELAY_FRAMES: usize = 2;
const MAX_PLC_FRAMES: u8 = 5;
const CHANNEL_IDLE_EVICT: Duration = Duration::from_secs(3);
const TALKING_HOLD: Duration = Duration::from_millis(450);
const PLAYBACK_SLEEP_MS: Duration = Duration::from_millis(20);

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

struct JitterChannel {
    sender_uuid: u128,
    kind: SoundKind,
    decoder: OpusDecoder,
    frames: BTreeMap<i64, Vec<u8>>,
    next_seq: Option<i64>,
    primed: bool,
    plc_streak: u8,
    last_packet_at: Instant,
}

impl JitterChannel {
    fn new(sender_uuid: u128, kind: SoundKind) -> Result<Self, String> {
        let decoder =
            OpusDecoder::new(48_000, 1).map_err(|e| format!("OpusDecoder init: {e}"))?;
        Ok(Self {
            sender_uuid,
            kind,
            decoder,
            frames: BTreeMap::new(),
            next_seq: None,
            primed: false,
            plc_streak: 0,
            last_packet_at: Instant::now(),
        })
    }

    fn push(&mut self, seq: i64, data: Vec<u8>, kind: SoundKind) {
        self.kind = kind;
        self.last_packet_at = Instant::now();
        if let Some(expected) = self.next_seq
            && seq < expected
        {
            return;
        }
        self.frames.insert(seq, data);
        while self.frames.len() > MAX_JITTER_BUFFER_FRAMES {
            if let Some(&first_key) = self.frames.keys().next() {
                self.frames.remove(&first_key);
                self.next_seq = Some(first_key + 1);
            } else {
                break;
            }
        }
    }

    fn pop_frame(&mut self, out_mono: &mut [f32; FRAME_SAMPLES]) -> Option<(bool, SoundKind)> {
        if !self.primed {
            if self.frames.len() < TARGET_PLAYOUT_DELAY_FRAMES {
                return None;
            }
            self.primed = true;
            if let Some(&first_seq) = self.frames.keys().next() {
                self.next_seq = Some(first_seq);
            }
        }

        let seq = self.next_seq.or_else(|| self.frames.keys().next().copied())?;
        self.next_seq = Some(seq + 1);

        if let Some(pkt) = self.frames.remove(&seq) {
            if pkt.is_empty() {
                self.primed = false;
                self.plc_streak = 0;
                return None;
            }
            self.plc_streak = 0;
            if self.decoder.decode(&pkt, FRAME_SAMPLES, out_mono).is_ok() {
                return Some((true, self.kind));
            }
            return None;
        }

        if self.frames.is_empty() && self.plc_streak >= MAX_PLC_FRAMES {
            self.primed = false;
            return None;
        }

        self.plc_streak = self.plc_streak.saturating_add(1);
        if self.decoder.decode(&[], FRAME_SAMPLES, out_mono).is_ok() {
            return Some((false, self.kind));
        }
        None
    }
}

pub fn compute_rms_dbfs(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return -96.0;
    }
    let sum_sq: f32 = samples.iter().map(|&s| s * s).sum();
    let rms = (sum_sq / samples.len() as f32).sqrt();
    if rms <= 1e-6 {
        -96.0
    } else {
        (20.0 * rms.log10()).clamp(-96.0, 0.0)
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

fn codec_to_app(mode: SvcCodecMode) -> Application {
    match mode {
        SvcCodecMode::Voip => Application::Voip,
        SvcCodecMode::Audio => Application::Audio,
        SvcCodecMode::RestrictedLowDelay => Application::RestrictedLowDelay,
    }
}

struct SharedAudioState {
    control: ControlSnapshot,
    spatial: SpatialSnapshot,
    channels: HashMap<u128, JitterChannel>,
    loopback_queue: VecDeque<[f32; FRAME_SAMPLES]>,
    talking_until: HashMap<u128, Instant>,
    talking_whisper: HashMap<u128, bool>,
    transmitting: bool,
    whispering: bool,
    mic_level_db: f32,
    capture_backend: Option<&'static str>,
    playback_backend: Option<&'static str>,
    last_audio_error: Option<String>,
}

impl Default for SharedAudioState {
    fn default() -> Self {
        Self {
            control: ControlSnapshot::default(),
            spatial: SpatialSnapshot::default(),
            channels: HashMap::new(),
            loopback_queue: VecDeque::with_capacity(8),
            talking_until: HashMap::new(),
            talking_whisper: HashMap::new(),
            transmitting: false,
            whispering: false,
            mic_level_db: -96.0,
            capture_backend: None,
            playback_backend: None,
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
            workers: Mutex::new(AudioWorkers::default()),
        }
    }

    pub fn start(&self, on_mic_packet: MicPacketFn, on_stop_talking: StopTalkingFn) {
        self.stop();
        let stop = Arc::new(AtomicBool::new(false));

        let shared_cap = Arc::clone(&self.shared);
        let stop_cap = Arc::clone(&stop);
        let cap_handle = std::thread::Builder::new()
            .name("hzn-voice-capture".to_owned())
            .spawn(move || run_capture_loop(shared_cap, stop_cap, on_mic_packet, on_stop_talking))
            .ok();

        let shared_play = Arc::clone(&self.shared);
        let stop_play = Arc::clone(&stop);
        let play_handle = std::thread::Builder::new()
            .name("hzn-voice-playback".to_owned())
            .spawn(move || run_playback_loop(shared_play, stop_play))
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
        if let Some(h) = cap {
            let _ = h.join();
        }
        if let Some(h) = play {
            let _ = h.join();
        }
        if let Ok(mut st) = self.shared.lock() {
            st.channels.clear();
            st.loopback_queue.clear();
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
            let init_err = match st.channels.entry(frame.channel_id) {
                std::collections::hash_map::Entry::Occupied(mut entry) => {
                    entry
                        .get_mut()
                        .push(frame.sequence, frame.opus_data, frame.kind);
                    None
                }
                std::collections::hash_map::Entry::Vacant(entry) => {
                    match JitterChannel::new(frame.sender_uuid, frame.kind) {
                        Ok(mut ch) => {
                            ch.push(frame.sequence, frame.opus_data, frame.kind);
                            entry.insert(ch);
                            None
                        }
                        Err(err) => Some(err),
                    }
                }
            };
            if let Some(err) = init_err {
                st.last_audio_error = Some(err);
            }
        }
    }

    pub fn clear_channels(&self) {
        if let Ok(mut st) = self.shared.lock() {
            st.channels.clear();
            st.talking_until.clear();
            st.talking_whisper.clear();
            st.loopback_queue.clear();
        }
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

        let backend_name = match (st.capture_backend, st.playback_backend) {
            (Some(c), Some(p)) if c == p => c.to_owned(),
            (Some(c), Some(p)) => format!("{c}/{p}"),
            (Some(c), None) => c.to_owned(),
            (None, Some(p)) => p.to_owned(),
            (None, None) => "Native".to_owned(),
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

fn run_capture_loop(
    shared: Arc<Mutex<SharedAudioState>>,
    stop: Arc<AtomicBool>,
    on_mic_packet: MicPacketFn,
    on_stop_talking: StopTalkingFn,
) {
    let mut active_mode = SvcCodecMode::Voip;
    let mut encoder = match OpusEncoder::new(48_000, 1, codec_to_app(active_mode)) {
        Ok(mut e) => {
            e.bitrate_bps = 32_000;
            e.complexity = 6;
            e
        }
        Err(err) => {
            if let Ok(mut st) = shared.lock() {
                st.last_audio_error = Some(format!("OpusEncoder init failed: {err}"));
            }
            return;
        }
    };
    let mut loopback_decoder = OpusDecoder::new(48_000, 1).ok();

    let mut stream_opt = None;
    let mut raw = [0.0f32; FRAME_SAMPLES];
    let mut processed = [0.0f32; FRAME_SAMPLES];
    let mut opus_out = [0u8; 1275];
    let mut loopback_pcm = [0.0f32; FRAME_SAMPLES];
    let mut vad_hangover = 0u8;
    let mut was_transmitting = false;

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
            && let Ok(mut e) = OpusEncoder::new(48_000, 1, codec_to_app(ctrl.codec_mode))
        {
            e.bitrate_bps = 32_000;
            e.complexity = 6;
            encoder = e;
            active_mode = ctrl.codec_mode;
        }

        let gain = ctrl.mic_gain.clamp(0.0, 4.0);
        for (dst, &src) in processed.iter_mut().zip(raw.iter()) {
            *dst = (src * gain).clamp(-1.0, 1.0);
        }

        let db = if ctrl.muted || ctrl.disabled {
            -96.0
        } else {
            compute_rms_dbfs(&processed)
        };

        let gating_open = if ctrl.disabled || ctrl.muted || ctrl.deafened {
            vad_hangover = 0;
            false
        } else if ctrl.activation_mode == ActivationMode::Ptt {
            vad_hangover = 0;
            ctrl.ptt_active
        } else {
            vad_gate_step(db, ctrl.vad_threshold_db, &mut vad_hangover)
        };

        let should_send_server = gating_open;
        let should_loopback = ctrl.mic_test && !ctrl.disabled && !ctrl.muted && !ctrl.deafened;

        if (should_send_server || should_loopback)
            && let Ok(n) = encoder.encode(&processed, FRAME_SAMPLES, &mut opus_out)
        {
            let pkt = &opus_out[..n];
            if should_send_server {
                on_mic_packet(pkt, ctrl.whispering);
            }
            if should_loopback
                && let Some(dec) = loopback_decoder.as_mut()
                && dec.decode(pkt, FRAME_SAMPLES, &mut loopback_pcm).is_ok()
                && let Ok(mut st) = shared.lock()
            {
                if st.loopback_queue.len() >= 8 {
                    st.loopback_queue.pop_front();
                }
                st.loopback_queue.push_back(loopback_pcm);
            }
        }

        if !should_send_server && was_transmitting {
            on_stop_talking();
        }
        was_transmitting = should_send_server;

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

fn run_playback_loop(shared: Arc<Mutex<SharedAudioState>>, stop: Arc<AtomicBool>) {
    let mut stream_opt = None;
    let mut stereo_out = [0.0f32; FRAME_SAMPLES * 2];
    let mut mono_buf = [0.0f32; FRAME_SAMPLES];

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

        stereo_out.fill(0.0);

        if let Ok(mut st) = shared.lock() {
            let now = Instant::now();
            let deaf_or_off = st.control.deafened || st.control.disabled;
            let default_dist = st.control.default_voice_distance;
            let listener = st.spatial.listener;
            let players = st.spatial.players.clone();

            st.channels
                .retain(|_, ch| now.duration_since(ch.last_packet_at) < CHANNEL_IDLE_EVICT);

            if !deaf_or_off {
                let mut newly_talking: Vec<(u128, bool)> = Vec::new();
                for ch in st.channels.values_mut() {
                    if let Some((is_real, kind)) = ch.pop_frame(&mut mono_buf) {
                        let [left_gain, right_gain] = match kind {
                            SoundKind::Group => [FRAC_1_SQRT_2, FRAC_1_SQRT_2],
                            SoundKind::Player {
                                distance,
                                whispering,
                            } => {
                                let base = if distance > 0.0 { distance } else { default_dist };
                                let max_d = if whispering { base * 0.5 } else { base };
                                if let (Some(l), Some(&src)) =
                                    (listener, players.get(&ch.sender_uuid))
                                {
                                    let atten =
                                        compute_distance_attenuation(l.pos(), src, max_d);
                                    let [gl, gr] = compute_stereo_pan_gains(l, src);
                                    [atten * gl, atten * gr]
                                } else {
                                    [FRAC_1_SQRT_2, FRAC_1_SQRT_2]
                                }
                            }
                            SoundKind::Location { pos, distance } => {
                                let max_d = if distance > 0.0 { distance } else { default_dist };
                                if let Some(l) = listener {
                                    let atten =
                                        compute_distance_attenuation(l.pos(), pos, max_d);
                                    let [gl, gr] = compute_stereo_pan_gains(l, pos);
                                    [atten * gl, atten * gr]
                                } else {
                                    [FRAC_1_SQRT_2, FRAC_1_SQRT_2]
                                }
                            }
                        };
                        if left_gain > 0.001 || right_gain > 0.001 {
                            for (i, &s) in mono_buf.iter().enumerate() {
                                stereo_out[i * 2] += s * left_gain;
                                stereo_out[i * 2 + 1] += s * right_gain;
                            }
                        }
                        if is_real {
                            let is_whisper =
                                matches!(kind, SoundKind::Player { whispering: true, .. });
                            newly_talking.push((ch.sender_uuid, is_whisper));
                        }
                    }
                }
                for (uuid, is_whisper) in newly_talking {
                    st.talking_until.insert(uuid, now + TALKING_HOLD);
                    st.talking_whisper.insert(uuid, is_whisper);
                }
                if let Some(loop_pcm) = st.loopback_queue.pop_front() {
                    for (i, &s) in loop_pcm.iter().enumerate() {
                        let val = s * FRAC_1_SQRT_2;
                        stereo_out[i * 2] += val;
                        stereo_out[i * 2 + 1] += val;
                    }
                }
            } else {
                st.loopback_queue.clear();
                st.channels.clear();
            }

            for s in &mut stereo_out {
                if *s > 0.9 || *s < -0.9 {
                    *s = s.tanh();
                }
                *s = s.clamp(-1.0, 1.0);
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
            sleep_interruptible(&stop, PLAYBACK_SLEEP_MS);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rusty_opus_encodes_and_decodes_mono_voice_and_plc() {
        let mut enc = OpusEncoder::new(48_000, 1, Application::Voip).unwrap();
        enc.bitrate_bps = 32_000;
        let mut dec = OpusDecoder::new(48_000, 1).unwrap();

        let mut input = [0.0f32; FRAME_SAMPLES];
        for (i, sample) in input.iter_mut().enumerate() {
            *sample =
                0.25 * (2.0 * core::f32::consts::PI * 440.0 * (i as f32) / 48_000.0).sin();
        }
        let mut pkt = [0u8; 1275];
        let len = enc.encode(&input, FRAME_SAMPLES, &mut pkt).unwrap();
        assert!(len > 2 && len <= 1275);

        let mut out = [0.0f32; FRAME_SAMPLES];
        let decoded = dec.decode(&pkt[..len], FRAME_SAMPLES, &mut out).unwrap();
        assert_eq!(decoded, FRAME_SAMPLES);

        let energy: f32 = out.iter().map(|s| s * s).sum();
        assert!(energy > 1.0, "expected decoded tone energy, got {energy}");

        let plc = dec.decode(&[], FRAME_SAMPLES, &mut out).unwrap();
        assert_eq!(plc, FRAME_SAMPLES);
    }

    #[test]
    fn vad_hangover_and_jitter_buffer_reorder_correctly() {
        let mut hangover = 0u8;
        assert!(vad_gate_step(-30.0, -45.0, &mut hangover));
        assert_eq!(hangover, VAD_HANGOVER_FRAMES);
        assert!(vad_gate_step(-80.0, -45.0, &mut hangover));
        assert_eq!(hangover, VAD_HANGOVER_FRAMES - 1);

        let uuid = 0x1111_2222_3333_4444_5555_6666_7777_8888_u128;
        let mut jb = JitterChannel::new(uuid, SoundKind::Group).unwrap();
        jb.push(2, vec![1, 2], SoundKind::Group);
        let mut mono = [0.0f32; FRAME_SAMPLES];
        assert!(jb.pop_frame(&mut mono).is_none());

        let mut enc = OpusEncoder::new(48_000, 1, Application::Voip).unwrap();
        let pcm = [0.05f32; FRAME_SAMPLES];
        let mut pkt = [0u8; 1275];
        let len = enc.encode(&pcm, FRAME_SAMPLES, &mut pkt).unwrap();

        jb.push(1, pkt[..len].to_vec(), SoundKind::Group);
        let res = jb.pop_frame(&mut mono);
        assert!(res.is_some());
        assert!(res.unwrap().0);
    }
}
