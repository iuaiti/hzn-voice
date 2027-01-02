//! Horizon Voice (`hzn_voice`) — Full Native Horizon HMod (`api = "0.2"`, MC `26.4.1`).
//!
//! Runs completely inside Horizon Rust as a single `.hmod` dynamic library with zero
//! Node.js Companion, zero proxy, and zero File IPC:
//! - Direct `minecraft:register` + `voicechat:*` plugin channel handshake (SVC 2.6.x v20 default)
//! - Persistent settings across full game restarts (`.horizon-mod-data` + `config/hzn_voice/config.toml`)
//! - Built-in UDP socket transport with AES-128-GCM (v20/v21) & AES-128-CBC (v18)
//! - Pure-Rust Opus codec (`rusty-opus`) + runtime-loaded native OS audio I/O
//! - 3D spatial stereo panning, VAD/PTT, Voice HUD, Name Tag Icons, and Voice Menu (V)

mod audio_backend;
mod audio_engine;
mod crypto;
mod dsp;
mod hud;
mod opus_codec;
mod spatial;
mod state;
mod svc_client;
mod svc_packets;
mod wire;

use audio_engine::{ActivationMode, ControlSnapshot, SpatialSnapshot};
use mod_api::{
    BlockEntityDrawContext, ClientHost, ClientPacketEvent, ClientPlayerLoggingOutEvent,
    ClientStoppingEvent, ClientTickPostEvent, ConfigPath, Corner, Flow, Hooks, HudMode, Identifier,
    KeyRegistration, Registrar, RegistrationContext, RenderGuiPostEvent, RenderPlayerPostEvent,
    ScreenCharTypedPreEvent, ScreenKeyPressedPreEvent, ScreenMouseButtonPressedPreEvent,
    ScreenRenderPostEvent, ServerboundPlayPacket, SettingChangedEvent, SettingSpec, Text,
};
use spatial::{ListenerPose, Vec3};
use state::{
    CONFIG_FILE_PATH, DEFAULT_GROUP_NAME, KEY_DEAFEN, KEY_MENU, KEY_MUTE, KEY_PTT, KEY_WHISPER,
    MAX_GROUP_NAME_UTF16, MOD_ID, OutgoingMenuCommand, VoiceState, parse_config_toml,
    sanitize_group_name,
};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use svc_client::{PreferredCompat, SvcClient};
use svc_packets::extract_mc_host;
use wire::encode_custom_payload_body;

const TAG_PIXEL_UNIT: f32 = 0.025;
const WHITE_TEX: &str = "horizon/white";

static STATE: Mutex<VoiceState> = Mutex::new(VoiceState {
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
    status: svc_client::VoiceStatusSnapshot {
        connected: false,
        compat_version: 20,
        server_host: None,
        self_uuid: None,
        backend_name: String::new(),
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
    },
    entity_to_uuid: Vec::new(),
    uuid_to_entity: Vec::new(),
    group_name_input: String::new(),
    group_type_idx: 0,
    close_menu_requested: false,
    menu_regions: Vec::new(),
});

static SVC: OnceLock<Arc<SvcClient>> = OnceLock::new();

fn svc() -> &'static Arc<SvcClient> {
    SVC.get_or_init(|| Arc::new(SvcClient::new(true)))
}

fn with_state<R>(f: impl FnOnce(&mut VoiceState) -> R) -> R {
    let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    if guard.group_name_input.is_empty() && guard.status.backend_name.is_empty() && !guard.settings_loaded {
        guard.group_name_input = "Horizon".to_owned();
        guard.status.backend_name = "Native".to_owned();
    }
    f(&mut guard)
}

fn write_config_toml_mirror(host: &dyn ClientHost, st: &VoiceState) {
    if let Ok(path) = ConfigPath::new(CONFIG_FILE_PATH) {
        let toml = st.to_config_toml();
        let _ = host.config_files().write(&path, toml.as_bytes());
    }
}

