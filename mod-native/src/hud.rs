//! Clean-room Voice HUD, 3D nametag speaker icon geometry, and interactive Voice Menu (V).

use crate::state::{ClickRegion, MOD_VERSION, MenuAction, VoiceState};
use crate::svc_client::PreferredCompat;
use mod_api::{Corner, Corners, DrawContext};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TagIconKind {
    Talking,
    Whispering,
    Disabled,
    Disconnected,
}

/// Returns clean-room speaker/disabled icon rectangles `[x0, y0, x1, y1]` in 16x16 Y-up font
/// pixels (`x0 < x1`, `y0 < y1`) centered around `[0, 0]` and a 24-bit RGB tint color for
/// `BlockEntityDrawContext::quad`.
pub fn tag_icon_rects(kind: TagIconKind) -> (Vec<[f32; 4]>, u32) {
    let mut rects = vec![[-5.0, -2.5, -2.5, 2.5], [-2.5, -4.5, 0.5, 4.5]];
    match kind {
        TagIconKind::Talking => {
            rects.push([2.0, -2.5, 3.3, 2.5]);
            rects.push([4.5, -4.5, 5.8, 4.5]);
            (rects, 0x4A_DE80)
        }
        TagIconKind::Whispering => {
            rects.push([2.0, -2.5, 3.3, 2.5]);
            (rects, 0x38_BDF8)
        }
        TagIconKind::Disabled => {
            rects.push([2.0, 2.0, 3.5, 3.5]);
            rects.push([3.5, 0.5, 5.0, 2.0]);
            rects.push([3.5, -2.0, 5.0, -0.5]);
            rects.push([2.0, -3.5, 3.5, -2.0]);
            (rects, 0xF8_7171)
        }
        TagIconKind::Disconnected => {
            rects.push([2.0, -1.0, 5.0, 1.0]);
            (rects, 0x94_A3B8)
        }
    }
}

pub fn draw_hud(
    draw: &mut dyn DrawContext,
    corners: &mut Corners,
    top_left_free: bool,
    bottom_left_free: bool,
    st: &VoiceState,
) {
    if !st.hud_visible {
        return;
    }

    let status = &st.status;
    let (mic_label, accent) = if !st.enabled {
        ("OFF", 0xFF94_A3B8)
    } else if st.deafened {
        ("DEAF", 0xFFFB_923C)
    } else if st.muted {
        ("MUTE", 0xFFF8_7171)
    } else if status.transmitting && (status.whispering || st.whispering) {
        ("WHISP", 0xFF38_BDF8)
    } else if status.transmitting || st.ptt_latched {
        ("TALK", 0xFF4A_DE80)
    } else if st.activation_mode.as_str() == "vad" {
        ("VAD", 0xFFE2_E8F0)
    } else {
        ("PTT", 0xFFE2_E8F0)
    };

    let conn_color = if status.connected {
        0xFF4A_DE80
    } else {
        0xFFFB_BF24
    };
    let text = format!("SVC | {mic_label}");
    let badge_w = (draw.text_width(&text) + 22.0).max(88.0);
    let badge_h = 18.0;

    if bottom_left_free {
        let (x, y) = corners.place(Corner::BottomLeft, badge_w, badge_h);
        draw.fill([x, y, badge_w, badge_h], 0xB80F_172A);
        draw.fill([x, y, 2.5, badge_h], accent);
        draw.fill([x + 6.0, y + 6.0, 6.0, 6.0], conn_color);
        draw.text(&text, [x + 16.0, y + 5.0], 0xFFF8_FAFC, true);

        if status.connected && !status.talking_uuids.is_empty() {
            let mut speakers: Vec<(&str, bool)> = Vec::new();
            for uuid in &status.talking_uuids {
                if status
                    .self_uuid
                    .as_deref()
                    .is_some_and(|me| me.eq_ignore_ascii_case(uuid))
                {
                    continue;
                }
                if let Some(p) = status
                    .players
                    .iter()
                    .find(|p| p.uuid.eq_ignore_ascii_case(uuid))
                {
                    let is_whisper = status
                        .whispering_uuids
                        .iter()
                        .any(|w| w.eq_ignore_ascii_case(uuid));
                    speakers.push((p.name.as_str(), is_whisper));
                    if speakers.len() >= 4 {
                        break;
                    }
                }
            }
            if !speakers.is_empty() {
                let mut spk_w = 88.0_f32;
                for (name, _) in &speakers {
                    spk_w = spk_w.max(draw.text_width(name) + 20.0);
                }
                let spk_h = (speakers.len() as f32) * 12.0 + 6.0;
                let (sx, sy) = corners.place(Corner::BottomLeft, spk_w, spk_h);
                draw.fill([sx, sy, spk_w, spk_h], 0xA80F_172A);
                for (idx, (name, is_whisper)) in speakers.iter().enumerate() {
                    let row_y = sy + 4.0 + (idx as f32) * 12.0;
                    let col = if *is_whisper { 0xFF38_BDF8 } else { 0xFF4A_DE80 };
                    draw.fill([sx + 6.0, row_y + 1.5, 5.0, 5.0], col);
                    draw.text(name, [sx + 15.0, row_y], col, true);
                }
            }
        }
    }

    if top_left_free && let Some(my_group_id) = status.my_group_id.as_deref() {
        let group_name = status
            .groups
            .iter()
            .find(|g| g.id == my_group_id)
            .map_or("Group", |g| g.name.as_str());
        let members: Vec<_> = status
            .players
            .iter()
            .filter(|p| p.group_id.as_deref() == Some(my_group_id))
            .take(8)
            .collect();

        let header = format!("Group: {group_name}");
        let mut max_w = draw.text_width(&header) + 16.0;
        for m in &members {
            max_w = max_w.max(draw.text_width(&m.name) + 22.0);
        }
        max_w = max_w.max(110.0);
        let panel_h = 18.0 + (members.len() as f32) * 12.0 + 4.0;
        let (gx, gy) = corners.place(Corner::TopLeft, max_w, panel_h);

        draw.fill([gx, gy, max_w, panel_h], 0xA80F_172A);
        draw.text(&header, [gx + 6.0, gy + 5.0], 0xFF38_BDF8, true);

        for (idx, member) in members.iter().enumerate() {
            let row_y = gy + 18.0 + (idx as f32) * 12.0;
            let talking = st.is_talking(&member.uuid)
                || (status.self_uuid.as_deref() == Some(member.uuid.as_str())
                    && status.transmitting);
            let dot = if talking {
                0xFF4A_DE80
            } else if member.disabled || member.muted {
                0xFFF8_7171
            } else {
                0xFF64_748B
            };
            draw.fill([gx + 6.0, row_y + 2.0, 5.0, 5.0], dot);
            draw.text(
                &member.name,
                [gx + 15.0, row_y],
                if talking { 0xFFFFFFFF } else { 0xFFCB_D5E1 },
                true,
            );
        }
    }
}

