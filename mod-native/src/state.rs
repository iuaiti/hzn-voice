//! Pure-Rust voice mod state, PTT toggle/hold latch, and menu interaction model.

use crate::audio_engine::ActivationMode;
use crate::svc_client::VoiceStatusSnapshot;
use crate::svc_packets::GroupType;

pub const MOD_ID: &str = "hzn_voice";
pub const MOD_VERSION: &str = "0.2.11";;
pub const CONFIG_FILE_PATH: &str = "hzn_voice/config.toml";
pub const DEFAULT_GROUP_NAME: &str = "Horizon";
pub const MAX_GROUP_NAME_UTF16: usize = 24;

pub const KEY_MENU: (&str, &str, &str) = ("menu", "key.hzn_voice.menu", "key.keyboard.v");
pub const KEY_PTT: (&str, &str, &str) = (
    "push_to_talk",
    "key.hzn_voice.push_to_talk",
    "key.keyboard.caps.lock",
);
pub const KEY_WHISPER: (&str, &str, &str) = ("whisper", "key.hzn_voice.whisper", "key.mouse.5");
pub const KEY_MUTE: (&str, &str, &str) = ("mute", "key.hzn_voice.mute", "key.keyboard.m");
pub const KEY_DEAFEN: (&str, &str, &str) = ("deafen", "key.hzn_voice.deafen", "key.keyboard.n");

#[derive(Clone, Debug, PartialEq)]
pub enum MenuAction {
    ToggleMute,
    ToggleActivationMode,
    ToggleDeafen,
    ToggleEnabled,
    ToggleMicTest,
    AdjustVad(f32),
    AdjustMicGain(f32),
    CycleSvcCompat,
    CycleGroupType,
    CreateGroup,
    JoinGroup(u128),
    LeaveGroup,
    Close,
}

#[derive(Clone, Debug)]
pub struct ClickRegion {
    pub rect: [f32; 4],
    pub action: MenuAction,
}

pub enum OutgoingMenuCommand {
    None,
    CreateGroup {
        name: String,
        group_type: GroupType,
    },
    JoinGroup(u128),
    LeaveGroup,
}

pub struct VoiceState {
    pub enabled: bool,
    pub ptt_toggle: bool,
    pub hud_visible: bool,
    pub nametag_icons: bool,
    pub noise_suppression: bool,
    pub activation_mode: ActivationMode,
    pub vad_threshold_db: f32,
    pub mic_gain: f32,
    pub svc_compat_choice: usize,
    pub settings_loaded: bool,
    pub has_ever_loaded_settings: bool,
    pub settings_dirty: bool,

    pub muted: bool,
    pub deafened: bool,
    pub mic_test: bool,

    pub ptt_latched: bool,
    pub prev_ptt_down: bool,
    pub whispering: bool,

    pub status: VoiceStatusSnapshot,
    pub entity_to_uuid: Vec<(u32, String)>,
    pub uuid_to_entity: Vec<(u128, u32)>,

    pub group_name_input: String,
    pub group_type_idx: usize,
    pub close_menu_requested: bool,
    pub menu_regions: Vec<ClickRegion>,
}

impl Default for VoiceState {
    fn default() -> Self {
        Self {
            enabled: true,
            ptt_toggle: false,
            hud_visible: true,
            nametag_icons: true,
            noise_suppression: true,
            activation_mode: ActivationMode::Vad,
            vad_threshold_db: -45.0,
            mic_gain: 1.0,
            svc_compat_choice: 0,
            settings_loaded: false,
            has_ever_loaded_settings: false,
            settings_dirty: false,
            muted: false,
            deafened: false,
            mic_test: false,
            ptt_latched: false,
            prev_ptt_down: false,
            whispering: false,
            status: VoiceStatusSnapshot::default(),
            entity_to_uuid: Vec::new(),
            uuid_to_entity: Vec::new(),
            group_name_input: "Horizon".to_owned(),
            group_type_idx: 0,
            close_menu_requested: false,
            menu_regions: Vec::new(),
        }
    }
}

impl VoiceState {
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

    pub fn selected_group_type(&self) -> GroupType {
        match self.group_type_idx % 3 {
            1 => GroupType::Open,
            2 => GroupType::Isolated,
            _ => GroupType::Normal,
        }
    }