fn persist_settings(host: &dyn ClientHost, st: &mut VoiceState) {
    let bool_str = |v: bool| if v { "true" } else { "false" };
    host.set_setting(MOD_ID, "enabled", bool_str(st.enabled));
    host.set_setting(MOD_ID, "muted", bool_str(st.muted));
    host.set_setting(MOD_ID, "deafened", bool_str(st.deafened));
    host.set_setting(MOD_ID, "ptt_toggle", bool_str(st.ptt_toggle));
    host.set_setting(MOD_ID, "hud_visible", bool_str(st.hud_visible));
    host.set_setting(MOD_ID, "nametag_icons", bool_str(st.nametag_icons));
    host.set_setting(MOD_ID, "noise_suppression", bool_str(st.noise_suppression));
    host.set_setting(
        MOD_ID,
        "activation_mode",
        if st.activation_mode == ActivationMode::Ptt {
            "1"
        } else {
            "0"
        },
    );
    host.set_setting(
        MOD_ID,
        "vad_threshold",
        &format!("{}", st.vad_threshold_db.clamp(-60.0, -10.0).round() as i32),
    );
    host.set_setting(
        MOD_ID,
        "mic_gain",
        &format!("{:.2}", st.mic_gain.clamp(0.25, 3.0)),
    );
    host.set_setting(MOD_ID, "svc_compat", &st.svc_compat_choice.min(3).to_string());
    let clean_group = st.sanitized_group_name();
    host.set_setting(MOD_ID, "group_name", &clean_group);
    host.set_setting(MOD_ID, "group_type", &(st.group_type_idx % 3).to_string());
    write_config_toml_mirror(host, st);
    st.settings_dirty = false;
}

/// Reads all settings directly from Horizon's stored settings (used after Options > Mods edits).
fn pull_settings_from_host(host: &dyn ClientHost, st: &mut VoiceState) {
    if let Some(v) = host.setting_bool("enabled") {
        st.enabled = v;
    }
    if let Some(v) = host.setting_bool("muted") {
        st.muted = v;
    }
    if let Some(v) = host.setting_bool("deafened") {
        st.deafened = v;
    }
    if let Some(v) = host.setting_bool("ptt_toggle") {
        st.ptt_toggle = v;
    }
    if let Some(v) = host.setting_bool("hud_visible") {
        st.hud_visible = v;
    }
    if let Some(v) = host.setting_bool("nametag_icons") {
        st.nametag_icons = v;
    }
    if let Some(v) = host.setting_bool("noise_suppression") {
        st.noise_suppression = v;
    }
    if let Some(v) = host.setting_choice("activation_mode") {
        st.activation_mode = if v == 1 {
            ActivationMode::Ptt
        } else {
            ActivationMode::Vad
        };
    }
    if let Some(v) = host.setting_f64("vad_threshold") {
        st.vad_threshold_db = v.clamp(-60.0, -10.0) as f32;
    }
    if let Some(v) = host.setting_f64("mic_gain") {
        st.mic_gain = v.clamp(0.25, 3.0) as f32;
    }
    if let Some(v) = host.setting_choice("svc_compat") {
        st.svc_compat_choice = (v as usize).min(3);
    }
    if let Some(v) = host.setting_text("group_name") {
        st.group_name_input = sanitize_group_name(&v);
    }
    if let Some(v) = host.setting_choice("group_type") {
        st.group_type_idx = (v as usize) % 3;
    }
}

