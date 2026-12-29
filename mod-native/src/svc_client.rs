//! Clean-room Simple Voice Chat client state machine & non-blocking UDP worker
//! running directly inside the native Horizon mod (no Companion or File IPC).

use crate::audio_engine::{
    AudioEngine, AudioTelemetry, ControlSnapshot, IncomingAudioFrame, SoundKind, SpatialSnapshot,
};
use crate::crypto::SvcCipherMode;
use crate::svc_packets::{
    GroupType, SVC_CLIENT_CHANNELS, SvcCodecMode, SvcSecretData, SvcUdpMessage,
    decode_add_group_packet, decode_joined_group_packet, decode_player_state_packet,
    decode_player_states_packet, decode_remove_group_packet, decode_remove_player_state_packet,
    decode_secret_packet, decode_server_udp_datagram, encode_client_state,
    encode_client_udp_datagram, encode_create_group_packet, encode_join_group_packet,
    encode_request_secret, parse_voice_host,
};
use crate::wire::format_uuid;
use std::collections::{BTreeMap, VecDeque};
use std::io::ErrorKind;
use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreferredCompat {
    Auto,
    V21,
    V20,
    V18,
}

impl PreferredCompat {
    pub fn from_choice(idx: usize) -> Self {
        match idx {
            1 => Self::V21,
            2 => Self::V20,
            3 => Self::V18,
            _ => Self::Auto,
        }
    }

    pub fn candidates(self) -> &'static [i32] {
        match self {
            // Simple Voice Chat 2.6.x (compat v20) is the primary live server protocol.
            Self::Auto => &[20, 21, 18],
            Self::V21 => &[21],
            Self::V20 => &[20],
            Self::V18 => &[18],
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::Auto => "Auto (2.6)",
            Self::V21 => "2.7 (v21)",
            Self::V20 => "2.6 (v20)",
            Self::V18 => "2.5 (v18)",
        }
    }
}

