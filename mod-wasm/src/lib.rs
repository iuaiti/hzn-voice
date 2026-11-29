//! Horizon Voice (`hzn_voice`) — Horizon WASM HMod (`api = "0.2"`, MC `26.3`).
//!
//! Responsibilities inside Horizon's WASM sandbox:
//! - Keybinds (PTT, Whisper, Mute, Deafen, Voice Menu)
//! - Voice HUD, Active Group Panel, and 3D Nametag Speaker Icons
//! - Interactive Voice Menu screen (`V`)
//! - Dual-mode IPC with Node.js Companion (`hzn_voice:ipc` in-band via proxy + `data_files()` atomic bridge)

mod hud;
mod ipc;
mod packets;
mod state;

use ipc::{
    CompanionIpcInboxFile, CompanionToModMessage, IPC_INBOX_FILE, IPC_OUTBOX_FILE,
    IPC_PLUGIN_CHANNEL, IPC_VERSION, ListenerPoseDto, ModIpcOutboxFile, ModToCompanionMessage,
    SpatialPlayerDto,
};
use mod_api::{
    ClientHost, ClientPacketEvent, ClientPlayerLoggingOutEvent, ClientTickPostEvent, ConfigPath,
    Corner, Flow, Hooks, HudMode, Identifier, KeyRegistration, Registrar, RegistrationContext,
    RenderGuiPostEvent, RenderPlayerPostEvent, ScreenCharTypedPreEvent, ScreenKeyPressedPreEvent,
    ScreenMouseButtonPressedPreEvent, ScreenRenderPostEvent, ServerboundPlayPacket,
    SettingChangedEvent, SettingSpec,
};
use packets::{base64_decode, base64_encode, encode_custom_payload_body, format_uuid, parse_uuid};
use state::{
    IpcMode, KEY_DEAFEN, KEY_MENU, KEY_MUTE, KEY_PTT, KEY_WHISPER, MOD_ID, MOD_VERSION, VoiceState,
};
use std::sync::{Mutex, MutexGuard};

const TAG_PIXEL_UNIT: f32 = 0.025;
const WHITE_TEX: &str = "minecraft:block/white_concrete";

static STATE: Mutex<Option<VoiceState>> = Mutex::new(None);
static SESSION_ANNOUNCED: Mutex<bool> = Mutex::new(false);

fn with_state<R>(f: impl FnOnce(&mut VoiceState) -> R) -> R {
    let mut guard: MutexGuard<'_, Option<VoiceState>> =
        STATE.lock().unwrap_or_else(|e| e.into_inner());
    f(guard.get_or_insert_with(VoiceState::default))
}

