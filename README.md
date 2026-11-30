# hzn-voice (Full-Native `.hmod` on `main`)

> **Full-Native Horizon Rust Mod (`mod-native/` -> `hzn_voice.hmod`):** Single-file voice chat mod with **zero Node.js Companion**, **zero local proxy**, and **zero File IPC**.
>
> Looking for the legacy WASM + Companion edition? See tag [`v0.1.5`](../../releases/tag/v0.1.5).
>
> **Independent Clean-Room Project:** `hzn-voice` is not affiliated with or endorsed by Simple Voice Chat or Max Henkel. It contains no source code or assets from Simple Voice Chat.

---

## How the Full-Native Mod Works

Everything runs natively inside Horizon Rust as a single source-packaged `.hmod` built by **Horizon Launcher** (or `horizon-launcher native-build`) against pinned Horizon commit `f1bb66f353cf67f2aa4665293fc75c8d91186fc7`:

- **Direct Plugin Channel Handshake (`mod_api::Hooks`):** Handles `minecraft:register` + `voicechat:*` directly inside `client_packet` / `send_packet` without any proxy or file relay, plus clean session reset when switching Velocity/BungeeCord sub-servers (`minecraft:login`).
- **Built-in Encrypted UDP Transport (`aes` + `getrandom`):** Clean-room NIST SP 800-38D AES-128-GCM (SVC compat **v21 / `2.7.x`** & **v20 / `2.6.x`**) and AES-128-CBC + PKCS#7 (SVC compat **v18 / `2.5.x`**), UDP keep-alives, auto reconnect, and `voice_host` IPv4/IPv6 resolution.
- **Pure-Rust 48 kHz Opus Codec (`rusty-opus`):** Shared Horizon-locked `rusty-opus 1.0.2` (zero C build tools required), per-speaker jitter buffer with packet-loss concealment (PLC), Voice Activity Detection (`VAD`), Push-to-Talk (`PTT`), whisper, mic test loopback, and 3D proximity stereo panning.
- **Runtime-Loaded OS Audio I/O (`audio_backend.rs`):**
  - **Linux:** PulseAudio Simple (`libpulse-simple.so.0`, native PipeWire-Pulse & PulseAudio) with automatic ALSA (`libasound.so.2`) fallback.
  - **Windows:** WinMM (`winmm.dll`) multi-buffered 48 kHz capture & playback.
- **In-Game Controls & UI:** `V` Voice Menu (with native backend status, live mic level bar, VAD threshold marker, and group creation/join/leave), `Caps Lock` PTT, `Mouse 5` Whisper, `M` Mute, `N` Deafen, HUD badge + live active speakers list, active group panel, and glowing 3D `TALKING` / `WHISPER` pills above speaking players' heads.

---

## Installing & Testing on Horizon

**All CI checks and `.hmod` packaging run exclusively on GitHub Actions** (`.github/workflows/build-native-mod.yml`).

1. Download `hzn_voice.hmod` (or `hzn_voice-native-0.2.2.hmod`) from [**GitHub Releases**](../../releases/latest) (or the **`hzn-voice-native-hmod`** GitHub Actions workflow artifact on branch `main`).
2. Remove any older WASM `hzn_voice-*.hmod` from your Horizon `horizon-mods/` folder and place the native `hzn_voice.hmod` there.
3. Ensure your Horizon Launcher instance allows native code (`--trust-native-code` / enable native mods in **Settings > Storage**), click **Build** in Horizon Launcher (against commit `f1bb66f`), and launch the game!
   - You do **not** need to run Companion or connect to `127.0.0.1:25566` anymore — connect directly to any Minecraft `26.3` server!

---

## Technical Notes

- **Dependency Safety:** `mod-native/Cargo.lock` pins only crates already in Horizon `f1bb66f`'s lockfile (`rusty-opus 1.0.2`, `aes 0.8.4`, `getrandom 0.3.4`, and `libc 0.2.190` on Linux) with zero native `links` collisions (`registry_inventory.rs` safe).
- **Audio Library Runtime Requirement on Linux:** Uses system `libpulse-simple.so.0` (standard on Ubuntu/PipeWire/PulseAudio desktops) or `libasound.so.2` at runtime without needing `-dev` packages or `alsa-sys`.
- **Single-Commit Native ABI:** As a `[native]` Horizon mod targeting `f1bb66f353cf67f2aa4665293fc75c8d91186fc7`, update `[native] horizon` when migrating to a newer Horizon Nightly build (`v0.1.5` WASM remains on `main`).
- **Upstream Signed SDK Availability:** Horizon Launcher downloads signed prebuilt SDK slices (`sdk-f1bb66f353cf67f2aa4665293fc75c8d91186fc7`) from `horizon-rust/horizon` by default. If that upstream release endpoint is unavailable (HTTP 404), compiling native mods locally requires pointing `HORIZON_SDK_BASE` to a signed SDK mirror/directory or using a developer install with `HORIZON_LAUNCHER_DEVELOPER_SDK` built via `tools/prebuilt_game.py build`.

---

## License

- `hzn-voice` source code: [MIT](LICENSE)
- Third-party attributions: [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)