/// Loads settings from Horizon's `.horizon-mod-data` store, falling back per-key to
/// `config/hzn_voice/config.toml` when a key has not yet been stored in Horizon settings.
fn load_settings(host: &dyn ClientHost, st: &mut VoiceState) {
    pull_settings_from_host(host, st);

    let config_bytes = ConfigPath::new(CONFIG_FILE_PATH)
        .ok()
        .and_then(|p| host.config_files().read(&p).ok());
    let file_missing = config_bytes.is_none();
    let mut restored_any = false;

    if let Some(bytes) = config_bytes
        && let Ok(text) = std::str::from_utf8(&bytes)
    {
        let parsed = parse_config_toml(text);
        if host.setting(MOD_ID, "enabled").is_none()
            && let Some(v) = parsed.enabled
        {
            st.enabled = v;
            restored_any = true;
        }
        if host.setting(MOD_ID, "muted").is_none()
            && let Some(v) = parsed.muted
        {
            st.muted = v;
            restored_any = true;
        }
        if host.setting(MOD_ID, "deafened").is_none()
            && let Some(v) = parsed.deafened
        {
            st.deafened = v;
            restored_any = true;
        }
        if host.setting(MOD_ID, "ptt_toggle").is_none()
            && let Some(v) = parsed.ptt_toggle
        {
            st.ptt_toggle = v;
            restored_any = true;
        }
        if host.setting(MOD_ID, "hud_visible").is_none()
            && let Some(v) = parsed.hud_visible
        {
            st.hud_visible = v;
            restored_any = true;
        }
        if host.setting(MOD_ID, "nametag_icons").is_none()
            && let Some(v) = parsed.nametag_icons
        {
            st.nametag_icons = v;
            restored_any = true;
        }
        if host.setting(MOD_ID, "noise_suppression").is_none()
            && let Some(v) = parsed.noise_suppression
        {
            st.noise_suppression = v;
            restored_any = true;
        }
        if host.setting(MOD_ID, "activation_mode").is_none()
            && let Some(v) = parsed.activation_mode
        {
            st.activation_mode = if v == 1 {
                ActivationMode::Ptt
            } else {
                ActivationMode::Vad
            };
            restored_any = true;
        }
        if host.setting(MOD_ID, "vad_threshold").is_none()
            && let Some(v) = parsed.vad_threshold
        {
            st.vad_threshold_db = v.clamp(-60.0, -10.0) as f32;
            restored_any = true;
        }
        if host.setting(MOD_ID, "mic_gain").is_none()
            && let Some(v) = parsed.mic_gain
        {
            st.mic_gain = v.clamp(0.25, 3.0) as f32;
            restored_any = true;
        }
        if host.setting(MOD_ID, "svc_compat").is_none()
            && let Some(v) = parsed.svc_compat
        {
            st.svc_compat_choice = (v as usize).min(3);
            restored_any = true;
        }
        if host.setting(MOD_ID, "group_name").is_none()
            && let Some(v) = parsed.group_name
        {
            st.group_name_input = v;
            restored_any = true;
        }
        if host.setting(MOD_ID, "group_type").is_none()
            && let Some(v) = parsed.group_type
        {
            st.group_type_idx = (v as usize) % 3;
            restored_any = true;
        }
    }

    st.settings_loaded = true;
    st.has_ever_loaded_settings = true;
    st.settings_dirty = false;

    if restored_any {
        persist_settings(host, st);
    } else if file_missing {
        write_config_toml_mirror(host, st);
    }
}

fn build_control_snapshot(
    st: &VoiceState,
    codec_mode: svc_packets::SvcCodecMode,
    default_voice_distance: f32,
) -> ControlSnapshot {
    ControlSnapshot {
        activation_mode: st.activation_mode,
        ptt_active: st.ptt_latched,
        whispering: st.whispering,
        muted: st.muted,
        deafened: st.deafened,
        disabled: !st.enabled,
        mic_test: st.mic_test,
        vad_threshold_db: st.vad_threshold_db,
        mic_gain: st.mic_gain,
        noise_suppression: st.noise_suppression,
        codec_mode,
        default_voice_distance,
    }
}

fn push_control_to_svc(st: &VoiceState) {
    let client = svc();
    client.update_control(build_control_snapshot(
        st,
        client.codec_mode(),
        client.default_voice_distance(),
    ));
}

