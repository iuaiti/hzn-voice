# `hzn-voice` Architecture

`hzn-voice` implements a Companion-based dual-protocol voice chat architecture for **Horizon Rust** (Minecraft Java Edition `26.3`, protocol `777`).

```text
+----------------------------------+        IPC (2 transports)         +-------------------------------------+
| Horizon Rust Client (MC 26.3)    |<--------------------------------->| Node.js Companion (bundled runtime) |
|                                  |  1) In-band: hzn_voice:ipc (Proxy)|                                     |
|  +----------------------------+  |  2) Fallback: data_files() atomic |  - Transparent MC 26.3 Proxy        |
|  | hzn_voice.hmod (WASM)      |  |     JSON (for online-mode)        |  - SVC Adapter (compat v21/v20/v18) |
|  | - Voice HUD & Status       |  +-----------------------------------+  - HZN Adapter (HZN1 X25519/AES256) |
|  | - PTT / Whisper / Mute     |                                      |  - Shared Audio Engine (48kHz Opus) |
|  | - Nametag Speaker Icons    |                                      |  - Spatial 3D Mixer & Jitter Buffer |
|  | - Voice Menu (V)           |                                      |  - hzn-audio-io (Rust cpal stdio)   |
|  | - Spatial & Payload Relay  |                                      +------------------+------------------+
|  +----------------------------+                                                         |
+----------------+-----------------+                                                      |
                 | TCP (127.0.0.1:25566 via Proxy OR direct for online-mode)              | UDP (SVC:24454 / HZN)
                 v                                                                        v
+------------------------------------------------------------------------------------------------------------+
| Minecraft Server (Vanilla / Paper / Fabric + SVC plugin OR Horizon Server)  <-->  Voice Server (SVC / HZN) |
+------------------------------------------------------------------------------------------------------------+
```

## Key Design Decisions

1. **WASM Sandbox Safety & Separation of Responsibilities**
   - Horizon HMod WASM cannot spawn OS processes, open raw sockets, or access audio hardware.
   - All networking, proxy framing, Opus encoding/decoding, cryptographic operations, and audio I/O reside in the **Node.js Companion** (packaged together with the official Node.js runtime and `hzn-audio-io`).
   - Horizon HMod (`mod-wasm`) focuses purely on in-game HUD, nametag icons, keybinds (PTT, Whisper, Mute, Deafen, Menu), camera/player spatial reads, and IPC.

2. **Minecraft 26.3 (Protocol `777`) & Zero Re-Login (`online-mode` support)**
   - Upstream `minecraft-protocol` (`1.68.0`) currently stops at MC `26.1`. Therefore `hzn-voice` implements a **Transparent Pass-Through Framing Proxy** tailored for MC `26.3` (protocol `777`) that inspects only `login.*`, `configuration.custom_payload`, and `play.custom_payload` while forwarding all other game packets unmodified.
   - **No second Minecraft login:**
     - On **offline-mode / LAN servers**, Horizon connects to `127.0.0.1:25566`. The Companion Proxy intercepts `voicechat:*` and `hzn_voice:ipc` directly in-band (never leaking `hzn_voice:ipc` to the upstream server).
     - On **`online-mode=true` servers**, Minecraft encrypts the TCP stream with `AES/CFB8` tied to Mojang session verification. When the proxy observes `login.hello` (Encryption Request), it immediately transitions to raw zero-copy TCP passthrough so Horizon authenticates natively with Mojang. Simultaneously, `hzn_voice.hmod` (inside Horizon, post-decryption) relays `voicechat:*` plugin payloads over the `data_files()` atomic JSON bridge (`horizon-mod-data/hzn_voice/ipc/`) to/from the Companion.

3. **Shared Audio Engine Across Protocols**
   - Both `SvcAdapter` and `HznAdapter` implement the same `VoiceAdapter` contract and feed the shared `AudioEngine`:
     - Capture (`hzn-audio-io` Rust `cpal` helper or headless test backend) -> `48 kHz` mono `Int16Array` (960 samples / 20 ms)
     - Gain + Push-to-Talk (hold/toggle) or Voice Activity Detection (dBFS + holdover) + Mute/Deafen
     - Opus encode/decode (`opusscript` WebAssembly `libopus`)
     - Per-channel Jitter Buffer (reordering + Opus PLC)
     - 3D Proximity Attenuation & Constant-Power Stereo Panning Mixer -> Stereo `48 kHz` playback.