fn cipher_for_compat(version: i32) -> SvcCipherMode {
    if version <= 18 {
        SvcCipherMode::Cbc
    } else {
        SvcCipherMode::Gcm
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlayerVoiceView {
    pub uuid: String,
    pub uuid_num: u128,
    pub name: String,
    pub muted: bool,
    pub disabled: bool,
    pub disconnected: bool,
    pub group_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GroupVoiceView {
    pub id: String,
    pub id_num: u128,
    pub name: String,
    pub has_password: bool,
    pub group_type: String,
}

#[derive(Clone, Debug)]
pub struct VoiceStatusSnapshot {
    pub connected: bool,
    pub compat_version: i32,
    pub server_host: Option<String>,
    pub self_uuid: Option<String>,
    pub backend_name: String,
    pub transmitting: bool,
    pub whispering: bool,
    pub mic_level_db: f32,
    pub talking_uuids: Vec<String>,
    pub whispering_uuids: Vec<String>,
    pub players: Vec<PlayerVoiceView>,
    pub groups: Vec<GroupVoiceView>,
    pub my_group_id: Option<String>,
    pub groups_enabled: bool,
    pub last_error: Option<String>,
    pub last_notice: Option<String>,
}

impl Default for VoiceStatusSnapshot {
    fn default() -> Self {
        Self {
            connected: false,
            compat_version: 20,
            server_host: None,
            self_uuid: None,
            backend_name: "Native".to_owned(),
            transmitting: false,
            whispering: false,
            mic_level_db: -96.0,
            talking_uuids: Vec::new(),
            whispering_uuids: Vec::new(),
            players: Vec::new(),
            groups: Vec::new(),
            my_group_id: None,
            groups_enabled: false,
            last_error: None,
            last_notice: None,
        }
    }
}

struct UdpHandle {
    socket: UdpSocket,
    target: SocketAddr,
    header_id: u128,
    secret: [u8; 16],
    compat_version: i32,
    cipher_mode: SvcCipherMode,
    sequence: i64,
    stop_packet_sent: bool,
}

impl UdpHandle {
    fn send_mic(&mut self, opus_data: &[u8], whispering: bool) {
        let seq = self.sequence;
        self.sequence += 1;
        self.stop_packet_sent = false;
        let msg = SvcUdpMessage::Mic {
            data: opus_data.to_vec(),
            sequence_number: seq,
            whispering,
        };
        if let Ok(datagram) = encode_client_udp_datagram(
            self.header_id,
            &self.secret,
            &msg,
            self.compat_version,
            self.cipher_mode,
        ) {
            let _ = self.socket.send_to(&datagram, self.target);
        }
    }

    fn send_stop_talking(&mut self) {
        if self.stop_packet_sent {
            return;
        }
        let seq = self.sequence;
        self.sequence += 1;
        self.stop_packet_sent = true;
        let msg = SvcUdpMessage::Mic {
            data: Vec::new(),
            sequence_number: seq,
            whispering: false,
        };
        if let Ok(datagram) = encode_client_udp_datagram(
            self.header_id,
            &self.secret,
            &msg,
            self.compat_version,
            self.cipher_mode,
        ) {
            let _ = self.socket.send_to(&datagram, self.target);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SessionKind {
    Inactive,
    Singleplayer,
    Remote,
}

fn normalize_host(mc_host: Option<String>) -> Option<String> {
    mc_host
        .map(|h| h.trim().to_owned())
        .filter(|h| !h.is_empty())
}

fn is_loopback_host(host: &str) -> bool {
    let h = host.trim();
    h.eq_ignore_ascii_case("localhost") || h == "127.0.0.1" || h == "::1"
}

fn voice_host_specifies_hostname(voice_host: &str) -> bool {
    let trimmed = voice_host.trim();
    !(trimmed.is_empty()
        || trimmed.bytes().all(|b| b.is_ascii_digit())
        || trimmed.starts_with(':')
        || trimmed == "[]"
        || trimmed.starts_with("[]:"))
}

struct SvcProtocolState {
    session_kind: SessionKind,
    session_gen: u64,
    mc_server_host: Option<String>,
    preferred_compat: PreferredCompat,
    compat_version: i32,
    cipher_mode: SvcCipherMode,
    secret_requested: bool,
    registered_client_channels: bool,
    secret_data: Option<SvcSecretData>,
    voice_target: Option<(String, u16)>,
    authenticated: bool,
    udp_connected: bool,
    muted: bool,
    disabled: bool,
    probe_order: Vec<i32>,
    probe_idx: usize,
    probe_next_at: Option<Instant>,
    reconnect_at: Option<Instant>,
    reconnect_needs_secret: bool,
    players: BTreeMap<u128, PlayerVoiceView>,
    groups: BTreeMap<u128, GroupVoiceView>,
    my_group_id: Option<String>,
    last_error: Option<String>,
    last_notice: Option<String>,
    outgoing_plugins: VecDeque<(String, Vec<u8>)>,
    pending_registered_channels: Option<Vec<String>>,
    pending_server_payloads: Vec<(String, Vec<u8>)>,
    udp_stop: Option<Arc<AtomicBool>>,
    probe_initial_delay: Duration,
    probe_retry_interval: Duration,
    reconnect_delay: Duration,
}

impl Default for SvcProtocolState {
    fn default() -> Self {
        Self {
            session_kind: SessionKind::Inactive,
            session_gen: 0,
            mc_server_host: None,
            preferred_compat: PreferredCompat::Auto,
            compat_version: 20,
            cipher_mode: SvcCipherMode::Gcm,
            secret_requested: false,
            registered_client_channels: false,
            secret_data: None,
            voice_target: None,
            authenticated: false,
            udp_connected: false,
            muted: false,
            disabled: false,
            probe_order: PreferredCompat::Auto.candidates().to_vec(),
            probe_idx: 0,
            probe_next_at: None,
            reconnect_at: None,
            reconnect_needs_secret: false,
            players: BTreeMap::new(),
            groups: BTreeMap::new(),
            my_group_id: None,
            last_error: None,
            last_notice: None,
            outgoing_plugins: VecDeque::new(),
            pending_registered_channels: None,
            pending_server_payloads: Vec::new(),
            udp_stop: None,
            probe_initial_delay: Duration::from_millis(400),
            probe_retry_interval: Duration::from_millis(2500),
            reconnect_delay: Duration::from_secs(3),
        }
    }
}

impl SvcProtocolState {
    fn reset_connection_state(&mut self, clear_errors: bool) {
        if let Some(stop) = self.udp_stop.take() {
            stop.store(true, Ordering::Release);
        }
        self.authenticated = false;
        self.udp_connected = false;
        self.secret_requested = false;
        self.registered_client_channels = false;
        self.secret_data = None;
        self.voice_target = None;
        self.probe_order = self.preferred_compat.candidates().to_vec();
        self.probe_idx = 0;
        self.probe_next_at = None;
        self.reconnect_at = None;
        self.reconnect_needs_secret = false;
        self.players.clear();
        self.groups.clear();
        self.my_group_id = None;
        self.compat_version = self.probe_order[0];
        self.cipher_mode = cipher_for_compat(self.compat_version);
        if clear_errors {
            self.last_error = None;
            self.last_notice = None;
        }
    }

    fn queue_register_channels(&mut self) {
        if !self.registered_client_channels {
            self.registered_client_channels = true;
            let payload = SVC_CLIENT_CHANNELS.join("\0").into_bytes();
            self.outgoing_plugins
                .push_back(("minecraft:register".to_owned(), payload));
        }
    }

    fn queue_request_secret(&mut self, version: i32) {
        self.compat_version = version;
        self.cipher_mode = cipher_for_compat(version);
        self.secret_requested = true;
        self.last_notice = Some(format!("Requesting SVC handshake (v{version})"));
        self.outgoing_plugins.push_back((
            "voicechat:request_secret".to_owned(),
            encode_request_secret(version),
        ));
    }

    fn sync_own_state(&mut self) {
        let (ch, data) = encode_client_state(self.compat_version, self.muted, self.disabled);
        self.outgoing_plugins.push_back((ch.to_owned(), data));
    }
}

pub struct SvcClient {
    state: Arc<Mutex<SvcProtocolState>>,
    udp_tx: Arc<Mutex<Option<UdpHandle>>>,
    audio: Arc<AudioEngine>,
    active_gen: Arc<AtomicU64>,
    audio_enabled: bool,
}

impl Default for SvcClient {
    fn default() -> Self {
        Self::new(true)
    }
}

impl Drop for SvcClient {
    fn drop(&mut self) {
        self.end_session();
    }
}

struct UdpSpawnSpec {
    secret: SvcSecretData,
    target: (String, u16),
    compat: i32,
    cipher: SvcCipherMode,
    session_gen: u64,
}

impl SvcClient {
    pub fn new(audio_enabled: bool) -> Self {
        Self {
            state: Arc::new(Mutex::new(SvcProtocolState::default())),
            udp_tx: Arc::new(Mutex::new(None)),
            audio: Arc::new(AudioEngine::new()),
            active_gen: Arc::new(AtomicU64::new(0)),
            audio_enabled,
        }
    }

    #[cfg(test)]
    pub fn set_test_timings(
        &self,
        initial_delay: Duration,
        retry_interval: Duration,
        reconnect_delay: Duration,
    ) {
        if let Ok(mut st) = self.state.lock() {
            st.probe_initial_delay = initial_delay;
            st.probe_retry_interval = retry_interval;
            st.reconnect_delay = reconnect_delay;
        }
    }

    #[cfg(test)]
    pub fn test_send_mic_frame(&self, opus_data: &[u8], whispering: bool) {
        if let Ok(mut tx) = self.udp_tx.lock()
            && let Some(h) = tx.as_mut()
        {
            h.send_mic(opus_data, whispering);
        }
    }

    fn start_audio(&self) {
        if !self.audio_enabled {
            return;
        }
        let tx_mic = Arc::clone(&self.udp_tx);
        let on_mic = Arc::new(move |pkt: &[u8], whispering: bool| {
            if let Ok(mut guard) = tx_mic.lock()
                && let Some(h) = guard.as_mut()
            {
                h.send_mic(pkt, whispering);
            }
        });
        let tx_stop = Arc::clone(&self.udp_tx);
        let on_stop = Arc::new(move || {
            if let Ok(mut guard) = tx_stop.lock()
                && let Some(h) = guard.as_mut()
            {
                h.send_stop_talking();
            }
        });
        self.audio.start(on_mic, on_stop);
    }

    pub fn is_session_active(&self) -> bool {
        self.state
            .lock()
            .map(|st| st.session_kind != SessionKind::Inactive)
            .unwrap_or(false)
    }

    pub fn is_remote_session_active(&self) -> bool {
        self.state
            .lock()
            .map(|st| st.session_kind == SessionKind::Remote)
            .unwrap_or(false)
    }

    pub fn codec_mode(&self) -> SvcCodecMode {
        self.state
            .lock()
            .ok()
            .and_then(|st| st.secret_data.as_ref().map(|s| s.codec))
            .unwrap_or(SvcCodecMode::Voip)
    }

    pub fn ensure_singleplayer_session(&self) {
        let was_inactive = {
            let Ok(mut st) = self.state.lock() else {
                return;
            };
            if st.session_kind == SessionKind::Singleplayer {
                return;
            }
            let was_inactive = st.session_kind == SessionKind::Inactive;
            st.session_gen = self.active_gen.fetch_add(1, Ordering::AcqRel) + 1;
            st.session_kind = SessionKind::Singleplayer;
            st.mc_server_host = None;
            st.outgoing_plugins.clear();
            st.pending_registered_channels = None;
            st.pending_server_payloads.clear();
            st.reset_connection_state(true);
            st.last_notice = Some(
                "Singleplayer (Mic Test only - join a multiplayer server for voice)".to_owned(),
            );
            was_inactive
        };

        if let Ok(mut tx) = self.udp_tx.lock() {
            *tx = None;
        }
        if was_inactive {
            self.start_audio();
        } else {
            self.audio.clear_channels();
        }
    }

    pub fn ensure_remote_session(&self, mc_host: Option<String>, preferred: PreferredCompat) {
        let mc_host = normalize_host(mc_host);
        let mut spawn_info: Option<UdpSpawnSpec> = None;
        let mut clear_udp = false;
        let mut audio_action: Option<bool> = None;
        let mut replay_regs: Option<Vec<String>> = None;
        let mut replay_pkts: Vec<(String, Vec<u8>)> = Vec::new();

        {
            let Ok(mut st) = self.state.lock() else {
                return;
            };
            if st.session_kind != SessionKind::Remote {
                let was_inactive = st.session_kind == SessionKind::Inactive;
                let next_gen = self.active_gen.fetch_add(1, Ordering::AcqRel) + 1;
                clear_udp = true;
                audio_action = Some(was_inactive);
                st.session_gen = next_gen;
                st.session_kind = SessionKind::Remote;
                st.mc_server_host = mc_host;
                st.preferred_compat = preferred;
                st.outgoing_plugins.clear();
                st.reset_connection_state(true);
                st.probe_idx = 0;
                st.probe_next_at = Some(Instant::now() + st.probe_initial_delay);
                replay_regs = st.pending_registered_channels.take();
                replay_pkts = std::mem::take(&mut st.pending_server_payloads);
            } else {
                st.preferred_compat = preferred;
                if let Some(new_host) = mc_host {
                    let upgrade_loopback = st.mc_server_host.is_none()
                        || (st.mc_server_host.as_deref().is_some_and(is_loopback_host)
                            && !is_loopback_host(&new_host));
                    if upgrade_loopback {
                        st.mc_server_host = Some(new_host.clone());
                        if let Some(secret) = st.secret_data.clone()
                            && !voice_host_specifies_hostname(&secret.voice_host)
                        {
                            let target = parse_voice_host(
                                &secret.voice_host,
                                &new_host,
                                secret.server_port,
                            );
                            if st.voice_target.as_ref() != Some(&target) {
                                clear_udp = true;
                                st.voice_target = Some(target.clone());
                                st.last_error = None;
                                st.last_notice = Some(format!(
                                    "SVC secret received, connecting UDP {}:{}",
                                    target.0, target.1
                                ));
                                spawn_info = Some(UdpSpawnSpec {
                                    secret,
                                    target,
                                    compat: st.compat_version,
                                    cipher: st.cipher_mode,
                                    session_gen: st.session_gen,
                                });
                            }
                        }
                    } else if let Some(old_host) = st.mc_server_host.as_deref()
                        && !old_host.eq_ignore_ascii_case(&new_host)
                    {
                        let next_gen = self.active_gen.fetch_add(1, Ordering::AcqRel) + 1;
                        clear_udp = true;
                        audio_action = Some(false);
                        st.session_gen = next_gen;
                        st.mc_server_host = Some(new_host);
                        st.outgoing_plugins.clear();
                        st.pending_registered_channels = None;
                        st.pending_server_payloads.clear();
                        st.reset_connection_state(true);
                        st.probe_idx = 0;
                        st.probe_next_at = Some(Instant::now() + st.probe_initial_delay);
                    }
                }
            }
        }

        if clear_udp && let Ok(mut tx) = self.udp_tx.lock() {
            *tx = None;
        }
        if let Some(start) = audio_action {
            if start {
                self.start_audio();
            } else {
                self.audio.clear_channels();
            }
        }
        if let Some(channels) = replay_regs {
            self.on_server_registered_channels(&channels);
        }
        for (channel, data) in replay_pkts {
            self.on_server_plugin_payload(&channel, &data);
        }
        if let Some(spec) = spawn_info {
            self.start_udp_worker(
                spec.secret,
                spec.target,
                spec.compat,
                spec.cipher,
                spec.session_gen,
            );
        }
    }

    /// Cleanly tears down old sub-server UDP/groups/players and immediately starts a fresh
    /// Simple Voice Chat handshake when switching Velocity/BungeeCord backend servers.
    pub fn on_subserver_switch(&self, mc_host: Option<String>) {
        let next_gen = self.active_gen.fetch_add(1, Ordering::AcqRel) + 1;
        {
            let Ok(mut st) = self.state.lock() else {
                return;
            };
            if st.session_kind != SessionKind::Remote {
                return;
            }
            st.session_gen = next_gen;
            if let Some(h) = normalize_host(mc_host)
                && (st.mc_server_host.is_none() || !is_loopback_host(&h))
            {
                st.mc_server_host = Some(h);
            }
            st.outgoing_plugins.clear();
            st.pending_registered_channels = None;
            st.pending_server_payloads.clear();
            st.reset_connection_state(true);
            st.probe_idx = 0;
            st.probe_next_at = Some(Instant::now() + st.probe_initial_delay);
        }
        if let Ok(mut tx) = self.udp_tx.lock() {
            *tx = None;
        }
        self.audio.clear_channels();
    }

    pub fn end_session(&self) {
        self.active_gen.fetch_add(1, Ordering::AcqRel);
        if let Ok(mut tx) = self.udp_tx.lock() {
            *tx = None;
        }
        if let Ok(mut st) = self.state.lock() {
            st.session_kind = SessionKind::Inactive;
            st.mc_server_host = None;
            st.outgoing_plugins.clear();
            st.pending_registered_channels = None;
            st.pending_server_payloads.clear();
            st.reset_connection_state(true);
        }
        if self.audio_enabled {
            self.audio.stop();
        }
    }

    pub fn record_send_error(&self, channel: &str, detail: &str) {
        if let Ok(mut st) = self.state.lock()
            && st.session_kind == SessionKind::Remote
        {
            st.last_error = Some(format!("Failed sending {channel}: {detail}"));
        }
    }

    pub fn set_preferred_compat(&self, preferred: PreferredCompat) {
        if let Ok(mut st) = self.state.lock() {
            let changed = st.preferred_compat != preferred;
            st.preferred_compat = preferred;
            if changed && st.session_kind == SessionKind::Remote && st.secret_data.is_none() {
                st.probe_order = preferred.candidates().to_vec();
                st.probe_idx = 0;
                st.compat_version = st.probe_order[0];
                st.cipher_mode = cipher_for_compat(st.compat_version);
                st.secret_requested = false;
                st.probe_next_at = Some(Instant::now());
            }
        }
    }

    pub fn update_control(&self, ctrl: ControlSnapshot) {
        self.audio.update_control(ctrl.clone());
        if let Ok(mut st) = self.state.lock() {
            let changed = st.muted != ctrl.muted || st.disabled != ctrl.disabled;
            st.muted = ctrl.muted;
            st.disabled = ctrl.disabled;
            if changed && st.secret_data.is_some() {
                st.sync_own_state();
            }
        }
    }

    pub fn update_spatial(&self, spatial: SpatialSnapshot) {
        self.audio.update_spatial(spatial);
    }

    pub fn on_server_registered_channels(&self, channels: &[String]) {
        if !channels.iter().any(|c| c.starts_with("voicechat:")) {
            return;
        }
        let Ok(mut st) = self.state.lock() else {
            return;
        };
        if st.session_kind != SessionKind::Remote {
            if st.session_kind == SessionKind::Inactive {
                st.pending_registered_channels = Some(channels.to_vec());
            }
            return;
        }
        if st.secret_data.is_some() {
            return;
        }

        if st.preferred_compat == PreferredCompat::Auto {
            // Only switch away from 2.6.x (v20) when the server explicitly advertises the
            // v21-only `voicechat:client_state` channel. Velocity proxies register only
            // `voicechat:request_secret` and `voicechat:secret`, so defaulting to v20 first
            // while keeping fallback probing enabled avoids incompatible-version lockups.
            let desired: &[i32] = if channels.iter().any(|c| c == "voicechat:client_state") {
                &[21, 20, 18]
            } else if channels.iter().any(|c| c == "voicechat:update_state") {
                &[20, 18, 21]
            } else {
                &[20, 21, 18]
            };

            if !st.secret_requested {
                st.probe_order = desired.to_vec();
                st.probe_idx = 0;
                st.compat_version = st.probe_order[0];
                st.cipher_mode = cipher_for_compat(st.compat_version);
            } else {
                let tried: Vec<i32> = st.probe_order[..st.probe_idx.min(st.probe_order.len())].to_vec();
                let mut reordered = tried.clone();
                for &cand in desired {
                    if !tried.contains(&cand) {
                        reordered.push(cand);
                    }
                }
                st.probe_order = reordered;
                if st.probe_idx < st.probe_order.len() && st.probe_next_at.is_none() {
                    st.probe_next_at = Some(Instant::now() + st.probe_retry_interval);
                }
            }
        }

        if !st.secret_requested && !st.probe_order.is_empty() {
            st.queue_register_channels();
            let ver = st.probe_order[0];
            st.queue_request_secret(ver);
            st.probe_idx = 1;
            if st.probe_idx < st.probe_order.len() {
                st.probe_next_at = Some(Instant::now() + st.probe_retry_interval);
            } else {
                st.probe_next_at = None;
            }
        }
    }

    pub fn on_server_plugin_payload(&self, channel: &str, data: &[u8]) {
        let mut spawn_info: Option<UdpSpawnSpec> = None;
        {
            let Ok(mut st) = self.state.lock() else {
                return;
            };
            if st.session_kind != SessionKind::Remote {
                if st.session_kind == SessionKind::Inactive
                    && st.pending_server_payloads.len() < 64
                {
                    st.pending_server_payloads
                        .push((channel.to_owned(), data.to_vec()));
                }
                return;
            }
            let ver = st.compat_version;
            let res: Result<(), String> = match channel {
                "voicechat:secret" => {
                    let mut decoded = decode_secret_packet(data, ver).map(|parsed| (ver, parsed));
                    if decoded.is_err() {
                        let mut alt_versions = Vec::new();
                        for &cand in st
                            .probe_order
                            .iter()
                            .chain(st.preferred_compat.candidates().iter())
                        {
                            if cand != ver && !alt_versions.contains(&cand) {
                                alt_versions.push(cand);
                            }
                        }
                        for cand in alt_versions {
                            if let Ok(parsed) = decode_secret_packet(data, cand) {
                                decoded = Ok((cand, parsed));
                                break;
                            }
                        }
                    }
                    match decoded {
                        Ok((matched_ver, parsed)) => {
                            st.compat_version = matched_ver;
                            st.cipher_mode = cipher_for_compat(matched_ver);
                            st.probe_next_at = None;
                            st.reconnect_at = None;
                            let target = parse_voice_host(
                                &parsed.voice_host,
                                st.mc_server_host.as_deref().unwrap_or(""),
                                parsed.server_port,
                            );
                            st.secret_data = Some(parsed.clone());
                            st.sync_own_state();
                            if target.0.is_empty() {
                                st.voice_target = None;
                                st.last_error =
                                    Some("Server address unavailable for UDP voice".to_owned());
                            } else {
                                st.voice_target = Some(target.clone());
                                st.last_error = None;
                                st.last_notice = Some(format!(
                                    "SVC secret received, connecting UDP {}:{}",
                                    target.0, target.1
                                ));
                                spawn_info = Some(UdpSpawnSpec {
                                    secret: parsed,
                                    target,
                                    compat: matched_ver,
                                    cipher: st.cipher_mode,
                                    session_gen: st.session_gen,
                                });
                            }
                            Ok(())
                        }
                        Err(e) => Err(e),
                    }
                }
                "voicechat:state" => match decode_player_state_packet(data, ver) {
                    Ok(p) => {
                        let group_str = p.group_id.map(format_uuid);
                        let is_self = st
                            .secret_data
                            .as_ref()
                            .is_some_and(|s| s.player_uuid == p.uuid);
                        if is_self {
                            st.my_group_id = group_str.clone();
                        }
                        st.players.insert(
                            p.uuid,
                            PlayerVoiceView {
                                uuid: format_uuid(p.uuid),
                                uuid_num: p.uuid,
                                name: p.name,
                                muted: p.muted || p.force_muted,
                                disabled: p.disabled || p.force_disabled,
                                disconnected: p.disconnected,
                                group_id: group_str,
                            },
                        );
                        Ok(())
                    }
                    Err(e) => Err(e),
                },
                "voicechat:states" => match decode_player_states_packet(data, ver) {
                    Ok(list) => {
                        for p in list {
                            let group_str = p.group_id.map(format_uuid);
                            let is_self = st
                                .secret_data
                                .as_ref()
                                .is_some_and(|s| s.player_uuid == p.uuid);
                            if is_self {
                                st.my_group_id = group_str.clone();
                            }
                            st.players.insert(
                                p.uuid,
                                PlayerVoiceView {
                                    uuid: format_uuid(p.uuid),
                                    uuid_num: p.uuid,
                                    name: p.name,
                                    muted: p.muted || p.force_muted,
                                    disabled: p.disabled || p.force_disabled,
                                    disconnected: p.disconnected,
                                    group_id: group_str,
                                },
                            );
                        }
                        Ok(())
                    }
                    Err(e) => Err(e),
                },
                "voicechat:remove_state" => match decode_remove_player_state_packet(data) {
                    Ok(uuid) => {
                        st.players.remove(&uuid);
                        Ok(())
                    }
                    Err(e) => Err(e),
                },
                "voicechat:add_group" => match decode_add_group_packet(data) {
                    Ok(g) => {
                        if !g.hidden {
                            st.groups.insert(
                                g.id,
                                GroupVoiceView {
                                    id: format_uuid(g.id),
                                    id_num: g.id,
                                    name: g.name,
                                    has_password: g.has_password,
                                    group_type: g.group_type.as_str().to_owned(),
                                },
                            );
                        }
                        Ok(())
                    }
                    Err(e) => Err(e),
                },
                "voicechat:remove_group" => match decode_remove_group_packet(data) {
                    Ok(id) => {
                        let id_str = format_uuid(id);
                        st.groups.remove(&id);
                        if st.my_group_id.as_deref() == Some(id_str.as_str()) {
                            st.my_group_id = None;
                        }
                        Ok(())
                    }
                    Err(e) => Err(e),
                },
                "voicechat:joined_group" => match decode_joined_group_packet(data) {
                    Ok(joined) => {
                        if joined.wrong_password {
                            st.last_notice = Some("Wrong voice group password".to_owned());
                        } else {
                            st.my_group_id = joined.group_id.map(format_uuid);
                        }
                        Ok(())
                    }
                    Err(e) => Err(e),
                },
                _ => Ok(()),
            };
            if let Err(msg) = res {
                st.last_error = Some(format!("Failed parsing {channel}: {msg}"));
            }
        }

        if let Some(spec) = spawn_info {
            self.start_udp_worker(spec.secret, spec.target, spec.compat, spec.cipher, spec.session_gen);
        }
    }

    pub fn create_group(&self, name: &str, password: Option<&str>, group_type: GroupType) {
        let Ok(mut st) = self.state.lock() else {
            return;
        };
        let Some(secret) = st.secret_data.as_ref() else {
            st.last_notice = Some("Not connected to a voice server".to_owned());
            return;
        };
        if !secret.groups_enabled {
            st.last_notice = Some("Voice groups are disabled on this server".to_owned());
            return;
        }
        if let Ok(payload) = encode_create_group_packet(name, password, group_type) {
            st.outgoing_plugins
                .push_back(("voicechat:create_group".to_owned(), payload));
        }
    }

    pub fn join_group(&self, group_id: u128, password: Option<&str>) {
        let Ok(mut st) = self.state.lock() else {
            return;
        };
        let Some(secret) = st.secret_data.as_ref() else {
            st.last_notice = Some("Not connected to a voice server".to_owned());
            return;
        };
        if !secret.groups_enabled {
            st.last_notice = Some("Voice groups are disabled on this server".to_owned());
            return;
        }
        if let Ok(payload) = encode_join_group_packet(group_id, password) {
            st.outgoing_plugins
                .push_back(("voicechat:set_group".to_owned(), payload));
        }
    }

    pub fn leave_group(&self) {
        if let Ok(mut st) = self.state.lock() {
            st.my_group_id = None;
            st.outgoing_plugins
                .push_back(("voicechat:leave_group".to_owned(), Vec::new()));
        }
    }

    pub fn tick_timers_and_drain(&self) -> Vec<(String, Vec<u8>)> {
        let mut spawn_info: Option<UdpSpawnSpec> = None;
        let drained = {
            let Ok(mut st) = self.state.lock() else {
                return Vec::new();
            };
            if st.session_kind != SessionKind::Remote {
                return Vec::new();
            }

            let now = Instant::now();

            if st.secret_data.is_none()
                && let Some(due) = st.probe_next_at
                && now >= due
            {
                if st.probe_idx < st.probe_order.len() {
                    st.queue_register_channels();
                    let ver = st.probe_order[st.probe_idx];
                    st.queue_request_secret(ver);
                    st.probe_idx += 1;
                    if st.probe_idx < st.probe_order.len() {
                        st.probe_next_at = Some(now + st.probe_retry_interval);
                    } else {
                        st.probe_next_at = None;
                    }
                } else {
                    st.probe_next_at = None;
                }
            }

            if let Some(due) = st.reconnect_at
                && now >= due
            {
                st.reconnect_at = None;
                let need_secret = st.reconnect_needs_secret;
                st.reconnect_needs_secret = false;
                if need_secret {
                    let ver = st.compat_version;
                    st.queue_request_secret(ver);
                }
                if let (Some(secret), Some(target)) = (st.secret_data.clone(), st.voice_target.clone()) {
                    spawn_info = Some(UdpSpawnSpec {
                        secret,
                        target,
                        compat: st.compat_version,
                        cipher: st.cipher_mode,
                        session_gen: st.session_gen,
                    });
                }
            }

            st.outgoing_plugins.drain(..).collect()
        };

        if let Some(spec) = spawn_info {
            self.start_udp_worker(spec.secret, spec.target, spec.compat, spec.cipher, spec.session_gen);
        }
        drained
    }

    pub fn default_voice_distance(&self) -> f32 {
        self.state
            .lock()
            .ok()
            .and_then(|st| st.secret_data.as_ref().map(|s| s.voice_chat_distance))
            .unwrap_or(48.0)
    }

    pub fn get_status_snapshot(&self) -> VoiceStatusSnapshot {
        let telemetry: AudioTelemetry = if self.audio_enabled {
            self.audio.get_telemetry()
        } else {
            AudioTelemetry::default()
        };
        let Ok(st) = self.state.lock() else {
            return VoiceStatusSnapshot::default();
        };
        let server_host = st
            .voice_target
            .as_ref()
            .map(|(h, p)| format!("{h}:{p}"))
            .or_else(|| {
                if st.session_kind == SessionKind::Remote {
                    st.mc_server_host.clone()
                } else {
                    None
                }
            });

        VoiceStatusSnapshot {
            connected: st.authenticated && st.udp_connected,
            compat_version: st.compat_version,
            server_host,
            self_uuid: st.secret_data.as_ref().map(|s| format_uuid(s.player_uuid)),
            backend_name: telemetry.backend_name,
            transmitting: telemetry.transmitting,
            whispering: telemetry.whispering,
            mic_level_db: telemetry.mic_level_db,
            talking_uuids: telemetry.talking_uuids,
            whispering_uuids: telemetry.whispering_uuids,
            players: st.players.values().cloned().collect(),
            groups: st.groups.values().cloned().collect(),
            my_group_id: st.my_group_id.clone(),
            groups_enabled: st.secret_data.as_ref().is_some_and(|s| s.groups_enabled),
            last_error: st.last_error.clone().or(telemetry.last_audio_error),
            last_notice: st.last_notice.clone(),
        }
    }

    fn start_udp_worker(
        &self,
        secret_data: SvcSecretData,
        voice_target: (String, u16),
        compat: i32,
        cipher_mode: SvcCipherMode,
        session_gen: u64,
    ) {
        let resolved_addr = match resolve_voice_target(&voice_target.0, voice_target.1) {
            Ok(addr) => addr,
            Err(err) => {
                if let Ok(mut st) = self.state.lock()
                    && st.session_gen == session_gen
                {
                    st.last_error = Some(err);
                    st.authenticated = false;
                    st.udp_connected = false;
                    st.reconnect_at = Some(Instant::now() + st.reconnect_delay);
                    st.reconnect_needs_secret = false;
                }
                return;
            }
        };

        let sock = match bind_udp_for(&resolved_addr) {
            Ok(s) => s,
            Err(err) => {
                if let Ok(mut st) = self.state.lock()
                    && st.session_gen == session_gen
                {
                    st.last_error = Some(format!("UDP bind error: {err}"));
                }
                return;
            }
        };
        let _ = sock.set_read_timeout(Some(Duration::from_millis(80)));
        let sender_sock = match sock.try_clone() {
            Ok(s) => s,
            Err(err) => {
                if let Ok(mut st) = self.state.lock()
                    && st.session_gen == session_gen
                {
                    st.last_error = Some(format!("UDP socket clone error: {err}"));
                }
                return;
            }
        };

        let header_id = if compat >= 21 {
            secret_data.connection_id
        } else {
            secret_data.player_uuid
        };
        let stop = Arc::new(AtomicBool::new(false));
        let handle = UdpHandle {
            socket: sender_sock,
            target: resolved_addr,
            header_id,
            secret: secret_data.secret,
            compat_version: compat,
            cipher_mode,
            sequence: 0,
            stop_packet_sent: true,
        };

        if let Ok(mut tx) = self.udp_tx.lock() {
            *tx = None;
        }
        {
            let Ok(mut st) = self.state.lock() else {
                return;
            };
            if st.session_gen != session_gen {
                return;
            }
            if let Some(prev) = st.udp_stop.take() {
                prev.store(true, Ordering::Release);
            }
            st.udp_stop = Some(Arc::clone(&stop));
            st.authenticated = false;
            st.udp_connected = false;
        }

        let ctx = UdpWorkerCtx {
            state: Arc::clone(&self.state),
            udp_tx: Arc::clone(&self.udp_tx),
            audio: Arc::clone(&self.audio),
            active_gen: Arc::clone(&self.active_gen),
            stop,
            socket: sock,
            target: resolved_addr,
            secret_data,
            header_id,
            compat,
            cipher_mode,
            session_gen,
            pending_sender: Some(handle),
        };

        let _ = std::thread::Builder::new()
            .name("hzn-voice-udp".to_owned())
            .spawn(move || run_udp_worker(ctx));
    }
}

struct UdpWorkerCtx {
    state: Arc<Mutex<SvcProtocolState>>,
    udp_tx: Arc<Mutex<Option<UdpHandle>>>,
    audio: Arc<AudioEngine>,
    active_gen: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    socket: UdpSocket,
    target: SocketAddr,
    secret_data: SvcSecretData,
    header_id: u128,
    compat: i32,
    cipher_mode: SvcCipherMode,
    session_gen: u64,
    pending_sender: Option<UdpHandle>,
}

fn resolve_voice_target(host: &str, port: u16) -> Result<SocketAddr, String> {
    let addrs: Vec<SocketAddr> = (host, port)
        .to_socket_addrs()
        .map_err(|e| format!("DNS failed for {host}:{port}: {e}"))?
        .collect();
    addrs
        .iter()
        .copied()
        .find(SocketAddr::is_ipv4)
        .or_else(|| addrs.into_iter().next())
        .ok_or_else(|| format!("No addresses resolved for {host}:{port}"))
}

fn bind_udp_for(target: &SocketAddr) -> Result<UdpSocket, std::io::Error> {
    match target {
        SocketAddr::V4(_) => UdpSocket::bind("0.0.0.0:0"),
        SocketAddr::V6(_) => UdpSocket::bind("[::]:0"),
    }
}

fn send_udp_datagram(ctx: &UdpWorkerCtx, msg: &SvcUdpMessage) -> Result<(), String> {
    let datagram = encode_client_udp_datagram(
        ctx.header_id,
        &ctx.secret_data.secret,
        msg,
        ctx.compat,
        ctx.cipher_mode,
    )?;
    ctx.socket
        .send_to(&datagram, ctx.target)
        .map(|_| ())
        .map_err(|e| format!("SVC UDP send error: {e}"))
}

fn run_udp_worker(mut ctx: UdpWorkerCtx) {
    let mut authenticated = false;
    let mut connected = false;
    let mut auth_nonce: Option<[u8; 16]> = None;
    let mut last_auth_sent = Instant::now() - Duration::from_secs(2);
    let mut last_keep_alive = Instant::now();
    let keep_alive_timeout = Duration::from_millis(ctx.secret_data.keep_alive_ms.saturating_mul(10));
    let mut recv_buf = [0u8; 4096];

    while !ctx.stop.load(Ordering::Acquire) && ctx.active_gen.load(Ordering::Acquire) == ctx.session_gen
    {
        let now = Instant::now();
        if (!authenticated || !connected) && now.duration_since(last_auth_sent) >= Duration::from_secs(1) {
            last_auth_sent = now;
            let msg = if !authenticated {
                SvcUdpMessage::Authenticate {
                    player_uuid: Some(ctx.secret_data.player_uuid),
                    secret: Some(ctx.secret_data.secret),
                }
            } else {
                SvcUdpMessage::ConnectionCheck { nonce: auth_nonce }
            };
            if let Err(err) = send_udp_datagram(&ctx, &msg) {
                trigger_udp_reconnect(&ctx, err, false);
                return;
            }
        }

        if connected && now.duration_since(last_keep_alive) > keep_alive_timeout {
            trigger_udp_reconnect(&ctx, "SVC UDP keep-alive timeout".to_owned(), true);
            return;
        }

        match ctx.socket.recv_from(&mut recv_buf) {
            Ok((len, _addr)) => {
                let Ok(Some(msg)) = decode_server_udp_datagram(
                    &recv_buf[..len],
                    &ctx.secret_data.secret,
                    ctx.compat,
                    ctx.cipher_mode,
                ) else {
                    continue;
                };

                if connected
                    && matches!(
                        msg,
                        SvcUdpMessage::KeepAlive
                            | SvcUdpMessage::Ping { .. }
                            | SvcUdpMessage::PlayerSound { .. }
                            | SvcUdpMessage::GroupSound { .. }
                            | SvcUdpMessage::LocationSound { .. }
                    )
                {
                    last_keep_alive = Instant::now();
                }

                match msg {
                    SvcUdpMessage::AuthenticateAck { nonce } => {
                        if !authenticated {
                            authenticated = true;
                            auth_nonce = nonce;
                            if let Ok(mut st) = ctx.state.lock()
                                && st.session_gen == ctx.session_gen
                            {
                                st.authenticated = true;
                            }
                            let _ = send_udp_datagram(&ctx, &SvcUdpMessage::ConnectionCheck { nonce });
                        }
                    }
                    SvcUdpMessage::ConnectionCheckAck => {
                        if authenticated && !connected {
                            connected = true;
                            last_keep_alive = Instant::now();
                            if let Some(handle) = ctx.pending_sender.take()
                                && let Ok(mut tx) = ctx.udp_tx.lock()
                            {
                                *tx = Some(handle);
                            }
                            if let Ok(mut st) = ctx.state.lock()
                                && st.session_gen == ctx.session_gen
                            {
                                st.udp_connected = true;
                                st.last_error = None;
                                st.last_notice = Some(format!("SVC UDP connected (v{})", ctx.compat));
                            }
                        }
                    }
                    SvcUdpMessage::KeepAlive => {
                        last_keep_alive = Instant::now();
                        let _ = send_udp_datagram(&ctx, &SvcUdpMessage::KeepAlive);
                    }
                    SvcUdpMessage::Ping { raw_body } => {
                        let _ = send_udp_datagram(&ctx, &SvcUdpMessage::Ping { raw_body });
                    }
                    SvcUdpMessage::PlayerSound {
                        channel_id,
                        sender,
                        data,
                        sequence_number,
                        distance,
                        whispering,
                    } => {
                        ctx.audio.push_incoming(IncomingAudioFrame {
                            channel_id,
                            sender_uuid: sender,
                            opus_data: data,
                            sequence: sequence_number,
                            kind: SoundKind::Player {
                                distance,
                                whispering,
                            },
                        });
                    }
                    SvcUdpMessage::GroupSound {
                        channel_id,
                        sender,
                        data,
                        sequence_number,
                    } => {
                        ctx.audio.push_incoming(IncomingAudioFrame {
                            channel_id,
                            sender_uuid: sender,
                            opus_data: data,
                            sequence: sequence_number,
                            kind: SoundKind::Group,
                        });
                    }
                    SvcUdpMessage::LocationSound {
                        channel_id,
                        sender,
                        location,
                        data,
                        sequence_number,
                        distance,
                    } => {
                        ctx.audio.push_incoming(IncomingAudioFrame {
                            channel_id,
                            sender_uuid: sender,
                            opus_data: data,
                            sequence: sequence_number,
                            kind: SoundKind::Location {
                                pos: location,
                                distance,
                            },
                        });
                    }
                    SvcUdpMessage::Mic { .. }
                    | SvcUdpMessage::Authenticate { .. }
                    | SvcUdpMessage::ConnectionCheck { .. } => {}
                }
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted) => {}
            Err(e) => {
                if !ctx.stop.load(Ordering::Acquire) {
                    trigger_udp_reconnect(&ctx, format!("SVC UDP recv error: {e}"), false);
                }
                return;
            }
        }
    }
}

fn trigger_udp_reconnect(ctx: &UdpWorkerCtx, error_msg: String, request_fresh_secret: bool) {
    if let Ok(mut tx) = ctx.udp_tx.lock() {
        *tx = None;
    }
    if let Ok(mut st) = ctx.state.lock()
        && st.session_gen == ctx.session_gen
        && st.session_kind == SessionKind::Remote
    {
        st.authenticated = false;
        st.udp_connected = false;
        st.last_error = Some(error_msg);
        st.reconnect_needs_secret = request_fresh_secret;
        st.reconnect_at = Some(Instant::now() + st.reconnect_delay);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::svc_packets::{
        decode_client_udp_datagram_header, decode_svc_udp_inner, encode_secret_packet,
        encode_server_udp_datagram,
    };
    use crate::wire::ByteReader;

    #[test]
    fn native_svc_client_completes_handshake_udp_audio_and_subserver_switch() {
        let secret = [0x5au8; 16];
        let player_uuid = 0x1111_1111_2222_4333_8444_5555_5555_5555_u128;
        let conn_id = 0xaaaa_bbbb_4ccc_8ddd_eeee_eeee_eeee_eeee_u128;
        let nonce = [0x99u8; 16];

        let udp_server = UdpSocket::bind("127.0.0.1:0").unwrap();
        udp_server
            .set_read_timeout(Some(Duration::from_millis(50)))
            .unwrap();
        let udp_port = udp_server.local_addr().unwrap().port();

        let stop_srv = Arc::new(AtomicBool::new(false));
        let stop_srv_thread = Arc::clone(&stop_srv);
        let mic_received = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
        let mic_received_srv = Arc::clone(&mic_received);

        let srv_handle = std::thread::spawn(move || {
            let mut buf = [0u8; 2048];
            while !stop_srv_thread.load(Ordering::Acquire) {
                let Ok((len, peer)) = udp_server.recv_from(&mut buf) else {
                    continue;
                };
                let Some((hdr_id, enc)) = decode_client_udp_datagram_header(&buf[..len]) else {
                    continue;
                };
                assert_eq!(hdr_id, conn_id);
                let plain = crate::crypto::decrypt_svc_payload(&secret, &enc, SvcCipherMode::Gcm).unwrap();
                match decode_svc_udp_inner(&plain, 21).unwrap() {
                    SvcUdpMessage::Authenticate { .. } => {
                        let ack = encode_server_udp_datagram(
                            &secret,
                            &SvcUdpMessage::AuthenticateAck { nonce: Some(nonce) },
                            21,
                            SvcCipherMode::Gcm,
                        )
                        .unwrap();
                        let _ = udp_server.send_to(&ack, peer);
                    }
                    SvcUdpMessage::ConnectionCheck { nonce: n } => {
                        assert_eq!(n, Some(nonce));
                        let ack = encode_server_udp_datagram(
                            &secret,
                            &SvcUdpMessage::ConnectionCheckAck,
                            21,
                            SvcCipherMode::Gcm,
                        )
                        .unwrap();
                        let _ = udp_server.send_to(&ack, peer);
                    }
                    SvcUdpMessage::Mic { data, .. } => {
                        mic_received_srv.lock().unwrap().push(data);
                    }
                    _ => {}
                }
            }
        });

        let client = SvcClient::new(false);
        client.set_test_timings(
            Duration::from_millis(5),
            Duration::from_millis(10),
            Duration::from_millis(50),
        );
        client.ensure_remote_session(Some("127.0.0.1".to_owned()), PreferredCompat::Auto);
        client.on_server_registered_channels(&[
            "voicechat:secret".to_owned(),
            "voicechat:client_state".to_owned(),
        ]);

        let outgoing = client.tick_timers_and_drain();
        assert_eq!(outgoing[0].0, "minecraft:register");
        assert_eq!(outgoing[1].0, "voicechat:request_secret");
        assert_eq!(ByteReader::new(&outgoing[1].1).read_i32().unwrap(), 21);

        let secret_pkt = encode_secret_packet(
            &SvcSecretData {
                secret,
                connection_id: conn_id,
                server_port: udp_port,
                player_uuid,
                codec: SvcCodecMode::Voip,
                voice_chat_distance: 48.0,
                keep_alive_ms: 1000,
                groups_enabled: true,
                voice_host: String::new(),
            },
            21,
        );
        client.on_server_plugin_payload("voicechat:secret", &secret_pkt);

        let deadline = Instant::now() + Duration::from_secs(3);
        while !client.get_status_snapshot().connected && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(client.get_status_snapshot().connected);

        let drained_state = client.tick_timers_and_drain();
        assert!(drained_state.iter().any(|(c, _)| c == "voicechat:client_state"));

        client.test_send_mic_frame(&[0xf8, 0xff, 0xfe, 1, 2, 3], true);
        let mic_deadline = Instant::now() + Duration::from_secs(2);
        while mic_received.lock().unwrap().is_empty() && Instant::now() < mic_deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(mic_received.lock().unwrap().len(), 1);

        // Velocity sub-server switch resets previous session cleanly and starts fresh probes
        client.on_subserver_switch(None);
        assert!(!client.get_status_snapshot().connected);
        std::thread::sleep(Duration::from_millis(15));
        let re_outgoing = client.tick_timers_and_drain();
        assert!(re_outgoing.iter().any(|(c, _)| c == "minecraft:register"));
        assert!(re_outgoing.iter().any(|(c, _)| c == "voicechat:request_secret"));

        client.end_session();
        stop_srv.store(true, Ordering::Release);
        let _ = srv_handle.join();
    }

    #[test]
    fn proactive_fallback_negotiates_v18_cbc() {
        let secret = [0x12u8; 16];
        let player_uuid = 0x1111_1111_2222_4333_8444_5555_5555_5555_u128;
        let udp_server = UdpSocket::bind("127.0.0.1:0").unwrap();
        udp_server
            .set_read_timeout(Some(Duration::from_millis(50)))
            .unwrap();
        let udp_port = udp_server.local_addr().unwrap().port();
        let stop_srv = Arc::new(AtomicBool::new(false));
        let stop_srv_thread = Arc::clone(&stop_srv);

        let srv_handle = std::thread::spawn(move || {
            let mut buf = [0u8; 2048];
            while !stop_srv_thread.load(Ordering::Acquire) {
                let Ok((len, peer)) = udp_server.recv_from(&mut buf) else {
                    continue;
                };
                let Some((hdr_id, enc)) = decode_client_udp_datagram_header(&buf[..len]) else {
                    continue;
                };
                assert_eq!(hdr_id, player_uuid);
                let plain = crate::crypto::decrypt_svc_payload(&secret, &enc, SvcCipherMode::Cbc).unwrap();
                match decode_svc_udp_inner(&plain, 18).unwrap() {
                    SvcUdpMessage::Authenticate { .. } => {
                        let ack = encode_server_udp_datagram(
                            &secret,
                            &SvcUdpMessage::AuthenticateAck { nonce: None },
                            18,
                            SvcCipherMode::Cbc,
                        )
                        .unwrap();
                        let _ = udp_server.send_to(&ack, peer);
                    }
                    SvcUdpMessage::ConnectionCheck { .. } => {
                        let ack = encode_server_udp_datagram(
                            &secret,
                            &SvcUdpMessage::ConnectionCheckAck,
                            18,
                            SvcCipherMode::Cbc,
                        )
                        .unwrap();
                        let _ = udp_server.send_to(&ack, peer);
                    }
                    _ => {}
                }
            }
        });

        let client = SvcClient::new(false);
        client.set_test_timings(
            Duration::from_millis(5),
            Duration::from_millis(10),
            Duration::from_millis(50),
        );
        client.ensure_remote_session(Some("127.0.0.1".to_owned()), PreferredCompat::Auto);

        let mut versions = Vec::new();
        let wait_deadline = Instant::now() + Duration::from_secs(2);
        while versions.len() < 3 && Instant::now() < wait_deadline {
            for (ch, data) in client.tick_timers_and_drain() {
                if ch == "voicechat:request_secret" {
                    versions.push(ByteReader::new(&data).read_i32().unwrap());
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(versions, vec![20, 21, 18]);

        let secret18 = encode_secret_packet(
            &SvcSecretData {
                secret,
                connection_id: player_uuid,
                server_port: udp_port,
                player_uuid,
                codec: SvcCodecMode::Voip,
                voice_chat_distance: 48.0,
                keep_alive_ms: 1000,
                groups_enabled: true,
                voice_host: String::new(),
            },
            18,
        );
        client.on_server_plugin_payload("voicechat:secret", &secret18);

        let deadline = Instant::now() + Duration::from_secs(3);
        while !client.get_status_snapshot().connected && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(client.get_status_snapshot().connected);
        assert_eq!(client.get_status_snapshot().compat_version, 18);

        client.end_session();
        stop_srv.store(true, Ordering::Release);
        let _ = srv_handle.join();
    }

    #[test]
    fn singleplayer_then_remote_uses_real_server_host_not_loopback() {
        let client = SvcClient::new(false);
        client.set_test_timings(
            Duration::from_millis(5),
            Duration::from_millis(10),
            Duration::from_millis(50),
        );
        client.ensure_singleplayer_session();
        std::thread::sleep(Duration::from_millis(15));
        assert!(client.tick_timers_and_drain().is_empty());

        client.ensure_remote_session(
            Some("play.example.invalid".to_owned()),
            PreferredCompat::Auto,
        );
        let secret_pkt = encode_secret_packet(
            &SvcSecretData {
                secret: [0x33u8; 16],
                connection_id: 0x0102_0304_4506_8708_090a_0b0c_0d0e_0f10_u128,
                server_port: 25108,
                player_uuid: 0x1111_1111_2222_4333_8444_5555_5555_5555_u128,
                codec: SvcCodecMode::Voip,
                voice_chat_distance: 48.0,
                keep_alive_ms: 1000,
                groups_enabled: true,
                voice_host: String::new(),
            },
            21,
        );
        client.on_server_plugin_payload("voicechat:secret", &secret_pkt);

        let snap = client.get_status_snapshot();
        assert_eq!(snap.server_host.as_deref(), Some("play.example.invalid:25108"));
        assert!(
            snap.last_notice
                .as_deref()
                .is_some_and(|m| m.contains("play.example.invalid:25108"))
        );

        client.end_session();
    }

    #[test]
    fn buffers_early_register_and_secret_until_remote_session_starts() {
        let client = SvcClient::new(false);
        client.set_test_timings(
            Duration::from_millis(500),
            Duration::from_millis(500),
            Duration::from_millis(50),
        );
        client.on_server_registered_channels(&[
            "voicechat:secret".to_owned(),
            "voicechat:client_state".to_owned(),
        ]);

        client.ensure_remote_session(Some("127.0.0.1".to_owned()), PreferredCompat::Auto);
        let outgoing = client.tick_timers_and_drain();
        assert!(outgoing.iter().any(|(ch, _)| ch == "minecraft:register"));
        assert!(outgoing.iter().any(|(ch, _)| ch == "voicechat:request_secret"));

        let secret_pkt = encode_secret_packet(
            &SvcSecretData {
                secret: [0x44u8; 16],
                connection_id: 0x0102_0304_4506_8708_090a_0b0c_0d0e_0f10_u128,
                server_port: 25108,
                player_uuid: 0x1111_1111_2222_4333_8444_5555_5555_5555_u128,
                codec: SvcCodecMode::Voip,
                voice_chat_distance: 48.0,
                keep_alive_ms: 1000,
                groups_enabled: false,
                voice_host: String::new(),
            },
            21,
        );
        client.on_server_plugin_payload("voicechat:secret", &secret_pkt);
        assert_eq!(
            client.get_status_snapshot().server_host.as_deref(),
            Some("127.0.0.1:25108")
        );

        // Late real host upgrades the loopback address & target cleanly.
        client.ensure_remote_session(
            Some("voice.example.invalid".to_owned()),
            PreferredCompat::Auto,
        );
        assert_eq!(
            client.get_status_snapshot().server_host.as_deref(),
            Some("voice.example.invalid:25108")
        );

        client.end_session();
    }

    #[test]
    fn create_group_while_unconnected_reports_not_connected() {
        let client = SvcClient::new(false);
        client.ensure_singleplayer_session();
        client.create_group("Horizon", None, GroupType::Normal);
        assert_eq!(
            client.get_status_snapshot().last_notice.as_deref(),
            Some("Not connected to a voice server")
        );
        client.end_session();
    }

    #[test]
    fn velocity_register_without_update_state_defaults_to_v20_and_keeps_fallback() {
        let secret = [0x77u8; 16];
        let player_uuid = 0x1111_2222_3333_4444_8555_6666_7777_8888_u128;
        let udp_server = UdpSocket::bind("127.0.0.1:0").unwrap();
        udp_server
            .set_read_timeout(Some(Duration::from_millis(50)))
            .unwrap();
        let udp_port = udp_server.local_addr().unwrap().port();
        let stop_srv = Arc::new(AtomicBool::new(false));
        let stop_srv_thread = Arc::clone(&stop_srv);

        let srv_handle = std::thread::spawn(move || {
            let mut buf = [0u8; 2048];
            while !stop_srv_thread.load(Ordering::Acquire) {
                let Ok((len, peer)) = udp_server.recv_from(&mut buf) else {
                    continue;
                };
                let Some((hdr_id, enc)) = decode_client_udp_datagram_header(&buf[..len]) else {
                    continue;
                };
                assert_eq!(hdr_id, player_uuid);
                let plain =
                    crate::crypto::decrypt_svc_payload(&secret, &enc, SvcCipherMode::Gcm).unwrap();
                match decode_svc_udp_inner(&plain, 20).unwrap() {
                    SvcUdpMessage::Authenticate {
                        player_uuid: Some(u),
                        secret: Some(s),
                    } => {
                        assert_eq!(u, player_uuid);
                        assert_eq!(s, secret);
                        let ack = encode_server_udp_datagram(
                            &secret,
                            &SvcUdpMessage::AuthenticateAck { nonce: None },
                            20,
                            SvcCipherMode::Gcm,
                        )
                        .unwrap();
                        let _ = udp_server.send_to(&ack, peer);
                    }
                    SvcUdpMessage::ConnectionCheck { nonce: None } => {
                        let ack = encode_server_udp_datagram(
                            &secret,
                            &SvcUdpMessage::ConnectionCheckAck,
                            20,
                            SvcCipherMode::Gcm,
                        )
                        .unwrap();
                        let _ = udp_server.send_to(&ack, peer);
                    }
                    _ => {}
                }
            }
        });

        // 1) Velocity proxy registers only `voicechat:request_secret` and `voicechat:secret`.
        let client = SvcClient::new(false);
        client.set_test_timings(
            Duration::from_millis(5),
            Duration::from_millis(15),
            Duration::from_millis(50),
        );
        client.ensure_remote_session(Some("127.0.0.1".to_owned()), PreferredCompat::Auto);
        client.on_server_registered_channels(&[
            "voicechat:request_secret".to_owned(),
            "voicechat:secret".to_owned(),
        ]);

        let outgoing = client.tick_timers_and_drain();
        assert_eq!(outgoing[0].0, "minecraft:register");
        assert_eq!(outgoing[1].0, "voicechat:request_secret");
        assert_eq!(ByteReader::new(&outgoing[1].1).read_i32().unwrap(), 20);

        let secret20 = encode_secret_packet(
            &SvcSecretData {
                secret,
                connection_id: player_uuid,
                server_port: udp_port,
                player_uuid,
                codec: SvcCodecMode::Voip,
                voice_chat_distance: 48.0,
                keep_alive_ms: 1000,
                groups_enabled: true,
                voice_host: String::new(),
            },
            20,
        );
        client.on_server_plugin_payload("voicechat:secret", &secret20);

        let deadline = Instant::now() + Duration::from_secs(3);
        while !client.get_status_snapshot().connected && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(client.get_status_snapshot().connected);
        assert_eq!(client.get_status_snapshot().compat_version, 20);

        let drained = client.tick_timers_and_drain();
        assert!(drained.iter().any(|(c, _)| c == "voicechat:update_state"));
        client.end_session();

        // 2) If a Velocity-proxied server ignores v20, fallback continues to v21 and v18.
        let fallback = SvcClient::new(false);
        fallback.set_test_timings(
            Duration::from_millis(5),
            Duration::from_millis(10),
            Duration::from_millis(50),
        );
        fallback.ensure_remote_session(Some("127.0.0.1".to_owned()), PreferredCompat::Auto);
        fallback.on_server_registered_channels(&[
            "voicechat:request_secret".to_owned(),
            "voicechat:secret".to_owned(),
        ]);
        let mut probed = Vec::new();
        let probe_deadline = Instant::now() + Duration::from_secs(2);
        while probed.len() < 3 && Instant::now() < probe_deadline {
            for (ch, data) in fallback.tick_timers_and_drain() {
                if ch == "voicechat:request_secret" {
                    probed.push(ByteReader::new(&data).read_i32().unwrap());
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(probed, vec![20, 21, 18]);
        fallback.end_session();

        stop_srv.store(true, Ordering::Release);
        let _ = srv_handle.join();
    }
}