fn send_custom_payload(host: &mut dyn ClientHost, channel: &str, data: &[u8]) {
    let Ok(id) = Identifier::parse("minecraft:custom_payload") else {
        return;
    };
    let pkt = ServerboundPlayPacket::new(id, encode_custom_payload_body(channel, data));
    if let Err(err) = host.send_packet(pkt) {
        svc().record_send_error(channel, &format!("{err:?}"));
    }
}

fn collect_spatial(
    host: &dyn ClientHost,
    st: &VoiceState,
    camera: Option<&mod_api::Camera>,
) -> (SpatialSnapshot, Vec<(u32, u128, String)>) {
    let listener = camera.map(|cam| ListenerPose {
        x: cam.position[0],
        y: cam.position[1],
        z: cam.position[2],
        yaw_deg: cam.yaw,
    });

    let mut players_map = HashMap::new();
    let mut resolved = Vec::new();
    let self_uuid = st.status.self_uuid.as_deref();

    let mut seen_uuids: Vec<(u128, String)> = st
        .status
        .players
        .iter()
        .map(|p| (p.uuid_num, p.uuid.clone()))
        .collect();
    seen_uuids.sort_by_key(|(u, _)| *u);
    seen_uuids.dedup_by_key(|(u, _)| *u);

    for (uuid_num, uuid_str) in seen_uuids {
        if self_uuid.is_some_and(|me| me.eq_ignore_ascii_case(&uuid_str)) {
            continue;
        }
        let ent_opt = host
            .player(uuid_num)
            .map(|p| p.entity())
            .or_else(|| st.entity_for_uuid(uuid_num).and_then(|id| host.entity(id)));
        let Some(ent) = ent_opt else {
            continue;
        };
        let Some(pos) = ent.position(host) else {
            continue;
        };
        let height = ent.dimensions(host).map_or(1.8, |d| d[1]);
        let y_mid = pos[1] + height * 0.9;
        resolved.push((ent.id(), uuid_num, uuid_str));
        players_map.insert(
            uuid_num,
            Vec3 {
                x: pos[0],
                y: y_mid,
                z: pos[2],
            },
        );
    }

    (
        SpatialSnapshot {
            listener,
            players: players_map,
        },
        resolved,
    )
}

fn draw_billboard_rect(draw: &mut dyn BlockEntityDrawContext, rect: [f32; 4], z: f32, rgb: u32) {
    let [x0, y0, x1, y1] = rect;
    let corners = [
        [x0 * TAG_PIXEL_UNIT, y1 * TAG_PIXEL_UNIT, z],
        [x0 * TAG_PIXEL_UNIT, y0 * TAG_PIXEL_UNIT, z],
        [x1 * TAG_PIXEL_UNIT, y0 * TAG_PIXEL_UNIT, z],
        [x1 * TAG_PIXEL_UNIT, y1 * TAG_PIXEL_UNIT, z],
    ];
    let _ = draw.quad(WHITE_TEX, corners, [0.0, 0.0, 16.0, 16.0], rgb);
}

#[derive(Default)]
pub struct HznVoiceNativeMod;

