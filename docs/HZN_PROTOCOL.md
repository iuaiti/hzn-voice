# HZN Voice Protocol Specification (`HZN1`)

`HZN1` is Horizon's native voice transport protocol sharing the same 48 kHz Opus Audio Engine as the SVC adapter while providing version negotiation, X25519 key agreement, HKDF key derivation, authenticated encryption with AAD, and strict anti-replay protection.

## 1. Control & Key-Agreement Handshake (`POST /v1/handshake`)

1. Client generates an ephemeral **X25519** keypair and computes `authProof` (`HMAC-SHA256(sharedSecret, playerUuid + ":" + playerName + ":" + timestampMs)` when a server secret is configured, or sends bearer token).
2. Client sends JSON:
   ```json
   {
     "protocolVersion": 1,
     "playerUuid": "00000000-0000-0000-0000-000000000001",
     "playerName": "PlayerOne",
     "clientPublicKeyB64": "<SPKI DER base64>",
     "timestampMs": 1730000000000,
     "authToken": "<hmac-or-token>"
   }
   ```
3. Server validates protocol version, auth token, generates ephemeral X25519 keypair, random `sessionId (u32)` and `salt (16B)`, derives:
   `sessionKey = HKDF-SHA256(ikm = X25519(serverPriv, clientPub), salt, info = "hzn-voice-v1", len = 32)`
4. Server responds with:
   ```json
   {
     "protocolVersion": 1,
     "sessionId": 123456789,
     "udpPort": 24455,
     "serverPublicKeyB64": "<SPKI DER base64>",
     "saltB64": "<16B base64>",
     "maxVoiceDistance": 48.0,
     "whisperDistance": 16.0,
     "keepAliveMs": 1000,
     "codec": "opus"
   }
   ```

## 2. Encrypted UDP Framing (`HZN1`)

### Outer Header (16 bytes, unencrypted, passed as AES-256-GCM AAD)
| Offset | Size | Type | Description |
| --- | --- | --- | --- |
| `0` | 4 | ASCII | Magic `"HZN1"` (`0x48 0x5A 0x4E 0x31`) |
| `4` | 2 | `u16 BE` | Protocol version (`1`) |
| `6` | 2 | `u16 BE` | Flags (`bit 0 = encrypted = 1`) |
| `8` | 4 | `u32 BE` | `sessionId` |
| `12` | 8 | `u64 BE` | Strictly monotonic packet `counter` (0..2^64-1) |

Total outer header = `20 bytes` (`4 + 2 + 2 + 4 + 8`).

### Nonce & Cipher
- Algorithm: **AES-256-GCM** (32-byte `sessionKey`, 16-byte tag, AAD = exact 20-byte outer header).
- Nonce (12 bytes): `[directionByte (0x01=c2s, 0x02=s2c), 0x00, 0x00, 0x00, counter(8B BE)]`.
- Anti-Replay: Receiver maintains a 64-bit sliding replay bitmap over `highestCounter` per `(sessionId, direction)`. Duplicates or counters older than `highestCounter - 63` are dropped before processing.

## 3. Inner Packet Types (first byte = type)

| Type | Name | Direction | Body |
| --- | --- | --- | --- |
| `0x01` | `AUTH_PING` | c2s | `i64 clientTimeMs` |
| `0x02` | `AUTH_PONG` | s2c | `i64 clientTimeMs`, `i64 serverTimeMs` |
| `0x03` | `KEEPALIVE` | both | empty |
| `0x10` | `VOICE_TX` | c2s | `u32 seq`, `u8 flags (bit0=whisper)`, `VarInt+opusBytes` (empty = stop) |
| `0x11` | `VOICE_RX` | s2c | `senderUuid(16B)`, `u32 seq`, `u8 kind (0=prox,1=group,2=loc)`, `u8 flags`, `f32 maxDist`, `VarInt+opusBytes` |
| `0x20` | `POSITION_UPDATE` | c2s | `f64 x, y, z`, `Utf8 dimension` |
| `0x21` | `STATE_SYNC` | c2s / s2c | `u8 flags (bit0=muted, bit1=disabled)` (s2c adds `u16 count` of peer states) |
| `0x22` | `GROUP_CMD` | c2s | `u8 op (0=create, 1=join, 2=leave)`, `Utf8 jsonPayload` |
| `0x23` | `GROUP_EVENT` | s2c | `Utf8 jsonPayload` (active groups + current group membership) |
