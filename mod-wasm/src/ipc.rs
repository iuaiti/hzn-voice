//! IPC message definitions matching `packages/protocol-common/src/ipc.ts` (v1).

use serde::{Deserialize, Serialize};

pub const IPC_VERSION: u32 = 1;
pub const IPC_PLUGIN_CHANNEL: &str = "hzn_voice:ipc";
pub const IPC_OUTBOX_SETTING_KEY: &str = "ipc_outbox";
pub const IPC_OUTBOX_MAX_BYTES: usize = 48 * 1024;
pub const IPC_INBOX_FILE: &str = "ipc/companion_to_mod.json";

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListenerPoseDto {
    pub x: f64,
    pub y: f64,
    pub z: f64,
    pub yaw_deg: f32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpatialPlayerDto {
    pub uuid: String,
    pub entity_id: u32,
    pub name: String,
    pub x: f64,
    pub y: f64,
    pub z: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ModToCompanionMessage {
    #[serde(rename = "hello", rename_all = "camelCase")]
    Hello {
        v: u32,
        seq: u64,
        mod_version: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        player_uuid: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        player_name: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        server_address: Option<String>,
        transport: String,
    },
    #[serde(rename = "control", rename_all = "camelCase")]
    Control {
        v: u32,
        seq: u64,
        ptt_active: bool,
        whispering: bool,
        muted: bool,
        deafened: bool,
        disabled: bool,
        mic_test: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        activation_mode: Option<String>,
    },
    #[serde(rename = "spatial", rename_all = "camelCase")]
    Spatial {
        v: u32,
        seq: u64,
        listener: ListenerPoseDto,
        dimension: String,
        players: Vec<SpatialPlayerDto>,
    },
    #[serde(rename = "svc_server_payload", rename_all = "camelCase")]
    SvcServerPayload {
        v: u32,
        seq: u64,
        channel: String,
        data_base64: String,
    },
    #[serde(rename = "group_action", rename_all = "camelCase")]
    GroupAction {
        v: u32,
        seq: u64,
        action: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        group_id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        password: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        group_type: Option<String>,
    },
    #[serde(rename = "disconnect", rename_all = "camelCase")]
    Disconnect { v: u32, seq: u64 },
}

impl ModToCompanionMessage {
    pub fn seq(&self) -> u64 {
        match self {
            Self::Hello { seq, .. }
            | Self::Control { seq, .. }
            | Self::Spatial { seq, .. }
            | Self::SvcServerPayload { seq, .. }
            | Self::GroupAction { seq, .. }
            | Self::Disconnect { seq, .. } => *seq,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VoicePlayerView {
    pub uuid: String,
    pub name: String,
    #[serde(default)]
    pub muted: bool,
    #[serde(default)]
    pub disabled: bool,
    #[serde(default)]
    pub disconnected: bool,
    #[serde(default)]
    pub group_id: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceGroupView {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub has_password: bool,
    #[serde(default)]
    pub group_type: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompanionStatusMessage {
    #[serde(default)]
    pub seq: u64,
    #[serde(default)]
    pub connected: bool,
    #[serde(default)]
    pub protocol: String,
    #[serde(default)]
    pub svc_compat_version: Option<u32>,
    #[serde(default)]
    pub server_host: Option<String>,
    #[serde(default)]
    pub muted: bool,
    #[serde(default)]
    pub deafened: bool,
    #[serde(default)]
    pub disabled: bool,
    #[serde(default)]
    pub transmitting: bool,
    #[serde(default)]
    pub whispering: bool,
    #[serde(default = "default_db")]
    pub mic_level_db: f32,
    #[serde(default)]
    pub self_uuid: Option<String>,
    #[serde(default)]
    pub talking_uuids: Vec<String>,
    #[serde(default)]
    pub players: Vec<VoicePlayerView>,
    #[serde(default)]
    pub groups: Vec<VoiceGroupView>,
    #[serde(default)]
    pub my_group_id: Option<String>,
    #[serde(default)]
    pub activation_mode: Option<String>,
    #[serde(default)]
    pub last_error: Option<String>,
}

fn default_db() -> f32 {
    -127.0
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompanionSvcClientPayloadMessage {
    #[serde(default)]
    pub seq: u64,
    pub channel: String,
    pub data_base64: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompanionNoticeMessage {
    #[allow(dead_code)]
    #[serde(default)]
    pub seq: u64,
    #[allow(dead_code)]
    #[serde(default)]
    pub level: String,
    pub text: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "type")]
pub enum CompanionToModMessage {
    #[serde(rename = "status")]
    Status(CompanionStatusMessage),
    #[allow(dead_code)]
    #[serde(rename = "svc_client_payload")]
    SvcClientPayload(CompanionSvcClientPayloadMessage),
    #[serde(rename = "notice")]
    Notice(CompanionNoticeMessage),
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModIpcOutboxFile {
    pub v: u32,
    pub updated_at_ms: u64,
    pub messages: Vec<ModToCompanionMessage>,
}

pub fn encode_outbox_bounded(
    updated_at_ms: u64,
    messages: &[ModToCompanionMessage],
) -> Option<String> {
    for start in 0..messages.len() {
        let outbox = ModIpcOutboxFile {
            v: IPC_VERSION,
            updated_at_ms,
            messages: messages[start..].to_vec(),
        };
        let Ok(json) = serde_json::to_string(&outbox) else {
            continue;
        };
        if json.len() <= IPC_OUTBOX_MAX_BYTES {
            return Some(json);
        }
    }
    None
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompanionIpcInboxFile {
    #[allow(dead_code)]
    #[serde(default)]
    pub v: u32,
    #[allow(dead_code)]
    #[serde(default)]
    pub updated_at_ms: u64,
    #[serde(default)]
    pub last_ack_seq: u64,
    pub status: CompanionStatusMessage,
    #[serde(default)]
    pub outgoing_payloads: Vec<CompanionSvcClientPayloadMessage>,
    #[serde(default)]
    pub notices: Vec<CompanionNoticeMessage>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outbox_serializes_expected_camel_case_fields() {
        let msg = ModToCompanionMessage::Control {
            v: IPC_VERSION,
            seq: 5,
            ptt_active: true,
            whispering: false,
            muted: false,
            deafened: false,
            disabled: false,
            mic_test: false,
            activation_mode: Some("vad".to_owned()),
        };
        let json = serde_json::to_string(&msg).unwrap();
        assert!(json.contains("\"type\":\"control\""));
        assert!(json.contains("\"pttActive\":true"));
        assert!(json.contains("\"micTest\":false"));
        assert!(json.contains("\"activationMode\":\"vad\""));
    }

    #[test]
    fn inbox_deserializes_companion_snapshot() {
        let raw = r#"{
          "v": 1,
          "updatedAtMs": 1000,
          "status": {
            "type": "status",
            "v": 1,
            "seq": 9,
            "connected": true,
            "protocol": "svc",
            "svcCompatVersion": 21,
            "muted": false,
            "deafened": false,
            "disabled": false,
            "transmitting": true,
            "whispering": false,
            "micLevelDb": -18.5,
            "talkingUuids": ["11111111-1111-1111-1111-111111111111"],
            "players": [],
            "groups": []
          },
          "outgoingPayloads": [],
          "notices": []
        }"#;
        let parsed: CompanionIpcInboxFile = serde_json::from_str(raw).unwrap();
        assert!(parsed.status.connected);
        assert_eq!(parsed.status.protocol, "svc");
        assert_eq!(parsed.status.svc_compat_version, Some(21));
        assert_eq!(parsed.status.talking_uuids.len(), 1);
    }

    #[test]
    fn encode_outbox_bounded_drops_oldest_when_over_limit() {
        let big_payload = "A".repeat(30 * 1024);
        let msgs = vec![
            ModToCompanionMessage::SvcServerPayload {
                v: IPC_VERSION,
                seq: 1,
                channel: "voicechat:states".to_owned(),
                data_base64: big_payload.clone(),
            },
            ModToCompanionMessage::SvcServerPayload {
                v: IPC_VERSION,
                seq: 2,
                channel: "voicechat:secret".to_owned(),
                data_base64: big_payload,
            },
            ModToCompanionMessage::Control {
                v: IPC_VERSION,
                seq: 3,
                ptt_active: false,
                whispering: false,
                muted: true,
                deafened: false,
                disabled: false,
                mic_test: false,
                activation_mode: Some("vad".to_owned()),
            },
        ];
        let encoded = encode_outbox_bounded(1234, &msgs).unwrap();
        assert!(encoded.len() <= IPC_OUTBOX_MAX_BYTES);
        assert!(!encoded.contains("\"seq\":1"));
        assert!(encoded.contains("\"seq\":2"));
        assert!(encoded.contains("\"seq\":3"));
    }
}