#[mod_api::horizon_mod]
impl Hooks for HznVoiceNativeMod {
    fn register(&self, r: &mut dyn Registrar, _cx: &RegistrationContext) {
        for (id, label, key) in [KEY_MENU, KEY_PTT, KEY_WHISPER, KEY_MUTE, KEY_DEAFEN] {
            r.register_key_mapping(
                KeyRegistration::new(id, key)
                    .label(label)
                    .category("key.categories.hzn_voice"),
            );
        }
        let _ = r.register_setting(
            SettingSpec::toggle("enabled", "hzn_voice.setting.enabled", true)
                .tooltip("hzn_voice.setting.enabled.tip"),
        );
        let _ = r.register_setting(
            SettingSpec::toggle("muted", "hzn_voice.setting.muted", false)
                .tooltip("hzn_voice.setting.muted.tip"),
        );
        let _ = r.register_setting(
            SettingSpec::toggle("deafened", "hzn_voice.setting.deafened", false)
                .tooltip("hzn_voice.setting.deafened.tip"),
        );
        let _ = r.register_setting(
            SettingSpec::toggle("ptt_toggle", "hzn_voice.setting.ptt_toggle", false)
                .tooltip("hzn_voice.setting.ptt_toggle.tip"),
        );
        let _ = r.register_setting(
            SettingSpec::toggle("hud_visible", "hzn_voice.setting.hud_visible", true)
                .tooltip("hzn_voice.setting.hud_visible.tip"),
        );
        let _ = r.register_setting(
            SettingSpec::toggle("nametag_icons", "hzn_voice.setting.nametag_icons", true)
                .tooltip("hzn_voice.setting.nametag_icons.tip"),
        );
        let _ = r.register_setting(
            SettingSpec::toggle(
                "noise_suppression",
                "hzn_voice.setting.noise_suppression",
                true,
            )
            .tooltip("hzn_voice.setting.noise_suppression.tip"),
        );
        let _ = r.register_setting(
            SettingSpec::choice(
                "activation_mode",
                "hzn_voice.setting.activation_mode",
                [
                    "hzn_voice.setting.activation_mode.alt.vad",
                    "hzn_voice.setting.activation_mode.alt.ptt",
                ],
                0,
            )
            .tooltip("hzn_voice.setting.activation_mode.tip"),
        );
        let _ = r.register_setting(
            SettingSpec::range(
                "vad_threshold",
                "hzn_voice.setting.vad_threshold",
                -60.0,
                -10.0,
                1.0,
                -45.0,
            )
            .tooltip("hzn_voice.setting.vad_threshold.tip"),
        );
        let _ = r.register_setting(
            SettingSpec::range(
                "mic_gain",
                "hzn_voice.setting.mic_gain",
                0.25,
                3.0,
                0.05,
                1.0,
            )
            .tooltip("hzn_voice.setting.mic_gain.tip"),
        );
        let _ = r.register_setting(
            SettingSpec::choice(
                "svc_compat",
                "hzn_voice.setting.svc_compat",
                [
                    "hzn_voice.setting.svc_compat.auto",
                    "hzn_voice.setting.svc_compat.v21",
                    "hzn_voice.setting.svc_compat.v20",
                    "hzn_voice.setting.svc_compat.v18",
                ],
                0,
            )
            .tooltip("hzn_voice.setting.svc_compat.tip"),
        );
        let _ = r.register_setting(
            SettingSpec::text(
                "group_name",
                "hzn_voice.setting.group_name",
                DEFAULT_GROUP_NAME,
                MAX_GROUP_NAME_UTF16,
            )
            .tooltip("hzn_voice.setting.group_name.tip"),
        );
        let _ = r.register_setting(
            SettingSpec::choice(
                "group_type",
                "hzn_voice.setting.group_type",
                [
                    "hzn_voice.setting.group_type.normal",
                    "hzn_voice.setting.group_type.open",
                    "hzn_voice.setting.group_type.isolated",
                ],
                0,
            )
            .tooltip("hzn_voice.setting.group_type.tip"),
        );
    }

    fn setting_changed(&self, host: &mut dyn ClientHost, _: &mut SettingChangedEvent<'_>) {
        let compat = with_state(|st| {
            pull_settings_from_host(host, st);
            st.settings_loaded = true;
            st.has_ever_loaded_settings = true;
            st.settings_dirty = false;
            write_config_toml_mirror(host, st);
            push_control_to_svc(st);
            PreferredCompat::from_choice(st.svc_compat_choice)
        });
        svc().set_preferred_compat(compat);
    }

    fn client_stopping(&self, host: &mut dyn ClientHost, _: &mut ClientStoppingEvent) {
        with_state(|st| {
            if st.has_ever_loaded_settings || st.settings_dirty {
                persist_settings(host, st);
            }
            st.reset_session();
        });
        svc().end_session();
    }