    pub fn selected_group_type_label(&self) -> &'static str {
        match self.group_type_idx % 3 {
            1 => "Open",
            2 => "Isolated",
            _ => "Normal",
        }
    }

    pub fn entity_uuid(&self, entity_id: u32) -> Option<&str> {
        self.entity_to_uuid
            .iter()
            .find(|(id, _)| *id == entity_id)
            .map(|(_, u)| u.as_str())
    }

    pub fn entity_for_uuid(&self, uuid_num: u128) -> Option<u32> {
        self.uuid_to_entity
            .iter()
            .find(|(u, _)| *u == uuid_num)
            .map(|(_, id)| *id)
    }

    pub fn remember_player_entity(&mut self, entity_id: u32, uuid_num: u128, uuid: String) {
        self.entity_to_uuid
            .retain(|(id, u)| *id != entity_id && !u.eq_ignore_ascii_case(&uuid));
        if self.entity_to_uuid.len() >= 256 {
            self.entity_to_uuid.remove(0);
        }
        self.entity_to_uuid.push((entity_id, uuid));

        self.uuid_to_entity
            .retain(|(u, id)| *u != uuid_num && *id != entity_id);
        if self.uuid_to_entity.len() >= 256 {
            self.uuid_to_entity.remove(0);
        }
        self.uuid_to_entity.push((uuid_num, entity_id));
    }

    pub fn is_talking(&self, uuid: &str) -> bool {
        self.status
            .talking_uuids
            .iter()
            .any(|id| id.eq_ignore_ascii_case(uuid))
    }

    pub fn is_whispering_uuid(&self, uuid: &str) -> bool {
        self.status
            .whispering_uuids
            .iter()
            .any(|id| id.eq_ignore_ascii_case(uuid))
    }

    pub fn resolve_player_for_render(
        &mut self,
        entity_id: u32,
        player_name: &str,
    ) -> Option<crate::hud::TagIconKind> {
        let cached_uuid = self.entity_uuid(entity_id).map(str::to_owned);
        let found = cached_uuid
            .as_deref()
            .and_then(|u| {
                self.status
                    .players
                    .iter()
                    .find(|p| p.uuid == u && p.name.eq_ignore_ascii_case(player_name))
            })
            .or_else(|| {
                self.status
                    .players
                    .iter()
                    .find(|p| p.name.eq_ignore_ascii_case(player_name))
            })
            .map(|p| (p.uuid_num, p.uuid.clone(), p.disabled, p.disconnected));

        let (uuid_num, uuid, disabled, disconnected) = found?;
        self.remember_player_entity(entity_id, uuid_num, uuid.clone());

        if self.is_talking(&uuid) {
            if self.is_whispering_uuid(&uuid) {
                Some(crate::hud::TagIconKind::Whispering)
            } else {
                Some(crate::hud::TagIconKind::Talking)
            }
        } else if disabled {
            Some(crate::hud::TagIconKind::Disabled)
        } else if disconnected {
            Some(crate::hud::TagIconKind::Disconnected)
        } else {
            None
        }
    }

    pub fn handle_menu_click(&mut self, mouse: [f32; 2]) -> (bool, OutgoingMenuCommand) {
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
            return (false, OutgoingMenuCommand::None);
        };

        let mut cmd = OutgoingMenuCommand::None;
        match action {
            MenuAction::ToggleMute => {
                self.muted = !self.muted;
                self.settings_dirty = true;
            }
            MenuAction::ToggleActivationMode => {
                self.activation_mode = if self.activation_mode == ActivationMode::Vad {
                    ActivationMode::Ptt
                } else {
                    ActivationMode::Vad
                };
                self.settings_dirty = true;
            }
            MenuAction::ToggleDeafen => {
                self.deafened = !self.deafened;
                self.settings_dirty = true;
            }
            MenuAction::ToggleEnabled => {
                self.enabled = !self.enabled;
                self.settings_dirty = true;
            }
            MenuAction::ToggleMicTest => self.mic_test = !self.mic_test,
            MenuAction::AdjustVad(delta) => {
                self.vad_threshold_db = (self.vad_threshold_db + delta).clamp(-60.0, -10.0).round();
                self.settings_dirty = true;
            }
            MenuAction::AdjustMicGain(delta) => {
                let stepped = ((self.mic_gain + delta) * 20.0).round() / 20.0;
                self.mic_gain = stepped.clamp(0.25, 3.0);
                self.settings_dirty = true;
            }
            MenuAction::CycleSvcCompat => {
                // Cycle cleanly: Auto (2.6 first) -> 2.6 only -> 2.7 only -> 2.5 only -> Auto
                self.svc_compat_choice = match self.svc_compat_choice {
                    0 => 2,
                    2 => 1,
                    1 => 3,
                    _ => 0,
                };
                self.settings_dirty = true;
            }
            MenuAction::CycleGroupType => {
                self.group_type_idx = (self.group_type_idx + 1) % 3;
                self.settings_dirty = true;
            }
            MenuAction::CreateGroup => {
                let name = self.group_name_input.trim().to_owned();
                if !name.is_empty() {
                    cmd = OutgoingMenuCommand::CreateGroup {
                        name,
                        group_type: self.selected_group_type(),
                    };
                }
            }
            MenuAction::JoinGroup(id) => cmd = OutgoingMenuCommand::JoinGroup(id),
            MenuAction::LeaveGroup => cmd = OutgoingMenuCommand::LeaveGroup,
            MenuAction::Close => self.close_menu_requested = true,
        }
        (true, cmd)
    }

    pub fn sanitized_group_name(&self) -> String {
        sanitize_group_name(&self.group_name_input)
    }

    pub fn to_config_toml(&self) -> String {
        let mode = if self.activation_mode == ActivationMode::Ptt {
            1
        } else {
            0
        };
        let escaped_group = escape_toml_string(&self.sanitized_group_name());
        format!(
            "# Horizon Voice (hzn_voice) persistent client configuration\n\
             enabled = {}\n\
             muted = {}\n\
             deafened = {}\n\
             ptt_toggle = {}\n\
             hud_visible = {}\n\
             nametag_icons = {}\n\
             noise_suppression = {}\n\
             activation_mode = {}\n\
             vad_threshold = {}\n\
             mic_gain = {:.2}\n\
             svc_compat = {}\n\
             group_name = \"{}\"\n\
             group_type = {}\n",
            self.enabled,
            self.muted,
            self.deafened,
            self.ptt_toggle,
            self.hud_visible,
            self.nametag_icons,
            self.noise_suppression,
            mode,
            self.vad_threshold_db.clamp(-60.0, -10.0).round() as i32,
            self.mic_gain.clamp(0.25, 3.0),
            self.svc_compat_choice.min(3),
            escaped_group,
            self.group_type_idx % 3,
        )
    }

    pub fn reset_session(&mut self) {
        self.settings_loaded = false;
        self.ptt_latched = false;
        self.prev_ptt_down = false;
        self.whispering = false;
        self.mic_test = false;
        self.entity_to_uuid.clear();
        self.uuid_to_entity.clear();
        self.status = VoiceStatusSnapshot::default();
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ParsedConfigFile {
    pub enabled: Option<bool>,
    pub muted: Option<bool>,
    pub deafened: Option<bool>,
    pub ptt_toggle: Option<bool>,
    pub hud_visible: Option<bool>,
    pub nametag_icons: Option<bool>,
    pub noise_suppression: Option<bool>,
    pub activation_mode: Option<u32>,
    pub vad_threshold: Option<f64>,
    pub mic_gain: Option<f64>,
    pub svc_compat: Option<u32>,
    pub group_name: Option<String>,
    pub group_type: Option<u32>,
}

pub fn sanitize_group_name(raw: &str) -> String {
    let mut out = String::new();
    let mut units = 0usize;
    for ch in raw.chars() {
        if ch.is_control() {
            continue;
        }
        let u = ch.len_utf16();
        if units + u > MAX_GROUP_NAME_UTF16 {
            break;
        }
        out.push(ch);
        units += u;
    }
    if out.trim().is_empty() {
        DEFAULT_GROUP_NAME.to_owned()
    } else {
        out
    }
}

fn escape_toml_string(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

fn parse_toml_string(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let inner = trimmed.strip_prefix('"')?.strip_suffix('"')?;
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next()? {
                '\\' => out.push('\\'),
                '"' => out.push('"'),
                'n' | 'r' | 't' => {}
                other => out.push(other),
            }
        } else if !ch.is_control() {
            out.push(ch);
        }
    }
    Some(out)
}

