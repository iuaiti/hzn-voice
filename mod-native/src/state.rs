//! Pure-Rust voice mod state, PTT toggle/hold latch, and menu interaction model.

use crate::audio_engine::ActivationMode;
use crate::svc_client::VoiceStatusSnapshot;
use crate::svc_packets::GroupType;

pub const MOD_ID: &str = "hzn_voice";
pub const MOD_VERSION: &str = "0.2.2";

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
    pub activation_mode: ActivationMode,
    pub vad_threshold_db: f32,
    pub mic_gain: f32,
    pub svc_compat_choice: usize,
    pub settings_loaded: bool,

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
            activation_mode: ActivationMode::Vad,
            vad_threshold_db: -45.0,
            mic_gain: 1.0,
            svc_compat_choice: 0,
            settings_loaded: false,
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
            MenuAction::ToggleMute => self.muted = !self.muted,
            MenuAction::ToggleActivationMode => {
                self.activation_mode = if self.activation_mode == ActivationMode::Vad {
                    ActivationMode::Ptt
                } else {
                    ActivationMode::Vad
                };
            }
            MenuAction::ToggleDeafen => self.deafened = !self.deafened,
            MenuAction::ToggleEnabled => self.enabled = !self.enabled,
            MenuAction::ToggleMicTest => self.mic_test = !self.mic_test,
            MenuAction::CycleGroupType => self.group_type_idx = (self.group_type_idx + 1) % 3,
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
}
