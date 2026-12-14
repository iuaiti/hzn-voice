# Horizon Host Capability RFC: Companion Lifecycle & Mod IPC

**Status:** Draft Request for Horizon Rust Host (`horizon-mod-package` / `horizon-mod-wasm` / `horizon-mod-vocab`)  
**Target SDK baseline inspected:** `horizon-rust/horizon` commit `f1bb66f353cf67f2aa4665293fc75c8d91186fc7` (`api = "0.2"`)

## Summary

`hzn_voice.hmod` runs inside Horizon's sandboxed `wasm32-unknown-unknown` guest runtime (`horizon-mod-wasm`). By design, WASM mods cannot spawn external processes, bind UDP/TCP sockets, or access OS audio capture/playback APIs.

Currently (`f1bb66f`), `horizon-mod-package/src/manifest.rs` defines only:

```rust
pub enum Capability {
    Registries,
}
```

And `horizon-mod-vocab` exposes no Companion process supervisor or local socket/pipe IPC host call for WASM guests (`Host::instance_dir()` is explicitly marked `Not on wasm`).

## Workarounds Used Today (Zero Fake APIs)
While Horizon Host lacks native Companion/IPC support, `hzn-voice` operates using two 100%-supported Horizon `0.2` mechanisms:
1. **In-Band Custom Payload IPC (`hzn_voice:ipc`):** When the player joins via the bundled Minecraft proxy (`127.0.0.1:25566`), `hzn_voice.hmod` exchanges IPC frames over `minecraft:custom_payload` (`ClientHost::send_packet` / `Hooks::client_packet`). The proxy intercepts and strips `hzn_voice:ipc` so it never reaches the Minecraft server.
2. **Atomic File Bridge (`Host::data_files()`):** When connecting directly or to `online-mode=true` servers (where proxy TCP cannot decrypt `AES/CFB8` without re-authenticating), `hzn_voice.hmod` exchanges atomic state/control/relay files under `horizon-mod-data/hzn_voice/ipc/`.

## Requested Horizon Host Changes

1. **New Manifest Capability (`capabilities = ["companion_ipc"]`):**
   - Display a clear permission prompt to players in the Mods UI (e.g., *"May launch a declared companion sidecar and exchange local IPC messages"*).
2. **Declarative `[companion]` Manifest Section:**
   ```toml
   [companion]
   id = "hzn-voice-companion"
   min_protocol = 1
   ```
   - Horizon Host resolves, verifies (SHA256 / signed manifest), spawns, and terminates the Companion binary cleanly alongside the client session, passing an authenticated per-session `--ipc-socket` / `--ipc-pipe` path and `--ipc-token`.
   - WASM mods remain strictly unable to spawn arbitrary executables.
3. **Host-Mediated Local IPC API in `horizon-mod-vocab` (`ClientHost` + `Hooks`):**
   - `fn companion_ipc_send(&mut self, channel: &str, data: &[u8]) -> Result<(), IpcError>;` (bounded size & rate limit, e.g. 64 KiB / frame)
   - `fn companion_ipc_received(&self, host: &mut dyn ClientHost, event: &mut CompanionIpcEvent<'_>)`
   - Optional read-only `ClientHost::server_voice_channel_hint()` or automatic forwarding of declared `voicechat:*` plugin messages during `Configuration` as well as `Play` (today `Hooks::client_packet` only captures `Play`-phase packets; `Configuration`-phase `minecraft:register` packets would also benefit from an API hook).