    fn client_packet(&self, host: &mut dyn ClientHost, event: &mut ClientPacketEvent<'_>) {
        if !host.on(MOD_ID) {
            return;
        }
        // Detect Velocity/BungeeCord sub-server transitions (`minecraft:login` while session active)
        if event.packet.id.namespace() == "minecraft" && event.packet.id.path() == "login" {
            let server_addr = host
                .client_session()
                .client_server()
                .and_then(|s| s.address);
            if svc().is_remote_session_active() {
                svc().on_subserver_switch(extract_mc_host(server_addr.as_deref()));
            }
            return;
        }

        let Some(payload) = &event.packet.custom_payload else {
            return;
        };
        if payload.channel == "minecraft:register" {
            let text = String::from_utf8_lossy(&payload.data);
            let channels: Vec<String> = text
                .split('\0')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect();
            svc().on_server_registered_channels(&channels);
        } else if payload.channel.starts_with("voicechat:") {
            svc().on_server_plugin_payload(&payload.channel, &payload.data);
        }
    }

    fn client_player_logging_out(
        &self,
        host: &mut dyn ClientHost,
        _: &mut ClientPlayerLoggingOutEvent,
    ) {
        with_state(|st| {
            if st.settings_dirty {
                persist_settings(host, st);
            }
            st.reset_session();
        });
        svc().end_session();
    }

    fn client_tick_post(&self, host: &mut dyn ClientHost, _: &mut ClientTickPostEvent) {
        if !host.on(MOD_ID) {
            if svc().is_session_active() {
                with_state(VoiceState::reset_session);
                svc().end_session();
            }
            return;
        }

        let client_server = host.client_session().client_server();
        let playing = host.playing();
        if !playing {
            if client_server.is_none() && svc().is_session_active() {
                with_state(|st| {
                    if st.settings_dirty {
                        persist_settings(host, st);
                    }
                    st.reset_session();
                });
                svc().end_session();
            }
            let close_menu = with_state(|st| {
                st.update_ptt(false, false);
                st.whispering = false;
                if st.close_menu_requested {
                    st.close_menu_requested = false;
                    true
                } else {
                    false
                }
            });
            if close_menu {
                host.mod_screen_close(MOD_ID);
            }
            return;
        }

        let ptt_down = host.is_down(MOD_ID, KEY_PTT.0);
        let whisper_down = host.is_down(MOD_ID, KEY_WHISPER.0);
        let open_menu_click = host.consume_click(MOD_ID, KEY_MENU.0);
        let mut mute_toggled = false;
        for _ in 0..16 {
            if !host.consume_click(MOD_ID, KEY_MUTE.0) {
                break;
            }
            mute_toggled = !mute_toggled;
        }
        let mut deafen_toggled = false;
        for _ in 0..16 {
            if !host.consume_click(MOD_ID, KEY_DEAFEN.0) {
                break;
            }
            deafen_toggled = !deafen_toggled;
        }

        let preferred_compat = with_state(|st| {
            if !st.settings_loaded {
                load_settings(host, st);
            }
            PreferredCompat::from_choice(st.svc_compat_choice)
        });
        svc().set_preferred_compat(preferred_compat);

        match client_server {
            Some(cs) if cs.integrated_local => {
                svc().ensure_singleplayer_session();
            }
            Some(cs) => {
                let mc_host = extract_mc_host(cs.address.as_deref());
                svc().ensure_remote_session(mc_host, preferred_compat);
            }
            None => {}
        }

        let camera = host.camera();
        let mut open_menu = false;
        let mut close_menu = false;

        let spatial_snap = with_state(|st| {
            let menu_open = host.mod_screen() == Some(MOD_ID);
            if !menu_open && st.mic_test {
                st.mic_test = false;
            }
            st.update_ptt(ptt_down, playing);
            st.whispering = whisper_down && playing;
            if mute_toggled {
                st.muted = !st.muted;
                st.settings_dirty = true;
            }
            if deafen_toggled {
                st.deafened = !st.deafened;
                st.settings_dirty = true;
            }
            if open_menu_click && playing {
                st.ptt_latched = false;
                st.whispering = false;
                open_menu = true;
            }
            if st.close_menu_requested {
                st.close_menu_requested = false;
                close_menu = true;
            }
            if st.settings_dirty && (!menu_open || close_menu || mute_toggled || deafen_toggled) {
                persist_settings(host, st);
            }
            push_control_to_svc(st);

            let (snap, resolved) = collect_spatial(host, st, camera.as_ref());
            for (ent_id, uuid_num, uuid_str) in resolved {
                st.remember_player_entity(ent_id, uuid_num, uuid_str);
            }
            snap
        });

        svc().update_spatial(spatial_snap);
        for (channel, payload) in svc().tick_timers_and_drain() {
            send_custom_payload(host, &channel, &payload);
        }

        let latest_status = svc().get_status_snapshot();
        with_state(|st| {
            st.status = latest_status;
        });

        if close_menu {
            host.mod_screen_close(MOD_ID);
        } else if open_menu {
            host.mod_screen_open(MOD_ID);
        }
    }

