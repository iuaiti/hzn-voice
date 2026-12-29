//! Simple Voice Chat plugin-channel and UDP packet codecs (compat v21, v20, v18).

use crate::crypto::{SvcCipherMode, decrypt_svc_payload, encrypt_svc_payload};
use crate::spatial::Vec3;
use crate::wire::{ByteReader, ByteWriter};

pub const SVC_MAGIC_BYTE: u8 = 0xff;
pub const SVC_NONCE_SIZE: usize = 16;
pub const SVC_MAX_VOICE_PACKET_SIZE: usize = 2048;
pub const SVC_MAX_OPUS_PAYLOAD_SIZE: usize = 1275;

const WHISPER_MASK: u8 = 0b01;
const HAS_CATEGORY_MASK: u8 = 0b10;

pub const SVC_CLIENT_CHANNELS: &[&str] = &[
    "voicechat:secret",
    "voicechat:state",
    "voicechat:states",
    "voicechat:remove_state",
    "voicechat:add_group",
    "voicechat:remove_group",
    "voicechat:joined_group",
    "voicechat:add_category",
    "voicechat:remove_category",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GroupType {
    Normal,
    Open,
    Isolated,
}

impl GroupType {
    pub fn from_i16(val: i16) -> Self {
        match val {
            1 => Self::Open,
            2 => Self::Isolated,
            _ => Self::Normal,
        }
    }

    pub fn to_i16(self) -> i16 {
        match self {
            Self::Normal => 0,
            Self::Open => 1,
            Self::Isolated => 2,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Open => "open",
            Self::Isolated => "isolated",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SvcCodecMode {
    Voip = 0,
    Audio = 1,
    RestrictedLowDelay = 2,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SvcSecretData {
    pub secret: [u8; 16],
    pub connection_id: u128,
    pub server_port: u16,
    pub player_uuid: u128,
    pub codec: SvcCodecMode,
    pub voice_chat_distance: f32,
    pub keep_alive_ms: u64,
    pub groups_enabled: bool,
    pub voice_host: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SvcPlayerState {
    pub uuid: u128,
    pub name: String,
    pub muted: bool,
    pub force_muted: bool,
    pub disabled: bool,
    pub force_disabled: bool,
    pub disconnected: bool,
    pub group_id: Option<u128>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SvcClientGroup {
    pub id: u128,
    pub name: String,
    pub has_password: bool,
    pub hidden: bool,
    pub group_type: GroupType,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SvcJoinedGroup {
    pub group_id: Option<u128>,
    pub wrong_password: bool,
}

/// Extracts hostname/IP from a Minecraft server address string such as `"play.example.com:25565"`,
/// `"[::1]:25565"`, or `"192.168.1.5"`.
pub fn extract_mc_host(address: Option<&str>) -> Option<String> {
    let trimmed = address?.trim();
    if trimmed.is_empty() {
        return None;
    }
    let host = if trimmed.starts_with('[') {
        match trimmed.find(']') {
            Some(end) if end > 1 => &trimmed[1..end],
            _ => trimmed,
        }
    } else if let (Some(first), Some(last)) = (trimmed.find(':'), trimmed.rfind(':'))
        && first > 0
        && first == last
    {
        &trimmed[..first]
    } else {
        trimmed
    };
    if host.is_empty() {
        None
    } else {
        Some(host.to_owned())
    }
}

/// Resolves Simple Voice Chat's `voice_host` setting against the Minecraft server hostname & port.
pub fn parse_voice_host(voice_host: &str, mc_server_ip: &str, server_port: u16) -> (String, u16) {
    let trimmed = voice_host.trim();
    if trimmed.is_empty() {
        return (mc_server_ip.to_owned(), server_port);
    }
    if trimmed.bytes().all(|b| b.is_ascii_digit()) {
        if let Ok(port) = trimmed.parse::<u16>()
            && port > 0
        {
            return (mc_server_ip.to_owned(), port);
        }
        return (mc_server_ip.to_owned(), server_port);
    }
    if let Some(rest) = trimmed.strip_prefix('[')
        && let Some(end_bracket) = rest.find(']')
    {
        let host = &rest[..end_bracket];
        let port = rest[end_bracket + 1..]
            .strip_prefix(':')
            .and_then(|p| p.parse::<u16>().ok())
            .filter(|&p| p > 0)
            .unwrap_or(server_port);
        return (
            if host.is_empty() {
                mc_server_ip.to_owned()
            } else {
                host.to_owned()
            },
            port,
        );
    }
    if let (Some(first), Some(last)) = (trimmed.find(':'), trimmed.rfind(':'))
        && first == last
    {
        let host = &trimmed[..first];
        let port = trimmed[first + 1..]
            .parse::<u16>()
            .ok()
            .filter(|&p| p > 0)
            .unwrap_or(server_port);
        return (
            if host.is_empty() {
                mc_server_ip.to_owned()
            } else {
                host.to_owned()
            },
            port,
        );
    }
    (trimmed.to_owned(), server_port)
}

pub fn encode_request_secret(compatibility_version: i32) -> Vec<u8> {
    ByteWriter::with_capacity(4)
        .write_i32(compatibility_version)
        .into_vec()
}

pub fn decode_secret_packet(buf: &[u8], compatibility_version: i32) -> Result<SvcSecretData, String> {
    let mut r = ByteReader::new(buf);
    let secret = r.read_fixed::<16>()?;
    let has_connection_id = compatibility_version >= 21;
    let connection_id = if has_connection_id { r.read_uuid()? } else { 0 };
    let port_raw = r.read_i32()?;
    let server_port = u16::try_from(port_raw)
        .ok()
        .filter(|&p| p > 0)
        .ok_or_else(|| format!("Invalid SVC UDP port: {port_raw}"))?;
    let player_uuid = r.read_uuid()?;
    let codec = match r.read_u8()? {
        1 => SvcCodecMode::Audio,
        2 => SvcCodecMode::RestrictedLowDelay,
        _ => SvcCodecMode::Voip,
    };
    let _mtu_raw = r.read_i32()?;
    let voice_chat_distance = (r.read_f64()? as f32).clamp(1.0, 256.0);
    let keep_alive_ms = u64::try_from(r.read_i32()?.max(250)).unwrap_or(1000);
    let groups_enabled = r.read_bool()?;
    let voice_host = r.read_string(32767)?;
    let _allow_recording = r.read_bool()?;
    if r.remaining() != 0 {
        return Err(format!(
            "Unexpected {} trailing bytes in SVC secret packet (v{compatibility_version})",
            r.remaining()
        ));
    }

    Ok(SvcSecretData {
        secret,
        connection_id: if has_connection_id {
            connection_id
        } else {
            player_uuid
        },
        server_port,
        player_uuid,
        codec,
        voice_chat_distance,
        keep_alive_ms,
        groups_enabled,
        voice_host,
    })
}

#[cfg(test)]
pub fn encode_secret_packet(data: &SvcSecretData, compatibility_version: i32) -> Vec<u8> {
    let mut w = ByteWriter::default().write_bytes(&data.secret);
    if compatibility_version >= 21 {
        w = w.write_uuid(data.connection_id);
    }
    w.write_i32(i32::from(data.server_port))
        .write_uuid(data.player_uuid)
        .write_u8(data.codec as u8)
        .write_i32(1024)
        .write_f64(f64::from(data.voice_chat_distance))
        .write_i32(data.keep_alive_ms as i32)
        .write_bool(data.groups_enabled)
        .write_string(&data.voice_host, 32767)
        .expect("valid voice_host")
        .write_bool(false)
        .into_vec()
}

pub fn encode_client_state(
    compatibility_version: i32,
    muted: bool,
    disabled: bool,
) -> (&'static str, Vec<u8>) {
    if compatibility_version >= 21 {
        (
            "voicechat:client_state",
            ByteWriter::with_capacity(2)
                .write_bool(muted)
                .write_bool(disabled)
                .into_vec(),
        )
    } else {
        (
            "voicechat:update_state",
            ByteWriter::with_capacity(1).write_bool(disabled).into_vec(),
        )
    }
}

fn read_single_player_state(
    r: &mut ByteReader<'_>,
    compatibility_version: i32,
) -> Result<SvcPlayerState, String> {
    if compatibility_version >= 21 {
        let flags = r.read_u8()?;
        let muted = (flags & (1 << 0)) != 0;
        let force_muted = (flags & (1 << 1)) != 0;
        let disabled = (flags & (1 << 2)) != 0;
        let force_disabled = (flags & (1 << 3)) != 0;
        let disconnected = (flags & (1 << 4)) != 0;
        let has_group = (flags & (1 << 5)) != 0;
        let uuid = r.read_uuid()?;
        let name = r.read_string(256)?;
        let group_id = if has_group { Some(r.read_uuid()?) } else { None };
        Ok(SvcPlayerState {
            uuid,
            name,
            muted,
            force_muted,
            disabled,
            force_disabled,
            disconnected,
            group_id,
        })
    } else {
        let disabled = r.read_bool()?;
        let disconnected = r.read_bool()?;
        let uuid = r.read_uuid()?;
        let name = r.read_string(256)?;
        let has_group = r.read_bool()?;
        let group_id = if has_group { Some(r.read_uuid()?) } else { None };
        Ok(SvcPlayerState {
            uuid,
            name,
            muted: false,
            force_muted: false,
            disabled,
            force_disabled: false,
            disconnected,
            group_id,
        })
    }
}

pub fn decode_player_state_packet(
    buf: &[u8],
    compatibility_version: i32,
) -> Result<SvcPlayerState, String> {
    read_single_player_state(&mut ByteReader::new(buf), compatibility_version)
}

pub fn decode_player_states_packet(
    buf: &[u8],
    compatibility_version: i32,
) -> Result<Vec<SvcPlayerState>, String> {
    let mut r = ByteReader::new(buf);
    let count = r.read_i32()?;
    if !(0..=10_000).contains(&count) {
        return Err(format!("PlayerStates count out of bounds: {count}"));
    }
    let mut out = Vec::with_capacity(count as usize);
    for _ in 0..count {
        out.push(read_single_player_state(&mut r, compatibility_version)?);
    }
    Ok(out)
}

pub fn decode_remove_player_state_packet(buf: &[u8]) -> Result<u128, String> {
    ByteReader::new(buf).read_uuid()
}

pub fn decode_add_group_packet(buf: &[u8]) -> Result<SvcClientGroup, String> {
    let mut r = ByteReader::new(buf);
    let id = r.read_uuid()?;
    let name = r.read_string(24)?;
    let has_password = r.read_bool()?;
    let _persistent = r.read_bool()?;
    let hidden = r.read_bool()?;
    let group_type = GroupType::from_i16(r.read_i16()?);
    Ok(SvcClientGroup {
        id,
        name,
        has_password,
        hidden,
        group_type,
    })
}

pub fn decode_remove_group_packet(buf: &[u8]) -> Result<u128, String> {
    ByteReader::new(buf).read_uuid()
}

pub fn encode_create_group_packet(
    name: &str,
    password: Option<&str>,
    group_type: GroupType,
) -> Result<Vec<u8>, String> {
    let mut w = ByteWriter::default()
        .write_string(name, 24)?
        .write_bool(password.is_some());
    if let Some(pw) = password {
        w = w.write_string(pw, 256)?;
    }
    Ok(w.write_i16(group_type.to_i16()).into_vec())
}

pub fn encode_join_group_packet(group_id: u128, password: Option<&str>) -> Result<Vec<u8>, String> {
    let mut w = ByteWriter::default()
        .write_uuid(group_id)
        .write_bool(password.is_some());
    if let Some(pw) = password {
        w = w.write_string(pw, 256)?;
    }
    Ok(w.into_vec())
}

pub fn decode_joined_group_packet(buf: &[u8]) -> Result<SvcJoinedGroup, String> {
    let mut r = ByteReader::new(buf);
    let has_group = r.read_bool()?;
    let group_id = if has_group { Some(r.read_uuid()?) } else { None };
    let wrong_password = r.read_bool()?;
    Ok(SvcJoinedGroup {
        group_id,
        wrong_password,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum SvcUdpPacketId {
    Mic = 0x01,
    PlayerSound = 0x02,
    GroupSound = 0x03,
    LocationSound = 0x04,
    Authenticate = 0x05,
    AuthenticateAck = 0x06,
    Ping = 0x07,
    KeepAlive = 0x08,
    ConnectionCheck = 0x09,
    ConnectionCheckAck = 0x0a,
}

#[derive(Clone, Debug, PartialEq)]
pub enum SvcUdpMessage {
    Mic {
        data: Vec<u8>,
        sequence_number: i64,
        whispering: bool,
    },
    PlayerSound {
        channel_id: u128,
        sender: u128,
        data: Vec<u8>,
        sequence_number: i64,
        distance: f32,
        whispering: bool,
    },
    GroupSound {
        channel_id: u128,
        sender: u128,
        data: Vec<u8>,
        sequence_number: i64,
    },
    LocationSound {
        channel_id: u128,
        sender: u128,
        location: Vec3,
        data: Vec<u8>,
        sequence_number: i64,
        distance: f32,
    },
    Authenticate {
        player_uuid: Option<u128>,
        secret: Option<[u8; 16]>,
    },
    AuthenticateAck {
        nonce: Option<[u8; SVC_NONCE_SIZE]>,
    },
    Ping {
        raw_body: Vec<u8>,
    },
    KeepAlive,
    ConnectionCheck {
        nonce: Option<[u8; SVC_NONCE_SIZE]>,
    },
    ConnectionCheckAck,
}

pub fn encode_svc_udp_inner(msg: &SvcUdpMessage, compatibility_version: i32) -> Result<Vec<u8>, String> {
    let mut w = ByteWriter::default();
    match msg {
        SvcUdpMessage::Mic {
            data,
            sequence_number,
            whispering,
        } => {
            w = w
                .write_u8(SvcUdpPacketId::Mic as u8)
                .write_byte_array(data)
                .write_i64(*sequence_number)
                .write_bool(*whispering);
        }
        SvcUdpMessage::PlayerSound {
            channel_id,
            sender,
            data,
            sequence_number,
            distance,
            whispering,
        } => {
            let flags = if *whispering { WHISPER_MASK } else { 0 };
            w = w
                .write_u8(SvcUdpPacketId::PlayerSound as u8)
                .write_uuid(*channel_id)
                .write_uuid(*sender)
                .write_byte_array(data)
                .write_i64(*sequence_number)
                .write_f32(*distance)
                .write_u8(flags);
        }
        SvcUdpMessage::GroupSound {
            channel_id,
            sender,
            data,
            sequence_number,
        } => {
            w = w
                .write_u8(SvcUdpPacketId::GroupSound as u8)
                .write_uuid(*channel_id)
                .write_uuid(*sender)
                .write_byte_array(data)
                .write_i64(*sequence_number)
                .write_u8(0);
        }
        SvcUdpMessage::LocationSound {
            channel_id,
            sender,
            location,
            data,
            sequence_number,
            distance,
        } => {
            w = w
                .write_u8(SvcUdpPacketId::LocationSound as u8)
                .write_uuid(*channel_id)
                .write_uuid(*sender)
                .write_f64(location.x)
                .write_f64(location.y)
                .write_f64(location.z)
                .write_byte_array(data)
                .write_i64(*sequence_number)
                .write_f32(*distance)
                .write_u8(0);
        }
        SvcUdpMessage::Authenticate {
            player_uuid,
            secret,
        } => {
            w = w.write_u8(SvcUdpPacketId::Authenticate as u8);
            if compatibility_version < 21
                && let (Some(u), Some(s)) = (player_uuid, secret)
            {
                w = w.write_uuid(*u).write_bytes(s);
            }
        }
        SvcUdpMessage::AuthenticateAck { nonce } => {
            w = w.write_u8(SvcUdpPacketId::AuthenticateAck as u8);
            if compatibility_version >= 21
                && let Some(n) = nonce
            {
                w = w.write_bytes(n);
            }
        }
        SvcUdpMessage::Ping { raw_body } => {
            w = w.write_u8(SvcUdpPacketId::Ping as u8).write_bytes(raw_body);
        }
        SvcUdpMessage::KeepAlive => {
            w = w.write_u8(SvcUdpPacketId::KeepAlive as u8);
        }
        SvcUdpMessage::ConnectionCheck { nonce } => {
            w = w.write_u8(SvcUdpPacketId::ConnectionCheck as u8);
            if compatibility_version >= 21
                && let Some(n) = nonce
            {
                w = w.write_bytes(n);
            }
        }
        SvcUdpMessage::ConnectionCheckAck => {
            w = w.write_u8(SvcUdpPacketId::ConnectionCheckAck as u8);
        }
    }
    Ok(w.into_vec())
}

pub fn decode_svc_udp_inner(
    plaintext: &[u8],
    compatibility_version: i32,
) -> Result<SvcUdpMessage, String> {
    let mut r = ByteReader::new(plaintext);
    let packet_id = r.read_u8()?;
    match packet_id {
        0x01 => {
            let data = r.read_byte_array(SVC_MAX_OPUS_PAYLOAD_SIZE)?;
            let sequence_number = r.read_i64()?;
            let whispering = r.read_bool()?;
            Ok(SvcUdpMessage::Mic {
                data,
                sequence_number,
                whispering,
            })
        }
        0x02 => {
            let channel_id = r.read_uuid()?;
            let sender = r.read_uuid()?;
            let data = r.read_byte_array(SVC_MAX_OPUS_PAYLOAD_SIZE)?;
            let sequence_number = r.read_i64()?;
            let distance = r.read_f32()?;
            let flags = r.read_u8()?;
            let whispering = (flags & WHISPER_MASK) != 0;
            if (flags & HAS_CATEGORY_MASK) != 0 {
                let _ = r.read_string(16)?;
            }
            Ok(SvcUdpMessage::PlayerSound {
                channel_id,
                sender,
                data,
                sequence_number,
                distance,
                whispering,
            })
        }
        0x03 => {
            let channel_id = r.read_uuid()?;
            let sender = r.read_uuid()?;
            let data = r.read_byte_array(SVC_MAX_OPUS_PAYLOAD_SIZE)?;
            let sequence_number = r.read_i64()?;
            let flags = r.read_u8()?;
            if (flags & HAS_CATEGORY_MASK) != 0 {
                let _ = r.read_string(16)?;
            }
            Ok(SvcUdpMessage::GroupSound {
                channel_id,
                sender,
                data,
                sequence_number,
            })
        }
        0x04 => {
            let channel_id = r.read_uuid()?;
            let sender = r.read_uuid()?;
            let location = Vec3 {
                x: r.read_f64()?,
                y: r.read_f64()?,
                z: r.read_f64()?,
            };
            let data = r.read_byte_array(SVC_MAX_OPUS_PAYLOAD_SIZE)?;
            let sequence_number = r.read_i64()?;
            let distance = r.read_f32()?;
            let flags = r.read_u8()?;
            if (flags & HAS_CATEGORY_MASK) != 0 {
                let _ = r.read_string(16)?;
            }
            Ok(SvcUdpMessage::LocationSound {
                channel_id,
                sender,
                location,
                data,
                sequence_number,
                distance,
            })
        }
        0x05 => {
            if compatibility_version < 21 && r.remaining() >= 32 {
                let player_uuid = Some(r.read_uuid()?);
                let secret = Some(r.read_fixed::<16>()?);
                Ok(SvcUdpMessage::Authenticate {
                    player_uuid,
                    secret,
                })
            } else {
                Ok(SvcUdpMessage::Authenticate {
                    player_uuid: None,
                    secret: None,
                })
            }
        }
        0x06 => {
            let nonce = if compatibility_version >= 21 && r.remaining() >= SVC_NONCE_SIZE {
                Some(r.read_fixed::<SVC_NONCE_SIZE>()?)
            } else {
                None
            };
            Ok(SvcUdpMessage::AuthenticateAck { nonce })
        }
        0x07 => Ok(SvcUdpMessage::Ping {
            raw_body: r.read_remaining(),
        }),
        0x08 => Ok(SvcUdpMessage::KeepAlive),
        0x09 => {
            let nonce = if compatibility_version >= 21 && r.remaining() >= SVC_NONCE_SIZE {
                Some(r.read_fixed::<SVC_NONCE_SIZE>()?)
            } else {
                None
            };
            Ok(SvcUdpMessage::ConnectionCheck { nonce })
        }
        0x0a => Ok(SvcUdpMessage::ConnectionCheckAck),
        _ => Err(format!("Unknown SVC UDP packet ID: 0x{packet_id:02x}")),
    }
}

pub fn encode_client_udp_datagram(
    header_id_uuid: u128,
    secret: &[u8; 16],
    msg: &SvcUdpMessage,
    compatibility_version: i32,
    cipher_mode: SvcCipherMode,
) -> Result<Vec<u8>, String> {
    let inner = encode_svc_udp_inner(msg, compatibility_version)?;
    let encrypted = encrypt_svc_payload(secret, &inner, cipher_mode)?;
    Ok(ByteWriter::with_capacity(1 + 16 + 5 + encrypted.len())
        .write_u8(SVC_MAGIC_BYTE)
        .write_uuid(header_id_uuid)
        .write_byte_array(&encrypted)
        .into_vec())
}

pub fn decode_server_udp_datagram(
    raw: &[u8],
    secret: &[u8; 16],
    compatibility_version: i32,
    cipher_mode: SvcCipherMode,
) -> Result<Option<SvcUdpMessage>, String> {
    let mut r = ByteReader::new(raw);
    if r.read_u8()? != SVC_MAGIC_BYTE {
        return Ok(None);
    }
    let encrypted = r.read_byte_array(SVC_MAX_VOICE_PACKET_SIZE)?;
    let plaintext = decrypt_svc_payload(secret, &encrypted, cipher_mode)?;
    decode_svc_udp_inner(&plaintext, compatibility_version).map(Some)
}

#[cfg(test)]
pub fn encode_server_udp_datagram(
    secret: &[u8; 16],
    msg: &SvcUdpMessage,
    compatibility_version: i32,
    cipher_mode: SvcCipherMode,
) -> Result<Vec<u8>, String> {
    let inner = encode_svc_udp_inner(msg, compatibility_version)?;
    let encrypted = encrypt_svc_payload(secret, &inner, cipher_mode)?;
    Ok(ByteWriter::with_capacity(1 + 5 + encrypted.len())
        .write_u8(SVC_MAGIC_BYTE)
        .write_byte_array(&encrypted)
        .into_vec())
}

#[cfg(test)]
pub fn decode_client_udp_datagram_header(raw: &[u8]) -> Option<(u128, Vec<u8>)> {
    let mut r = ByteReader::new(raw);
    if r.read_u8().ok()? != SVC_MAGIC_BYTE {
        return None;
    }
    let header_id = r.read_uuid().ok()?;
    let encrypted = r.read_byte_array(SVC_MAX_VOICE_PACKET_SIZE).ok()?;
    Some((header_id, encrypted))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voice_host_and_mc_host_parsing() {
        assert_eq!(
            parse_voice_host("", "play.example.com", 24454),
            ("play.example.com".to_owned(), 24454)
        );
        assert_eq!(
            parse_voice_host("25108", "wood.pikamc.vn", 24454),
            ("wood.pikamc.vn".to_owned(), 25108)
        );
        assert_eq!(
            parse_voice_host("voice.example.com", "play.example.com", 24454),
            ("voice.example.com".to_owned(), 24454)
        );
        assert_eq!(
            parse_voice_host("voice.example.com:24455", "play.example.com", 24454),
            ("voice.example.com".to_owned(), 24455)
        );
        assert_eq!(
            extract_mc_host(Some("wood.pikamc.vn:25106")),
            Some("wood.pikamc.vn".to_owned())
        );
        assert_eq!(
            extract_mc_host(Some("[::1]:25565")),
            Some("::1".to_owned())
        );
        assert_eq!(extract_mc_host(Some("")), None);
    }

    #[test]
    fn secret_packet_round_trips_for_v21_and_v20() {
        let secret = [0xab; 16];
        let conn = 0xaaaa_bbbb_4ccc_8ddd_eeee_eeee_eeee_eeee_u128;
        let player = 0x1111_2222_4333_8444_5555_5555_5555_5555_u128;
        let orig = SvcSecretData {
            secret,
            connection_id: conn,
            server_port: 25108,
            player_uuid: player,
            codec: SvcCodecMode::Audio,
            voice_chat_distance: 48.0,
            keep_alive_ms: 1000,
            groups_enabled: true,
            voice_host: "voice.example.com:24455".to_owned(),
        };

        let raw21 = encode_secret_packet(&orig, 21);
        let dec21 = decode_secret_packet(&raw21, 21).unwrap();
        assert_eq!(dec21, orig);

        let raw20 = encode_secret_packet(&orig, 20);
        let dec20 = decode_secret_packet(&raw20, 20).unwrap();
        assert_eq!(dec20.connection_id, player);
        assert_eq!(dec20.server_port, 25108);
        assert_eq!(dec20.voice_host, "voice.example.com:24455");

        // Strict length/layout checks prevent v20/v21 cross-misinterpretation.
        assert!(decode_secret_packet(&raw20, 21).is_err());
        assert!(decode_secret_packet(&raw21, 20).is_err());
    }

    #[test]
    fn udp_datagram_round_trip_v21_gcm_and_v18_cbc() {
        let secret = [0x33u8; 16];
        let id = 0x0102_0304_0506_4708_890a_0b0c_0d0e_0f10_u128;
        let mic = SvcUdpMessage::Mic {
            data: vec![0xf8, 0xff, 0xfe, 1, 2, 3],
            sequence_number: 7,
            whispering: true,
        };

        let dg21 = encode_client_udp_datagram(id, &secret, &mic, 21, SvcCipherMode::Gcm).unwrap();
        let (hdr_id, enc) = decode_client_udp_datagram_header(&dg21).unwrap();
        assert_eq!(hdr_id, id);
        let plain = decrypt_svc_payload(&secret, &enc, SvcCipherMode::Gcm).unwrap();
        assert_eq!(decode_svc_udp_inner(&plain, 21).unwrap(), mic);

        let dg18 = encode_client_udp_datagram(id, &secret, &mic, 18, SvcCipherMode::Cbc).unwrap();
        let (_, enc18) = decode_client_udp_datagram_header(&dg18).unwrap();
        let plain18 = decrypt_svc_payload(&secret, &enc18, SvcCipherMode::Cbc).unwrap();
        assert_eq!(decode_svc_udp_inner(&plain18, 18).unwrap(), mic);
    }
}