fn pull_settings(host: &dyn ClientHost, st: &mut VoiceState) {
    if let Some(v) = host.setting_bool("enabled") {
        st.enabled = v;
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
    if let Some(v) = host.setting_choice("ipc_mode") {
        st.ipc_mode = IpcMode::from_choice(v as usize);
    }
}

fn send_custom_payload(host: &mut dyn ClientHost, channel: &str, data: &[u8]) {
    let Ok(id) = Identifier::parse("minecraft:custom_payload") else {
        return;
    };
    let pkt = ServerboundPlayPacket::new(id, encode_custom_payload_body(channel, data));
    let _ = host.send_packet(pkt);
}

fn flush_proxy_ipc(host: &mut dyn ClientHost, st: &mut VoiceState) {
    if st.ipc_mode == IpcMode::DataFiles {
        st.pending_proxy_ipc.clear();
        return;
    }
    if !st.proxy_in_band_seen && st.ipc_mode == IpcMode::Auto {
        // Send probes only until proxy replies; keep outbox ring active for file bridge.
        if st.pending_proxy_ipc.is_empty() {
            return;
        }
    }
    let queued: Vec<ModToCompanionMessage> = st.pending_proxy_ipc.drain(..).collect();
    for msg in queued {
        if let Ok(json) = serde_json::to_vec(&msg) {
            send_custom_payload(host, IPC_PLUGIN_CHANNEL, &json);
        }
    }
}

fn write_file_outbox(host: &dyn ClientHost, st: &VoiceState) {
    if st.ipc_mode == IpcMode::ProxyInBand || st.outbox_ring.is_empty() {
        return;
    }
    let Ok(path) = ConfigPath::new(IPC_OUTBOX_FILE) else {
        return;
    };
    let outbox = ModIpcOutboxFile {
        v: IPC_VERSION,
        updated_at_ms: host.millis(),
        messages: st.outbox_ring.iter().cloned().collect(),
    };
    if let Ok(bytes) = serde_json::to_vec(&outbox) {
        let _ = host.data_files().write(&path, &bytes);
    }
}

fn poll_file_inbox(host: &mut dyn ClientHost) {
    let should_poll = with_state(|st| st.ipc_mode != IpcMode::ProxyInBand && !st.proxy_in_band_seen);
    if !should_poll {
        return;
    }
    let Ok(path) = ConfigPath::new(IPC_INBOX_FILE) else {
        return;
    };
    let Ok(bytes) = host.data_files().read(&path) else {
        return;
    };
    let Ok(inbox) = serde_json::from_slice::<CompanionIpcInboxFile>(&bytes) else {
        return;
    };

    let payloads_to_send: Vec<(String, Vec<u8>)> = with_state(|st| {
        if inbox.status.seq > st.last_inbox_seq {
            st.last_inbox_seq = inbox.status.seq;
            st.companion_status = inbox.status;
        }
        if let Some(last_n) = inbox.notices.last() {
            st.last_notice = Some(last_n.text.clone());
        }
        let mut out = Vec::new();
        for p in inbox.outgoing_payloads {
            if p.seq > st.last_payload_seq {
                st.last_payload_seq = p.seq;
                if let Some(decoded) = base64_decode(&p.data_base64) {
                    out.push((p.channel, decoded));
                }
            }
        }
        out
    });

    for (channel, data) in payloads_to_send {
        send_custom_payload(host, &channel, &data);
    }
}

fn collect_spatial_players(
    host: &dyn ClientHost,
    st: &VoiceState,
) -> (Vec<SpatialPlayerDto>, Vec<(u32, String)>) {
    let mut uuids: Vec<String> = st
        .companion_status
        .players
        .iter()
        .map(|p| p.uuid.clone())
        .collect();
    for t in &st.companion_status.talking_uuids {
        uuids.push(t.clone());
    }
    uuids.sort();
    uuids.dedup();

    let self_uuid = st.companion_status.self_uuid.as_deref();
    let mut out = Vec::new();
    let mut entity_map = Vec::new();

    for uuid_str in uuids {
        if self_uuid.is_some_and(|me| me.eq_ignore_ascii_case(&uuid_str)) {
            continue;
        }
        let Some(uuid_num) = parse_uuid(&uuid_str) else {
            continue;
        };
        let Some(player) = host.player(uuid_num) else {
            continue;
        };
        let ent = player.entity();
        let Some(pos) = ent.position(host) else {
            continue;
        };
        let height = ent.dimensions(host).map_or(1.8, |d| d[1]);
        let name = ent.name(host).unwrap_or_else(|| uuid_str.clone());
        entity_map.push((ent.id(), uuid_str.clone()));
        out.push(SpatialPlayerDto {
            uuid: uuid_str,
            entity_id: ent.id(),
            name,
            x: pos[0],
            y: pos[1] + height * 0.9,
            z: pos[2],
        });
    }
    (out, entity_map)
}

#[derive(Default)]
pub struct HznVoiceMod;

#[mod_api::horizon_mod]
impl Hooks for HznVoiceMod {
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
            SettingSpec::choice(
                "ipc_mode",
                "hzn_voice.setting.ipc_mode",
                ["Auto", "Proxy In-Band", "Data Files"],
                0,
            )
            .tooltip("hzn_voice.setting.ipc_mode.tip"),
        );
    }

    fn setting_changed(&self, host: &mut dyn ClientHost, _: &mut SettingChangedEvent<'_>) {
        with_state(|st| {
            pull_settings(host, st);
            st.maybe_queue_control();
            write_file_outbox(host, st);
        });
    }

    fn client_packet(&self, host: &mut dyn ClientHost, event: &mut ClientPacketEvent<'_>) {
        let Some(payload) = &event.packet.custom_payload else {
            return;
        };

        if payload.channel == IPC_PLUGIN_CHANNEL {
            if let Ok(msg) = serde_json::from_slice::<CompanionToModMessage>(&payload.data) {
                with_state(|st| {
                    st.proxy_in_band_seen = true;
                    match msg {
                        CompanionToModMessage::Status(status) => {
                            st.companion_status = status;
                        }
                        CompanionToModMessage::Notice(n) => {
                            st.last_notice = Some(n.text);
                        }
                        CompanionToModMessage::SvcClientPayload(_) => {}
                    }
                });
            }
            return;
        }

        if payload.channel == "minecraft:register" || payload.channel.starts_with("voicechat:") {
            let channel = payload.channel.clone();
            let encoded = base64_encode(&payload.data);
            with_state(|st| {
                // Only relay SVC payloads over file IPC when proxy in-band is inactive (online-mode/direct).
                if st.ipc_mode != IpcMode::ProxyInBand && !st.proxy_in_band_seen {
                    let seq = st.next_seq();
                    st.push_ipc(ModToCompanionMessage::SvcServerPayload {
                        v: IPC_VERSION,
                        seq,
                        channel,
                        data_base64: encoded,
                    });
                    write_file_outbox(host, st);
                }
            });
        }
    }

    fn client_player_logging_out(&self, host: &mut dyn ClientHost, _: &mut ClientPlayerLoggingOutEvent) {
        {
            let mut announced = SESSION_ANNOUNCED.lock().unwrap_or_else(|e| e.into_inner());
            *announced = false;
        }
        with_state(|st| {
            st.reset_session();
            let seq = st.next_seq();
            st.push_ipc(ModToCompanionMessage::Disconnect {
                v: IPC_VERSION,
                seq,
            });
            write_file_outbox(host, st);
        });
    }

    fn client_tick_post(&self, host: &mut dyn ClientHost, _: &mut ClientTickPostEvent) {
        if !host.on(MOD_ID) {
            return;
        }

        let playing = host.playing();
        let ptt_down = host.is_down(MOD_ID, KEY_PTT.0);
        let whisper_down = host.is_down(MOD_ID, KEY_WHISPER.0);
        let open_menu_click = host.consume_click(MOD_ID, KEY_MENU.0);
        let mut mute_toggled = false;
        while host.consume_click(MOD_ID, KEY_MUTE.0) {
            mute_toggled = !mute_toggled;
        }
        let mut deafen_toggled = false;
        while host.consume_click(MOD_ID, KEY_DEAFEN.0) {
            deafen_toggled = !deafen_toggled;
        }

        let mut open_menu = false;
        let mut close_menu = false;

        let local_info = host.local_player().map(|p| {
            let uuid = format_uuid(p.uuid());
            let name = p.entity().name(host);
            (uuid, name)
        });
        let server_addr = host
            .client_session()
            .client_server()
            .and_then(|s| s.address);

        let need_hello = {
            let mut announced = SESSION_ANNOUNCED.lock().unwrap_or_else(|e| e.into_inner());
            if local_info.is_some() && !*announced {
                *announced = true;
                true
            } else {
                false
            }
        };

        let camera = host.camera();

        with_state(|st| {
            pull_settings(host, st);
            st.tick_counter = st.tick_counter.wrapping_add(1);

            if need_hello {
                let seq = st.next_seq();
                let transport = if st.ipc_mode == IpcMode::DataFiles {
                    "files"
                } else {
                    "proxy"
                }
                .to_owned();
                st.push_ipc(ModToCompanionMessage::Hello {
                    v: IPC_VERSION,
                    seq,
                    mod_version: MOD_VERSION.to_owned(),
                    player_uuid: local_info.as_ref().map(|(u, _)| u.clone()),
                    player_name: local_info.as_ref().and_then(|(_, n)| n.clone()),
                    server_address: server_addr.clone(),
                    transport,
                });
            }

            if host.mod_screen() != Some(MOD_ID) && st.mic_test {
                st.mic_test = false;
            }

            st.update_ptt(ptt_down, playing);
            st.whispering = whisper_down && playing;
            if mute_toggled {
                st.muted = !st.muted;
            }
            if deafen_toggled {
                st.deafened = !st.deafened;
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

            st.maybe_queue_control();

            if st.tick_counter % 2 == 0
                && let Some(cam) = &camera
            {
                let (players, ent_map) = collect_spatial_players(host, st);
                st.entity_to_uuid.clear();
                for (eid, uuid) in ent_map {
                    st.entity_to_uuid.insert(eid, uuid);
                }
                st.queue_spatial(
                    ListenerPoseDto {
                        x: cam.position[0],
                        y: cam.position[1],
                        z: cam.position[2],
                        yaw_deg: cam.yaw,
                    },
                    cam.dimension.clone(),
                    players,
                );
            }
        });

        if close_menu {
            host.mod_screen_close(MOD_ID);
        } else if open_menu {
            host.mod_screen_open(MOD_ID);
        }

        // Flush proxy IPC & file IPC bridge
        let should_poll_files = with_state(|st| {
            flush_proxy_ipc(host, st);
            if st.tick_counter % 2 == 0 {
                write_file_outbox(host, st);
                true
            } else {
                false
            }
        });
        if should_poll_files {
            poll_file_inbox(host);
        }
    }

    fn render_gui_post(&self, host: &dyn ClientHost, event: &mut RenderGuiPostEvent<'_>) {
        if !host.on(MOD_ID) || !host.playing() || host.hud_mode() != HudMode::AllVisible {
            return;
        }
        let top_left_free = host.native_corner_shown(Corner::TopLeft);
        let bottom_left_free = host.native_corner_shown(Corner::BottomLeft);
        with_state(|st| {
            hud::draw_hud(&mut *event.draw, &mut *event.corners, top_left_free, bottom_left_free, st);
        });
    }

    fn render_player_post(&self, host: &dyn ClientHost, event: &mut RenderPlayerPostEvent<'_>) {
        if event.who.local || !host.on(MOD_ID) {
            return;
        }
        let Some(camera) = host.camera() else {
            return;
        };

        let icon = with_state(|st| {
            if !st.nametag_icons || !st.companion_status.connected {
                return None;
            }
            let uuid = st.entity_to_uuid.get(&event.player.id)?;
            if st.is_talking(uuid) {
                Some(hud::TagIconKind::Talking)
            } else if let Some(p) = st.companion_status.players.iter().find(|p| &p.uuid == uuid) {
                if p.disabled {
                    Some(hud::TagIconKind::Disabled)
                } else if p.disconnected {
                    Some(hud::TagIconKind::Disconnected)
                } else {
                    None
                }
            } else {
                None
            }
        });
        let Some(kind) = icon else {
            return;
        };

        let (rects, argb) = hud::tag_icon_rects(kind);
        let name_w = host
            .text_width(&mod_api::Text::literal(event.who.name))
            .map_or(event.who.name.len() as f32 * 6.0, |w| w as f32);
        let height = if event.player.baby { 0.9 } else { 1.8 };
        let offset = (name_w * 0.5 + 9.0) * TAG_PIXEL_UNIT;

        let draw = &mut *event.draw;
        draw.push();
        draw.translate([0.0, height + 0.5 - 4.0 * TAG_PIXEL_UNIT, 0.0]);
        draw.rotate_about([0.0, 1.0, 0.0], event.player.body_yaw - camera.yaw - 180.0, [0.0; 3]);

        for [x0, y0, x1, y1] in rects {
            let corners = [
                [-(offset + x0 * TAG_PIXEL_UNIT), -y0 * TAG_PIXEL_UNIT, 0.0],
                [-(offset + x1 * TAG_PIXEL_UNIT), -y0 * TAG_PIXEL_UNIT, 0.0],
                [-(offset + x1 * TAG_PIXEL_UNIT), -y1 * TAG_PIXEL_UNIT, 0.0],
                [-(offset + x0 * TAG_PIXEL_UNIT), -y1 * TAG_PIXEL_UNIT, 0.0],
            ];
            let _ = draw.quad(WHITE_TEX, corners, [0.0, 0.0, 1.0, 1.0], argb);
        }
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
        let handled = with_state(|st| st.handle_menu_click(event.screen.mouse));
        if handled { Flow::Cancel } else { Flow::Continue }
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
            with_state(|st| st.close_menu_requested = true);
            return Flow::Cancel;
        }
        if event.key == "key.keyboard.backspace" {
            with_state(|st| {
                st.group_name_input.pop();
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
                if st.group_name_input.chars().count() < 24 {
                    st.group_name_input.push(event.c);
                }
            });
            return Flow::Cancel;
        }
        Flow::Continue
    }
}
