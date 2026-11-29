//! Pure-Rust voice mod state, PTT toggle/hold latch, and menu interaction model.

use crate::ipc::{
    CompanionStatusMessage, IPC_VERSION, ListenerPoseDto, ModToCompanionMessage, SpatialPlayerDto,
};
use std::collections::{HashMap, VecDeque};

pub const MOD_ID: &str = "hzn_voice";
pub const MOD_VERSION: &str = "0.1.5";

pub const KEY_MENU: (&str, &str, &str) = ("menu", "key.hzn_voice.menu", "key.keyboard.v");
pub const KEY_PTT: (&str, &str, &str) = (
    "push_to_talk",
    "key.hzn_voice.push_to_talk",
    "key.keyboard.caps.lock",
);
pub const KEY_WHISPER: (&str, &str, &str) = ("whisper", "key.hzn_voice.whisper", "key.mouse.5");
pub const KEY_MUTE: (&str, &str, &str) = ("mute", "key.hzn_voice.mute", "key.keyboard.m");
pub const KEY_DEAFEN: (&str, &str, &str) = ("deafen", "key.hzn_voice.deafen", "key.keyboard.n");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IpcMode {
    Auto = 0,
    ProxyInBand = 1,
    DataFiles = 2,
}

impl IpcMode {
    pub fn from_choice(v: usize) -> Self {
        match v {
            1 => Self::ProxyInBand,
            2 => Self::DataFiles,
            _ => Self::Auto,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum MenuAction {
    ToggleMute,
    ToggleActivationMode,
    ToggleDeafen,
    ToggleEnabled,
    ToggleMicTest,
    CycleGroupType,
    CreateGroup,
    JoinGroup(String),
    LeaveGroup,
    Close,
}

#[derive(Clone, Debug)]
pub struct ClickRegion {
    pub rect: [f32; 4],
    pub action: MenuAction,
}

pub struct VoiceState {
    pub enabled: bool,
    pub ptt_toggle: bool,
    pub hud_visible: bool,
    pub nametag_icons: bool,
    pub ipc_mode: IpcMode,
    pub settings_loaded: bool,

    pub muted: bool,
    pub deafened: bool,
    pub mic_test: bool,

    pub ptt_latched: bool,
    pub prev_ptt_down: bool,
    pub whispering: bool,
    pub activation_override: Option<String>,
    pub activation_setting_choice: usize,

    pub proxy_in_band_seen: bool,
    pub file_ipc_peer_seen: bool,
    pub last_inbox_seq: u64,
    pub last_payload_seq: u64,
    pub last_inbox_mtime_ms: u64,
    pub last_inbox_len: u64,
    pub last_file_write_tick: u64,
    pub next_out_seq: u64,
    pub tick_counter: u64,

    pub companion_status: CompanionStatusMessage,
    pub entity_to_uuid: HashMap<u32, String>,
    pub outbox_ring: VecDeque<ModToCompanionMessage>,
    pub pending_proxy_ipc: Vec<ModToCompanionMessage>,
    pub outbox_dirty: bool,
    pub outbox_urgent_dirty: bool,

    pub group_name_input: String,
    pub group_type_idx: usize,
    pub close_menu_requested: bool,
    pub menu_regions: Vec<ClickRegion>,
    pub last_control_sent: Option<(bool, bool, bool, bool, bool, bool, Option<String>)>,
    pub last_spatial_key: Option<(i32, i32, i32, i32, usize)>,
    pub last_svc_payload: Option<(String, String)>,
    pub last_notice: Option<String>,
}

impl Default for VoiceState {
    fn default() -> Self {
        Self {
            enabled: true,
            ptt_toggle: false,
            hud_visible: true,
            nametag_icons: true,
            ipc_mode: IpcMode::Auto,
            settings_loaded: false,
            muted: false,
            deafened: false,
            mic_test: false,
            ptt_latched: false,
            prev_ptt_down: false,
            whispering: false,
            activation_override: None,
            activation_setting_choice: 0,
            proxy_in_band_seen: false,
            file_ipc_peer_seen: false,
            last_inbox_seq: 0,
            last_payload_seq: 0,
            last_inbox_mtime_ms: 0,
            last_inbox_len: 0,
            last_file_write_tick: 0,
            next_out_seq: 1,
            tick_counter: 0,
            companion_status: CompanionStatusMessage::default(),
            entity_to_uuid: HashMap::new(),
            outbox_ring: VecDeque::with_capacity(32),
            pending_proxy_ipc: Vec::new(),
            outbox_dirty: false,
            outbox_urgent_dirty: false,
            group_name_input: "Horizon".to_owned(),
            group_type_idx: 0,
            close_menu_requested: false,
            menu_regions: Vec::new(),
            last_control_sent: None,
            last_spatial_key: None,
            last_svc_payload: None,
            last_notice: None,
        }
    }
}

impl VoiceState {
    pub fn next_seq(&mut self) -> u64 {
        let s = self.next_out_seq;
        self.next_out_seq += 1;
        s
    }

    pub fn effective_activation_mode(&self) -> &str {
        self.activation_override
            .as_deref()
            .or(self.companion_status.activation_mode.as_deref())
            .unwrap_or("vad")
    }

    pub fn push_ipc(&mut self, msg: ModToCompanionMessage) {
        match &msg {
            ModToCompanionMessage::Hello { .. } => {
                self.pending_proxy_ipc
                    .retain(|m| !matches!(m, ModToCompanionMessage::Hello { .. }));
                self.outbox_ring
                    .retain(|m| !matches!(m, ModToCompanionMessage::Hello { .. }));
                self.outbox_dirty = true;
                self.outbox_urgent_dirty = true;
            }
            ModToCompanionMessage::Spatial { .. } => {
                self.pending_proxy_ipc
                    .retain(|m| !matches!(m, ModToCompanionMessage::Spatial { .. }));
                self.outbox_ring
                    .retain(|m| !matches!(m, ModToCompanionMessage::Spatial { .. }));
                self.outbox_dirty = true;
            }
            ModToCompanionMessage::Control { .. } => {
                self.pending_proxy_ipc
                    .retain(|m| !matches!(m, ModToCompanionMessage::Control { .. }));
                self.outbox_ring
                    .retain(|m| !matches!(m, ModToCompanionMessage::Control { .. }));
                self.outbox_dirty = true;
                self.outbox_urgent_dirty = true;
            }
            ModToCompanionMessage::SvcServerPayload { channel, .. } => {
                if channel == "minecraft:register"
                    || channel == "voicechat:states"
                    || channel == "voicechat:secret"
                {
                    let ch = channel.as_str();
                    self.pending_proxy_ipc.retain(|m| {
                        !matches!(m, ModToCompanionMessage::SvcServerPayload { channel: c, .. } if c == ch)
                    });
                    self.outbox_ring.retain(|m| {
                        !matches!(m, ModToCompanionMessage::SvcServerPayload { channel: c, .. } if c == ch)
                    });
                }
                self.outbox_dirty = true;
                if channel == "minecraft:register" || channel == "voicechat:secret" {
                    self.outbox_urgent_dirty = true;
                }
            }
            _ => {
                self.outbox_dirty = true;
                self.outbox_urgent_dirty = true;
            }
        }
        self.pending_proxy_ipc.push(msg.clone());
        while self.pending_proxy_ipc.len() > 32 {
            self.pending_proxy_ipc.remove(0);
        }
        self.outbox_ring.push_back(msg);
        while self.outbox_ring.len() > 12 {
            self.outbox_ring.pop_front();
        }
    }

    pub fn prune_acked_outbox(&mut self, ack_seq: u64) {
        if ack_seq > 0 && ack_seq < self.next_out_seq {
            self.outbox_ring.retain(|m| m.seq() > ack_seq);
        }
    }

    pub fn push_svc_server_payload(&mut self, channel: String, data_base64: String) {
        if self
            .last_svc_payload
            .as_ref()
            .is_some_and(|(c, d)| c == &channel && d == &data_base64)
        {
            return;
        }
        self.last_svc_payload = Some((channel.clone(), data_base64.clone()));
        let seq = self.next_seq();
        self.push_ipc(ModToCompanionMessage::SvcServerPayload {
            v: IPC_VERSION,
            seq,
            channel,
            data_base64,
        });
    }

    pub fn should_queue_spatial(
        &mut self,
        x: f64,
        y: f64,
        z: f64,
        yaw_deg: f32,
        player_count: usize,
        force_heartbeat: bool,
    ) -> bool {
        let key = (
            (x * 4.0) as i32,
            (y * 4.0) as i32,
            (z * 4.0) as i32,
            (yaw_deg / 3.0) as i32,
            player_count,
        );
        if force_heartbeat || self.last_spatial_key != Some(key) {
            self.last_spatial_key = Some(key);
            true
        } else {
            false
        }
    }

    pub fn update_ptt(&mut self, down: bool, playing: bool) {
        if !playing {
            if !self.ptt_toggle {
                self.ptt_latched = false;
            }
            self.prev_ptt_down = down;
            self.whispering = false;
            return;
        }
        if self.ptt_toggle {
            if down && !self.prev_ptt_down {
                self.ptt_latched = !self.ptt_latched;
            }
        } else {
            self.ptt_latched = down;
        }
        self.prev_ptt_down = down;
    }

    pub fn maybe_queue_control(&mut self) {
        let current = (
            self.ptt_latched,
            self.whispering,
            self.muted,
            self.deafened,
            !self.enabled,
            self.mic_test,
            self.activation_override.clone(),
        );
        if self.last_control_sent != Some(current.clone()) {
            self.last_control_sent = Some(current.clone());
            let seq = self.next_seq();
            self.push_ipc(ModToCompanionMessage::Control {
                v: IPC_VERSION,
                seq,
                ptt_active: current.0,
                whispering: current.1,
                muted: current.2,
                deafened: current.3,
                disabled: current.4,
                mic_test: current.5,
                activation_mode: current.6,
            });
        }
    }

    pub fn queue_spatial(&mut self, listener: ListenerPoseDto, dimension: String, players: Vec<SpatialPlayerDto>) {
        let seq = self.next_seq();
        self.push_ipc(ModToCompanionMessage::Spatial {
            v: IPC_VERSION,
            seq,
            listener,
            dimension,
            players,
        });
    }

    pub fn selected_group_type_str(&self) -> &'static str {
        match self.group_type_idx % 3 {
            1 => "open",
            2 => "isolated",
            _ => "normal",
        }
    }

    pub fn selected_group_type_label(&self) -> &'static str {
        match self.group_type_idx % 3 {
            1 => "Open",
            2 => "Isolated",
            _ => "Normal",
        }
    }

    pub fn handle_menu_click(&mut self, mouse: [f32; 2]) -> bool {
        let clicked = self
            .menu_regions
            .iter()
            .find(|r| {
                mouse[0] >= r.rect[0]
                    && mouse[0] <= r.rect[0] + r.rect[2]
                    && mouse[1] >= r.rect[1]
                    && mouse[1] <= r.rect[1] + r.rect[3]
            })
            .map(|r| r.action.clone());

        let Some(action) = clicked else {
            return false;
        };

        match action {
            MenuAction::ToggleMute => self.muted = !self.muted,
            MenuAction::ToggleActivationMode => {
                let next = if self.effective_activation_mode() == "vad" {
                    "ptt"
                } else {
                    "vad"
                };
                self.activation_override = Some(next.to_owned());
            }
            MenuAction::ToggleDeafen => self.deafened = !self.deafened,
            MenuAction::ToggleEnabled => self.enabled = !self.enabled,
            MenuAction::ToggleMicTest => self.mic_test = !self.mic_test,
            MenuAction::CycleGroupType => self.group_type_idx = (self.group_type_idx + 1) % 3,
            MenuAction::CreateGroup => {
                let name = self.group_name_input.trim().to_owned();
                if !name.is_empty() {
                    let seq = self.next_seq();
                    let gtype = self.selected_group_type_str().to_owned();
                    self.push_ipc(ModToCompanionMessage::GroupAction {
                        v: IPC_VERSION,
                        seq,
                        action: "create".to_owned(),
                        name: Some(name),
                        group_id: None,
                        password: None,
                        group_type: Some(gtype),
                    });
                }
            }
            MenuAction::JoinGroup(id) => {
                let seq = self.next_seq();
                self.push_ipc(ModToCompanionMessage::GroupAction {
                    v: IPC_VERSION,
                    seq,
                    action: "join".to_owned(),
                    name: None,
                    group_id: Some(id),
                    password: None,
                    group_type: None,
                });
            }
            MenuAction::LeaveGroup => {
                let seq = self.next_seq();
                self.push_ipc(ModToCompanionMessage::GroupAction {
                    v: IPC_VERSION,
                    seq,
                    action: "leave".to_owned(),
                    name: None,
                    group_id: None,
                    password: None,
                    group_type: None,
                });
            }
            MenuAction::Close => self.close_menu_requested = true,
        }
        self.maybe_queue_control();
        true
    }

    pub fn is_talking(&self, uuid: &str) -> bool {
        self.companion_status
            .talking_uuids
            .iter()
            .any(|id| id.eq_ignore_ascii_case(uuid))
    }

    pub fn reset_session(&mut self) {
        self.proxy_in_band_seen = false;
        self.settings_loaded = false;
        self.ptt_latched = false;
        self.prev_ptt_down = false;
        self.whispering = false;
        self.mic_test = false;
        self.entity_to_uuid.clear();
        self.companion_status = CompanionStatusMessage::default();
        self.last_control_sent = None;
        self.last_spatial_key = None;
        self.last_svc_payload = None;
        self.outbox_dirty = false;
        self.outbox_urgent_dirty = false;
        self.pending_proxy_ipc.clear();
        self.outbox_ring.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ptt_hold_and_toggle_behave_correctly() {
        let mut st = VoiceState::default();
        st.update_ptt(true, true);
        assert!(st.ptt_latched);
        st.update_ptt(false, true);
        assert!(!st.ptt_latched);

        st.ptt_toggle = true;
        st.update_ptt(true, true);
        assert!(st.ptt_latched);
        st.update_ptt(false, true);
        assert!(st.ptt_latched);
        st.update_ptt(true, true);
        assert!(!st.ptt_latched);
    }

    #[test]
    fn control_deduplicates_unchanged_state() {
        let mut st = VoiceState::default();
        st.maybe_queue_control();
        assert_eq!(st.outbox_ring.len(), 1);
        assert_eq!(st.outbox_ring.back().unwrap().seq(), 1);
        assert!(st.outbox_dirty);
        assert!(st.outbox_urgent_dirty);
        st.maybe_queue_control();
        assert_eq!(st.outbox_ring.len(), 1);
        assert_eq!(st.outbox_ring.back().unwrap().seq(), 1);
        st.muted = true;
        st.maybe_queue_control();
        assert_eq!(st.outbox_ring.len(), 1);
        assert_eq!(st.outbox_ring.back().unwrap().seq(), 2);
        assert!(st.outbox_dirty);
        assert!(st.outbox_urgent_dirty);
    }

    #[test]
    fn spatial_coalesces_and_deduplicates_stationary_pose() {
        let mut st = VoiceState::default();
        assert!(st.should_queue_spatial(10.0, 64.0, -5.0, 45.0, 1, false));
        assert!(!st.should_queue_spatial(10.05, 64.0, -5.05, 45.5, 1, false));
        assert!(st.should_queue_spatial(10.05, 64.0, -5.05, 45.5, 1, true));
        assert!(st.should_queue_spatial(12.0, 64.0, -5.0, 45.5, 1, false));

        st.queue_spatial(
            ListenerPoseDto {
                x: 1.0,
                y: 64.0,
                z: 2.0,
                yaw_deg: 0.0,
            },
            "minecraft:overworld".to_owned(),
            vec![],
        );
        st.queue_spatial(
            ListenerPoseDto {
                x: 2.0,
                y: 64.0,
                z: 3.0,
                yaw_deg: 10.0,
            },
            "minecraft:overworld".to_owned(),
            vec![],
        );
        assert_eq!(st.outbox_ring.len(), 1);
        assert_eq!(st.outbox_ring.back().unwrap().seq(), 2);
        assert_eq!(st.pending_proxy_ipc.len(), 1);
        assert!(st.outbox_dirty);
        assert!(!st.outbox_urgent_dirty);
    }

    #[test]
    fn svc_payload_deduplicates_and_separates_urgent_handshake() {
        let mut st = VoiceState::default();
        st.push_svc_server_payload("voicechat:state".to_owned(), "AAA=".to_owned());
        st.push_svc_server_payload("voicechat:state".to_owned(), "AAA=".to_owned());
        assert_eq!(st.outbox_ring.len(), 1);
        assert!(st.outbox_dirty);
        assert!(!st.outbox_urgent_dirty);

        st.push_svc_server_payload("voicechat:secret".to_owned(), "BBB=".to_owned());
        assert_eq!(st.outbox_ring.len(), 2);
        assert!(st.outbox_urgent_dirty);
    }

    #[test]
    fn menu_toggles_activation_mode_and_queues_control() {
        let mut st = VoiceState::default();
        assert_eq!(st.effective_activation_mode(), "vad");
        st.menu_regions.push(ClickRegion {
            rect: [0.0, 0.0, 40.0, 20.0],
            action: MenuAction::ToggleActivationMode,
        });
        assert!(st.handle_menu_click([10.0, 10.0]));
        assert_eq!(st.effective_activation_mode(), "ptt");
        match st.outbox_ring.back().unwrap() {
            ModToCompanionMessage::Control {
                activation_mode, ..
            } => assert_eq!(activation_mode.as_deref(), Some("ptt")),
            other => panic!("expected Control message, got {other:?}"),
        }
        assert!(st.handle_menu_click([10.0, 10.0]));
        assert_eq!(st.effective_activation_mode(), "vad");
    }

    #[test]
    fn prune_acked_outbox_and_coalesces_hello_and_svc_channels() {
        let mut st = VoiceState::default();
        let s1 = st.next_seq();
        st.push_ipc(ModToCompanionMessage::Hello {
            v: IPC_VERSION,
            seq: s1,
            mod_version: MOD_VERSION.to_owned(),
            player_uuid: None,
            player_name: None,
            server_address: None,
            transport: "files".to_owned(),
        });
        let s2 = st.next_seq();
        st.push_ipc(ModToCompanionMessage::Hello {
            v: IPC_VERSION,
            seq: s2,
            mod_version: MOD_VERSION.to_owned(),
            player_uuid: Some("u".to_owned()),
            player_name: Some("n".to_owned()),
            server_address: None,
            transport: "files".to_owned(),
        });
        st.push_svc_server_payload("voicechat:states".to_owned(), "A==".to_owned());
        st.push_svc_server_payload("voicechat:states".to_owned(), "B==".to_owned());
        st.push_svc_server_payload("voicechat:secret".to_owned(), "C==".to_owned());
        st.push_svc_server_payload("voicechat:secret".to_owned(), "D==".to_owned());
        // Only latest Hello, latest voicechat:states, and latest voicechat:secret remain
        assert_eq!(st.outbox_ring.len(), 3);
        assert_eq!(st.outbox_ring.front().unwrap().seq(), s2);

        // Stale ack_seq >= next_out_seq must not wipe fresh messages
        let stale_ack = st.next_out_seq + 50;
        st.prune_acked_outbox(stale_ack);
        assert_eq!(st.outbox_ring.len(), 3);

        // Valid ack_seq prunes acknowledged messages while keeping newer ones
        st.prune_acked_outbox(s2 + 2);
        assert_eq!(st.outbox_ring.len(), 1);
        assert_eq!(st.outbox_ring.back().unwrap().seq(), s2 + 4);
    }
}