    fn render_gui_post(&self, host: &dyn ClientHost, event: &mut RenderGuiPostEvent<'_>) {
        if !host.on(MOD_ID) || !host.playing() || host.hud_mode() != HudMode::AllVisible {
            return;
        }
        let top_left_free = host.native_corner_shown(Corner::TopLeft);
        let bottom_left_free = host.native_corner_shown(Corner::BottomLeft);
        with_state(|st| {
            hud::draw_hud(
                &mut *event.draw,
                &mut *event.corners,
                top_left_free,
                bottom_left_free,
                st,
            );
        });
    }

    fn render_player_post(&self, host: &dyn ClientHost, event: &mut RenderPlayerPostEvent<'_>) {
        if !host.on(MOD_ID) {
            return;
        }
        let Some(camera) = host.camera() else {
            return;
        };

        let icon = with_state(|st| {
            if !st.nametag_icons || !st.status.connected {
                return None;
            }
            if event.who.local {
                if !st.status.transmitting {
                    return None;
                }
                return Some(if st.whispering || st.status.whispering {
                    hud::TagIconKind::Whispering
                } else {
                    hud::TagIconKind::Talking
                });
            }
            st.resolve_player_for_render(event.player.id, event.who.name)
        });
        let Some(kind) = icon else {
            return;
        };

        let (rects, rgb) = hud::tag_icon_rects(kind);
        let height = if event.player.baby { 0.9 } else { 1.8 };

        let draw = &mut *event.draw;
        let prev_light = draw.light();
        draw.set_light(240 | (240 << 8));
        draw.push();
        draw.translate([0.0, height + 0.86, 0.0]);
        draw.rotate_about(
            [0.0, 1.0, 0.0],
            event.player.body_yaw - camera.yaw - 180.0,
            [0.0; 3],
        );
        draw.rotate_about([1.0, 0.0, 0.0], -camera.pitch, [0.0; 3]);

        match kind {
            hud::TagIconKind::Talking | hud::TagIconKind::Whispering => {
                let label_str = if kind == hud::TagIconKind::Whispering {
                    "WHISPER"
                } else {
                    "TALKING"
                };
                let label = Text::literal(label_str);
                let text_w = draw.text_width(&label).unwrap_or(42.0);
                let total_w = 25.0 + text_w;
                let half_w = total_w * 0.5;

                draw_billboard_rect(draw, [-half_w, -6.5, half_w, 6.5], -0.002, 0x0F_172A);
                draw_billboard_rect(draw, [-half_w, -6.5, -half_w + 2.0, 6.5], -0.001, rgb);

                let icon_cx = -half_w + 10.5;
                for [x0, y0, x1, y1] in rects {
                    draw_billboard_rect(draw, [icon_cx + x0, y0, icon_cx + x1, y1], 0.001, rgb);
                }

                draw.push();
                draw.translate([0.0, 0.0, 0.002]);
                draw.scale([TAG_PIXEL_UNIT, -TAG_PIXEL_UNIT, TAG_PIXEL_UNIT]);
                let _ = draw.text(&label, [-half_w + 19.5, -4.0], rgb, true, Some(0x00_0000));
                draw.pop();
            }
            hud::TagIconKind::Disabled | hud::TagIconKind::Disconnected => {
                draw_billboard_rect(draw, [-7.0, -6.0, 7.0, 6.0], -0.001, 0x0F_172A);
                for r in rects {
                    draw_billboard_rect(draw, r, 0.001, rgb);
                }
            }
        }

        draw.set_light(prev_light);
        draw.pop();
    }