fn over(r: [f32; 4], m: [f32; 2]) -> bool {
    m[0] >= r[0] && m[0] <= r[0] + r[2] && m[1] >= r[1] && m[1] <= r[1] + r[3]
}

fn draw_button(
    draw: &mut dyn DrawContext,
    regions: &mut Vec<ClickRegion>,
    rect: [f32; 4],
    label: &str,
    active: bool,
    mouse: [f32; 2],
    action: MenuAction,
) {
    let hovered = over(rect, mouse);
    let bg = if active {
        0xFF1D_4ED8
    } else if hovered {
        0xFF33_4155
    } else {
        0xFF1E_293B
    };
    draw.fill(rect, bg);
    draw.fill([rect[0], rect[1], rect[2], 1.0], 0xFF47_5569);
    let tx = rect[0] + ((rect[2] - draw.text_width(label)) * 0.5).max(4.0);
    draw.text(label, [tx, rect[1] + (rect[3] - 8.0) * 0.5], 0xFFF8_FAFC, true);
    regions.push(ClickRegion { rect, action });
}

pub fn draw_voice_menu(draw: &mut dyn DrawContext, mouse: [f32; 2], st: &mut VoiceState) {
    let [sw, sh] = draw.size();
    st.menu_regions.clear();

    draw.fill([0.0, 0.0, sw, sh], 0x9902_0617);
    let pw = (sw - 40.0).clamp(340.0, 520.0);
    let ph = (sh - 36.0).clamp(248.0, 348.0);
    let px = ((sw - pw) * 0.5).floor();
    let py = ((sh - ph) * 0.5).floor();

    draw.fill([px, py, pw, ph], 0xEE0F_172A);
    draw.fill([px, py, pw, 1.5], 0xFF38_BDF8);
    draw.fill([px, py + ph - 1.5, pw, 1.5], 0xFF38_BDF8);

    let status = st.status.clone();
    let title = if status.connected {
        format!(
            "Horizon Voice v{MOD_VERSION} (SVC v{} · {}) - Connected{}",
            status.compat_version,
            status.backend_name,
            status
                .server_host
                .as_deref()
                .map_or(String::new(), |h| format!(" @ {h}"))
        )
    } else {
        format!(
            "Horizon Voice v{MOD_VERSION} (SVC v{} · {}) - Waiting for Voice Server",
            status.compat_version, status.backend_name
        )
    };
    draw.text(&title, [px + 12.0, py + 10.0], 0xFF38_BDF8, true);

    let bw = (pw - 48.0) / 5.0;
    let by = py + 26.0;
    let act_mode = st.activation_mode.as_str();
    draw_button(
        draw,
        &mut st.menu_regions,
        [px + 12.0, by, bw, 20.0],
        if st.muted { "Mic: MUTED" } else { "Mic: ON" },
        st.muted,
        mouse,
        MenuAction::ToggleMute,
    );
    draw_button(
        draw,
        &mut st.menu_regions,
        [px + 18.0 + bw, by, bw, 20.0],
        if act_mode == "vad" { "Mode: VAD" } else { "Mode: PTT" },
        act_mode == "vad",
        mouse,
        MenuAction::ToggleActivationMode,
    );
    draw_button(
        draw,
        &mut st.menu_regions,
        [px + 24.0 + bw * 2.0, by, bw, 20.0],
        if st.deafened { "Deafen: ON" } else { "Deafen" },
        st.deafened,
        mouse,
        MenuAction::ToggleDeafen,
    );
    draw_button(
        draw,
        &mut st.menu_regions,
        [px + 30.0 + bw * 3.0, by, bw, 20.0],
        if st.enabled { "Voice: ON" } else { "Voice: OFF" },
        !st.enabled,
        mouse,
        MenuAction::ToggleEnabled,
    );
    draw_button(
        draw,
        &mut st.menu_regions,
        [px + 36.0 + bw * 4.0, by, bw, 20.0],
        if st.mic_test { "Test: ON" } else { "Mic Test" },
        st.mic_test,
        mouse,
        MenuAction::ToggleMicTest,
    );

    let meter_y = py + 52.0;
    let meter_w = pw - 24.0;
    draw.fill([px + 12.0, meter_y, meter_w, 8.0], 0xFF1E_293B);
    let norm = ((status.mic_level_db + 60.0) / 60.0).clamp(0.0, 1.0);
    let fill_col = if status.transmitting {
        0xFF4A_DE80
    } else {
        0xFF38_BDF8
    };
    draw.fill([px + 12.0, meter_y, meter_w * norm, 8.0], fill_col);
    if act_mode == "vad" {
        let vad_norm = ((st.vad_threshold_db + 60.0) / 60.0).clamp(0.0, 1.0);
        let vad_x = px + 12.0 + meter_w * vad_norm;
        draw.fill([vad_x, meter_y - 1.0, 2.0, 10.0], 0xFFFB_BF24);
    }

    // Quick persistent config row: VAD threshold, Mic Gain, and SVC Protocol (2.6.x default)
    let cy = py + 66.0;
    let mut cx = px + 12.0;
    draw_button(
        draw,
        &mut st.menu_regions,
        [cx, cy, 18.0, 18.0],
        "-",
        false,
        mouse,
        MenuAction::AdjustVad(-2.0),
    );
    cx += 20.0;
    draw.fill([cx, cy, 66.0, 18.0], 0xFF02_0617);
    let vad_txt = format!("VAD {}dB", st.vad_threshold_db.round() as i32);
    let vad_tx = cx + ((66.0 - draw.text_width(&vad_txt)) * 0.5).max(2.0);
    draw.text(&vad_txt, [vad_tx, cy + 5.0], 0xFFFB_BF24, false);
    cx += 68.0;
    draw_button(
        draw,
        &mut st.menu_regions,
        [cx, cy, 18.0, 18.0],
        "+",
        false,
        mouse,
        MenuAction::AdjustVad(2.0),
    );
    cx += 26.0;

    draw_button(
        draw,
        &mut st.menu_regions,
        [cx, cy, 18.0, 18.0],
        "-",
        false,
        mouse,
        MenuAction::AdjustMicGain(-0.10),
    );
    cx += 20.0;
    draw.fill([cx, cy, 64.0, 18.0], 0xFF02_0617);
    let gain_txt = format!("Gain {}%", (st.mic_gain * 100.0).round() as i32);
    let gain_tx = cx + ((64.0 - draw.text_width(&gain_txt)) * 0.5).max(2.0);
    draw.text(&gain_txt, [gain_tx, cy + 5.0], 0xFFE2_E8F0, false);
    cx += 66.0;
    draw_button(
        draw,
        &mut st.menu_regions,
        [cx, cy, 18.0, 18.0],
        "+",
        false,
        mouse,
        MenuAction::AdjustMicGain(0.10),
    );
    cx += 26.0;

    let proto_w = (px + pw - 12.0 - cx).max(90.0);
    let proto_label = format!(
        "SVC: {}",
        PreferredCompat::from_choice(st.svc_compat_choice).short_label()
    );
    draw_button(
        draw,
        &mut st.menu_regions,
        [cx, cy, proto_w, 18.0],
        &proto_label,
        st.svc_compat_choice == 2,
        mouse,
        MenuAction::CycleSvcCompat,
    );

    let gy = py + 90.0;
    let input_rect = [px + 12.0, gy, pw - 196.0, 20.0];
    draw.fill(input_rect, 0xFF02_0617);
    draw.text(
        &format!("Group: {}_", st.group_name_input),
        [input_rect[0] + 6.0, gy + 6.0],
        0xFFE2_E8F0,
        false,
    );
    let group_type_label = st.selected_group_type_label();
    draw_button(
        draw,
        &mut st.menu_regions,
        [px + pw - 178.0, gy, 56.0, 20.0],
        group_type_label,
        false,
        mouse,
        MenuAction::CycleGroupType,
    );
    draw_button(
        draw,
        &mut st.menu_regions,
        [px + pw - 118.0, gy, 52.0, 20.0],
        "Create",
        false,
        mouse,
        MenuAction::CreateGroup,
    );
    draw_button(
        draw,
        &mut st.menu_regions,
        [px + pw - 62.0, gy, 50.0, 20.0],
        "Leave",
        status.my_group_id.is_some(),
        mouse,
        MenuAction::LeaveGroup,
    );

    let list_y = py + 118.0;
    let col_w = (pw - 32.0) * 0.5;
    let list_bottom = py + ph - 34.0;
    let max_groups = (((list_bottom - (list_y + 14.0)) / 20.0).floor() as usize).clamp(1, 6);
    let max_players = (((list_bottom - (list_y + 14.0)) / 14.0).floor() as usize).clamp(1, 8);
    let groups_heading = if status.connected && !status.groups_enabled {
        "Voice Groups (off)"
    } else {
        "Voice Groups"
    };
    draw.text(groups_heading, [px + 12.0, list_y], 0xFF94_A3B8, true);
    draw.text("Players", [px + 20.0 + col_w, list_y], 0xFF94_A3B8, true);

    for (idx, grp) in status.groups.iter().take(max_groups).enumerate() {
        let ry = list_y + 14.0 + (idx as f32) * 20.0;
        let in_mine = status.my_group_id.as_deref() == Some(grp.id.as_str());
        let pw_prefix = if grp.has_password { "[PW] " } else { "" };
        let label = format!("{pw_prefix}{} ({})", grp.name, grp.group_type);
        draw_button(
            draw,
            &mut st.menu_regions,
            [px + 12.0, ry, col_w, 18.0],
            &label,
            in_mine,
            mouse,
            MenuAction::JoinGroup(grp.id_num),
        );
    }

    for (idx, p) in status.players.iter().take(max_players).enumerate() {
        let ry = list_y + 14.0 + (idx as f32) * 14.0;
        let talking = st.is_talking(&p.uuid);
        let tag = if talking {
            "[TALK]"
        } else if p.disabled {
            "[OFF]"
        } else if p.muted {
            "[MUTE]"
        } else {
            "[OK]"
        };
        let color = if talking { 0xFF4A_DE80 } else { 0xFFCB_D5E1 };
        draw.text(
            &format!("{tag} {}", p.name),
            [px + 20.0 + col_w, ry],
            color,
            true,
        );
    }

    if let Some(err) = status.last_error.as_deref().or(status.last_notice.as_deref()) {
        draw.text(err, [px + 12.0, py + ph - 22.0], 0xFFFB_BF24, false);
    }

    draw_button(
        draw,
        &mut st.menu_regions,
        [px + pw - 74.0, py + ph - 28.0, 62.0, 20.0],
        "Done",
        false,
        mouse,
        MenuAction::Close,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tag_icon_rects_are_valid_ccw_and_24bit_rgb() {
        for kind in [
            TagIconKind::Talking,
            TagIconKind::Whispering,
            TagIconKind::Disabled,
            TagIconKind::Disconnected,
        ] {
            let (rects, rgb) = tag_icon_rects(kind);
            assert!(!rects.is_empty());
            assert!(rgb <= 0x00FF_FFFF, "rgb tint must fit 24-bit color: {rgb:#x}");
            for [x0, y0, x1, y1] in rects {
                assert!(x0 < x1 && y0 < y1, "invalid rect bounds: {:?}", [x0, y0, x1, y1]);
            }
        }
    }
}
