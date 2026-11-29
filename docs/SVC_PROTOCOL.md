# Simple Voice Chat (SVC) Clean-Room Protocol Specification

This document describes the wire format implemented cleanly in `packages/companion/src/svc/` for interoperability with vanilla Simple Voice Chat servers (**compatibility version 21** (`2.7.x`), **20** (`2.6.x`), and **18** (`2.5.x`)).

## 1. Compatibility Version Negotiation (`minecraft:register`)
- Server announces supported plugin channels via `minecraft:register` (NUL-separated channel names).
- Detection rules:
  - Presence of `voicechat:client_state` -> **Compat v21** (`2.7.x`).
  - Presence of `voicechat:update_state` (without `client_state`) -> **Compat v20** (`2.6.x`).
- Client responds by sending `voicechat:request_secret` (`i32 BE compatibilityVersion`).

## 2. Plugin Channels (Minecraft Play Phase, `VarInt` length + UTF-8 strings, Big-Endian)

- `voicechat:secret` (s2c):
  - `secret`: 16 raw bytes (AES key)
  - `connectionId`: 16 bytes UUID (**v21 only**; v20 uses `playerUUID` in UDP header)
  - `serverPort`: `i32`
  - `playerUUID`: 16 bytes UUID
  - `codec`: `u8` (`0 = VOIP`, `1 = AUDIO`, `2 = RESTRICTED_LOWDELAY`)
  - `mtuSize`: `i32` (clamped `512..2048`)
  - `voiceChatDistance`: `f64`
  - `keepAlive`: `i32` (ms, typically `1000`)
  - `groupsEnabled`: `bool`
  - `voiceHost`: UTF-8 string (`""`, `"port"`, `"host"`, or `"host:port"`)
  - `allowRecording`: `bool`
- `voicechat:client_state` (c2s, v21): `muted: bool`, `disabled: bool`
- `voicechat:update_state` (c2s, v20): `disabled: bool`
- `voicechat:state` (s2c) / `voicechat:states` (`i32 count` + entries):
  - v21 `PlayerState`: `flags: u8` (`bit0=muted`, `bit1=forceMuted`, `bit2=disabled`, `bit3=forceDisabled`, `bit4=disconnected`, `bit5=hasGroup`), `uuid: UUID`, `name: string(<=256)`, `[group: UUID]`
  - v20 `PlayerState`: `disabled: bool`, `disconnected: bool`, `uuid: UUID`, `name: string`, `hasGroup: bool`, `[group: UUID]`
- `voicechat:remove_state` (s2c): `uuid: UUID`
- `voicechat:add_group` (s2c): `id: UUID`, `name: string(<=24)`, `hasPassword: bool`, `persistent: bool`, `hidden: bool`, `type: i16 (0=normal, 1=open, 2=isolated)`
- `voicechat:remove_group` (s2c): `groupId: UUID`
- `voicechat:create_group` (c2s): `name: string(<=24)`, `hasPassword: bool`, `[password: string(<=256)]`, `type: i16`
- `voicechat:set_group` (c2s): `groupId: UUID`, `hasPassword: bool`, `[password: string(<=256)]`
- `voicechat:leave_group` (c2s): empty
- `voicechat:joined_group` (s2c): `hasGroup: bool`, `[groupId: UUID]`, `wrongPassword: bool`

## 3. UDP Framing & Encryption

- **Client -> Server:** `0xFF` | `connectionId_or_playerUUID (16B)` | `VarInt(payloadLen)` | `encryptedPayload`
- **Server -> Client:** `0xFF` | `VarInt(payloadLen)` | `encryptedPayload`
- **Cipher (v20 & v21):** `AES-128-GCM` (`secret` 16B key), payload = `12B random IV || ciphertext || 16B authTag`, no AAD.
- **Cipher (v18 fallback):** `AES-128-CBC` PKCS#7, payload = `16B random IV || ciphertext`.

## 4. UDP Plaintext Messages (first byte = packet ID)

| ID | Name | Direction | Payload |
| --- | --- | --- | --- |
| `0x01` | MicPacket | c2s | `VarInt+opusBytes` (empty = stop talking), `i64 seq`, `bool whispering` |
| `0x02` | PlayerSoundPacket | s2c | `channelId(16B)`, `sender(16B)`, `VarInt+opus`, `i64 seq`, `f32 dist`, `u8 flags` (`bit0=whisper`, `bit1=hasCat`), `[category]` |
| `0x03` | GroupSoundPacket | s2c | `channelId(16B)`, `sender(16B)`, `VarInt+opus`, `i64 seq`, `u8 flags`, `[category]` |
| `0x04` | LocationSoundPacket | s2c | `channelId(16B)`, `sender(16B)`, `f64 x,y,z`, `VarInt+opus`, `i64 seq`, `f32 dist`, `u8 flags`, `[category]` |
| `0x05` | AuthenticatePacket | c2s | v21: empty; v20: `playerUUID(16B) + secret(16B)` |
| `0x06` | AuthenticateAckPacket | s2c | v21: `nonce(16B)`; v20: empty |
| `0x07` | PingPacket | both | `playerUUID(16B)`, `i64 timestamp`, `i32 payload` (or opaque echo) |
| `0x08` | KeepAlivePacket | both | empty (client echoes back and refreshes timeout `keepAlive * 10 ms`) |
| `0x09` | ConnectionCheckPacket | c2s | v21: `nonce(16B)`; v20: empty |
| `0x0A` | ConnectionCheckAckPacket | s2c | empty |