    fn screen_render_post(&self, host: &dyn ClientHost, event: &mut ScreenRenderPostEvent<'_>) {
        if host.mod_screen() != Some(MOD_ID) {
            return;
        }
        with_state(|st| {
            hud::draw_voice_menu(&mut *event.draw, event.screen.mouse, st);
        });
    }

    fn screen_mouse_button_pressed_pre(
        &self,
        host: &dyn ClientHost,
        event: &mut ScreenMouseButtonPressedPreEvent<'_>,
    ) -> Flow {
        if host.mod_screen() != Some(MOD_ID) || event.button != 0 {
            return Flow::Continue;
        }
        let (handled, cmd, compat) = with_state(|st| {
            let (handled, cmd) = st.handle_menu_click(event.screen.mouse);
            if handled {
                if st.settings_dirty {
                    persist_settings(host, st);
                }
                push_control_to_svc(st);
            }
            (handled, cmd, PreferredCompat::from_choice(st.svc_compat_choice))
        });
        if handled {
            svc().set_preferred_compat(compat);
        }
        match cmd {
            OutgoingMenuCommand::None => {}
            OutgoingMenuCommand::CreateGroup { name, group_type } => {
                svc().create_group(&name, None, group_type);
            }
            OutgoingMenuCommand::JoinGroup(id) => svc().join_group(id, None),
            OutgoingMenuCommand::LeaveGroup => svc().leave_group(),
        }
        if handled {
            Flow::Cancel
        } else {
            Flow::Continue
        }
    }

    fn screen_key_pressed_pre(
        &self,
        host: &dyn ClientHost,
        event: &mut ScreenKeyPressedPreEvent<'_>,
    ) -> Flow {
        if host.mod_screen() != Some(MOD_ID) {
            return Flow::Continue;
        }
        if event.key == "key.keyboard.escape" {
            with_state(|st| {
                if st.settings_dirty {
                    persist_settings(host, st);
                }
                st.close_menu_requested = true;
            });
            return Flow::Cancel;
        }
        if event.key == "key.keyboard.backspace" {
            with_state(|st| {
                if st.group_name_input.pop().is_some() {
                    st.settings_dirty = true;
                }
            });
            return Flow::Cancel;
        }
        Flow::Continue
    }

    fn screen_char_typed_pre(
        &self,
        host: &dyn ClientHost,
        event: &mut ScreenCharTypedPreEvent<'_>,
    ) -> Flow {
        if host.mod_screen() != Some(MOD_ID) {
            return Flow::Continue;
        }
        if !event.c.is_control() {
            with_state(|st| {
                let current_units: usize = st.group_name_input.encode_utf16().count();
                if current_units + event.c.len_utf16() <= MAX_GROUP_NAME_UTF16 {
                    st.group_name_input.push(event.c);
                    st.settings_dirty = true;
                }
            });
            return Flow::Cancel;
        }
        Flow::Continue
    }
}