pub fn parse_config_toml(text: &str) -> ParsedConfigFile {
    let mut cfg = ParsedConfigFile::default();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((k, v)) = trimmed.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim();
        let parse_bool = |s: &str| match s {
            "true" => Some(true),
            "false" => Some(false),
            _ => None,
        };
        match key {
            "enabled" => cfg.enabled = parse_bool(val),
            "muted" => cfg.muted = parse_bool(val),
            "deafened" => cfg.deafened = parse_bool(val),
            "ptt_toggle" => cfg.ptt_toggle = parse_bool(val),
            "hud_visible" => cfg.hud_visible = parse_bool(val),
            "nametag_icons" => cfg.nametag_icons = parse_bool(val),
            "noise_suppression" => cfg.noise_suppression = parse_bool(val),
            "activation_mode" => {
                cfg.activation_mode = val.parse::<u32>().ok().filter(|&n| n <= 1);
            }
            "vad_threshold" => {
                cfg.vad_threshold = val
                    .parse::<f64>()
                    .ok()
                    .filter(|n| n.is_finite() && (-60.0..=-10.0).contains(n));
            }
            "mic_gain" => {
                cfg.mic_gain = val
                    .parse::<f64>()
                    .ok()
                    .filter(|n| n.is_finite() && (0.25..=3.0).contains(n));
            }
            "svc_compat" => {
                cfg.svc_compat = val.parse::<u32>().ok().filter(|&n| n <= 3);
            }
            "group_name" => {
                cfg.group_name = parse_toml_string(val).map(|s| sanitize_group_name(&s));
            }
            "group_type" => {
                cfg.group_type = val.parse::<u32>().ok().filter(|&n| n <= 2);
            }
            _ => {}
        }
    }
    cfg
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
    fn menu_toggles_activation_mode_and_emits_group_commands() {
        let mut st = VoiceState::default();
        assert_eq!(st.activation_mode, ActivationMode::Vad);
        st.menu_regions.push(ClickRegion {
            rect: [0.0, 0.0, 40.0, 20.0],
            action: MenuAction::ToggleActivationMode,
        });
        st.menu_regions.push(ClickRegion {
            rect: [50.0, 0.0, 40.0, 20.0],
            action: MenuAction::CreateGroup,
        });

        let (handled, _) = st.handle_menu_click([10.0, 10.0]);
        assert!(handled);
        assert_eq!(st.activation_mode, ActivationMode::Ptt);

        let (handled2, cmd) = st.handle_menu_click([60.0, 10.0]);
        assert!(handled2);
        assert!(matches!(cmd, OutgoingMenuCommand::CreateGroup { .. }));
    }

    #[test]
    fn resolve_player_for_render_maps_by_name_and_tracks_whisper() {
        use crate::hud::TagIconKind;
        use crate::svc_client::PlayerVoiceView;

        let mut st = VoiceState::default();
        let uuid_a = "11111111-1111-4111-8111-111111111111".to_owned();
        let uuid_b = "22222222-2222-4222-8222-222222222222".to_owned();
        let num_a = 0x1111_1111_1111_4111_8111_1111_1111_1111_u128;
        let num_b = 0x2222_2222_2222_4222_8222_2222_2222_2222_u128;

        st.status.connected = true;
        st.status.players = vec![
            PlayerVoiceView {
                uuid: uuid_a.clone(),
                uuid_num: num_a,
                name: "Alice".to_owned(),
                muted: false,
                disabled: false,
                disconnected: false,
                group_id: None,
            },
            PlayerVoiceView {
                uuid: uuid_b.clone(),
                uuid_num: num_b,
                name: "Bob".to_owned(),
                muted: false,
                disabled: true,
                disconnected: false,
                group_id: None,
            },
        ];
        st.status.talking_uuids = vec![uuid_a.clone()];
        st.status.whispering_uuids = vec![uuid_a];

        assert_eq!(
            st.resolve_player_for_render(77, "alice"),
            Some(TagIconKind::Whispering)
        );
        assert_eq!(st.entity_for_uuid(num_a), Some(77));
        assert_eq!(
            st.resolve_player_for_render(88, "Bob"),
            Some(TagIconKind::Disabled)
        );
        assert_eq!(st.entity_for_uuid(num_b), Some(88));
        assert_eq!(st.resolve_player_for_render(99, "Unknown"), None);
    }

    #[test]
    fn config_toml_round_trips_all_persistent_fields_and_sanitizes() {
        let st = VoiceState {
            enabled: false,
            muted: true,
            deafened: true,
            ptt_toggle: true,
            hud_visible: false,
            nametag_icons: false,
            noise_suppression: false,
            activation_mode: ActivationMode::Ptt,
            vad_threshold_db: -38.0,
            mic_gain: 1.45,
            svc_compat_choice: 2,
            group_name_input: "Team \"Alpha\" \\ 1".to_owned(),
            group_type_idx: 2,
            ..VoiceState::default()
        };

        let toml = st.to_config_toml();
        let parsed = parse_config_toml(&toml);
        assert_eq!(parsed.enabled, Some(false));
        assert_eq!(parsed.muted, Some(true));
        assert_eq!(parsed.deafened, Some(true));
        assert_eq!(parsed.ptt_toggle, Some(true));
        assert_eq!(parsed.hud_visible, Some(false));
        assert_eq!(parsed.nametag_icons, Some(false));
        assert_eq!(parsed.noise_suppression, Some(false));
        assert_eq!(parsed.activation_mode, Some(1));
        assert_eq!(parsed.vad_threshold, Some(-38.0));
        assert_eq!(parsed.mic_gain, Some(1.45));
        assert_eq!(parsed.svc_compat, Some(2));
        assert_eq!(parsed.group_name.as_deref(), Some("Team \"Alpha\" \\ 1"));
        assert_eq!(parsed.group_type, Some(2));

        // Out-of-range and malformed values are ignored cleanly.
        let bad = parse_config_toml(
            "enabled = maybe\nvad_threshold = 999\nmic_gain = -5\nsvc_compat = 9\ngroup_name = \"   \"\n",
        );
        assert_eq!(bad.enabled, None);
        assert_eq!(bad.vad_threshold, None);
        assert_eq!(bad.mic_gain, None);
        assert_eq!(bad.svc_compat, None);
        assert_eq!(bad.group_name.as_deref(), Some(DEFAULT_GROUP_NAME));
    }

    #[test]
    fn menu_config_controls_mark_settings_dirty_and_clamp() {
        let mut st = VoiceState::default();
        assert!(!st.settings_dirty);

        st.menu_regions = vec![
            ClickRegion {
                rect: [0.0, 0.0, 20.0, 20.0],
                action: MenuAction::AdjustVad(2.0),
            },
            ClickRegion {
                rect: [25.0, 0.0, 20.0, 20.0],
                action: MenuAction::AdjustMicGain(0.1),
            },
            ClickRegion {
                rect: [50.0, 0.0, 20.0, 20.0],
                action: MenuAction::CycleSvcCompat,
            },
        ];

        assert!(st.handle_menu_click([5.0, 5.0]).0);
        assert_eq!(st.vad_threshold_db, -43.0);
        assert!(st.settings_dirty);

        assert!(st.handle_menu_click([30.0, 5.0]).0);
        assert!((st.mic_gain - 1.10).abs() < 0.001);

        // Auto (0) -> 2.6 only (2) -> 2.7 only (1) -> 2.5 only (3) -> Auto (0)
        assert!(st.handle_menu_click([55.0, 5.0]).0);
        assert_eq!(st.svc_compat_choice, 2);
        assert!(st.handle_menu_click([55.0, 5.0]).0);
        assert_eq!(st.svc_compat_choice, 1);
        assert!(st.handle_menu_click([55.0, 5.0]).0);
        assert_eq!(st.svc_compat_choice, 3);
        assert!(st.handle_menu_click([55.0, 5.0]).0);
        assert_eq!(st.svc_compat_choice, 0);
    }
}
