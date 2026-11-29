# hzn-voice

Companion-based dual-protocol proximity voice chat client, Horizon WASM mod (`hzn_voice.hmod`), and reference `HZN1` voice server for **Horizon Rust** (Minecraft Java Edition `26.3`, protocol `777`).

> **Independent Clean-Room Project:** `hzn-voice` is not affiliated with or endorsed by Simple Voice Chat or Max Henkel. It contains no source code or assets from Simple Voice Chat.

---

## Features

- **Bundled Node.js Companion (No Node.js install required):** GitHub Actions packages the official Node.js `v22.23.5` runtime, bundled JS (`esbuild`), `opusscript` WebAssembly `libopus`, and native `hzn-audio-io` (`cpal` WASAPI/PipeWire/ALSA) into portable `.tar.gz` / `.zip` releases.
- **Dual Protocol Support (Shared 48 kHz Opus Audio Engine):**
  - **SVC Adapter (Primary):** Interoperable with vanilla Simple Voice Chat servers (auto-negotiates **compat v21 / `2.7.x`**, **compat v20 / `2.6.x`**, and **compat v18 / `2.5.x`** via `minecraft:register`), AES-128-GCM (v20/v21) & AES-128-CBC (v18), UDP handshake (`0x05 -> 0x06 -> 0x09 -> 0x0A`), keep-alives, proximity/group/location audio, whisper, and group management.
  - **HZN Voice Protocol (`HZN1`):** X25519 ephemeral key agreement + HKDF-SHA256 + AES-256-GCM (header-authenticated AAD + 64-packet sliding anti-replay window) + `hzn-voice-server`.
- **Minecraft 26.3 (Protocol `777`) Proxy & Zero Re-Login:**
  - Transparent pass-through framing proxy (`127.0.0.1:25566`) forwarding gameplay packets unmodified.
  - **Offline / LAN servers:** Intercepts `voicechat:*` and in-band `hzn_voice:ipc` directly (stripping IPC frames before upstream).
  - **`online-mode=true` servers:** Switches automatically to raw TCP passthrough upon observing `login.hello` (Encryption Request) so Horizon authenticates with Mojang natively (no second Minecraft login), while `hzn_voice.hmod` exchanges `voicechat:*` control payloads and 3D spatial updates via zero-`fsync` `Host::set_setting` outbox (`horizon-mods/.horizon-mod-data/hzn_voice/ipc_outbox`) + `data_files()` inbox (`companion_to_mod.json`).
- **Audio Engine:** 48 kHz mono Opus encode/decode, Voice Activity Detection (default `VAD` with `-45 dBFS` threshold + holdover), Push-to-Talk (`Caps Lock` default hold/toggle), in-game `Mode: VAD / PTT` switch (`V` Voice Menu), mic gain, mute, deafen, mic test loopback, per-speaker jitter buffer with concealment, and 3D distance attenuation + constant-power stereo panning.
- **Horizon WASM Mod (`mod-wasm/`):** Keybinds (`V` Menu, `Caps Lock` PTT, `Mouse 5` Whisper, `M` Mute, `N` Deafen), Voice HUD, active group panel (F3-aware), 3D speaker name tag icons, and interactive Voice Menu.

---

## Quick Start (Release Artifacts)

Download from **GitHub Releases** (built completely on GitHub Actions):
1. `hzn_voice.hmod` — place inside your Horizon instance's `horizon-mods/` folder.
2. `hzn-voice-companion-<platform>.tar.gz` or `.zip` — extract anywhere (includes bundled Node.js runtime).

### Running the Companion

**Via local Minecraft proxy (recommended for offline/AuthMe/LAN servers — zero-`fsync` in-band IPC + 10 Hz 3D positional audio):**
```sh
./hzn-voice --target=your.mc.server:25565 --listen=127.0.0.1:25566
```
Then connect Horizon Rust to `127.0.0.1:25566`.

**Online-mode server (or direct connection using Horizon data-file IPC):**
```sh
./hzn-voice --target=play.example.com:25565 --horizon-dir=/path/to/horizon
```

- **Switching Mic Activation (`VAD` vs `PTT`):** Voice Activity Detection (`vad`) is enabled by default so you can speak immediately. Press `V` in-game and click `Mode: VAD` / `Mode: PTT` (or pass `--activation=ptt` on the Companion CLI, default PTT key `Caps Lock`).

**HZN Voice Protocol (`HZN1`) mode + server:**
```sh
# Server
./hzn-voice-server --host=0.0.0.0 --http-port=24455 --udp-port=24455 --secret=my-secret

# Client Companion
./hzn-voice --protocol=hzn --hzn-server=http://voice.example.com:24455 --hzn-secret=my-secret
```

---

## Known Technical Limitations

1. **`minecraft-protocol` & MC 26.3 (`777`):** `minecraft-protocol@1.68.0` supports up to MC `26.1`. Therefore `hzn-voice` implements a dedicated MC `26.3` (protocol `777`) framing & pass-through proxy (`packages/companion/src/proxy/`) verified against `horizon-protocol/src/ids.rs`.
2. **Online-Mode Encryption (`AES/CFB8`):** A TCP proxy cannot decrypt `online-mode=true` traffic without player session tokens (which would force a second login). `hzn-voice` switches to raw passthrough on `login.hello` and routes `voicechat:*` plugin messages through `hzn_voice.hmod` + `data_files()` IPC instead.
3. **Horizon Host Companion/IPC Capability:** Horizon `api = "0.2"` (`f1bb66f`) only exposes `capabilities = ["registries"]` and does not yet allow Horizon Host to spawn companions or provide socket/pipe IPC directly to WASM mods. See [docs/HORIZON_HOST_RFC.md](docs/HORIZON_HOST_RFC.md) for the exact host capability proposal.
4. **Windows ARM64 Smoke Test:** `build-companion.yml` cross-compiles `hzn-audio-io` for `aarch64-pc-windows-msvc` and bundles the official `win-arm64` Node.js runtime; runtime execution tests run on native `linux-x64`, `linux-arm64`, and `windows-x64` runners.

---

## Development & CI/CD

**All production builds, `.hmod` compilation, and releases run on GitHub Actions** (never commit build binaries):
- `.github/workflows/ci.yml` — ESLint, TypeScript typecheck, Node unit/E2E tests, Rust `fmt`/`clippy`/`test`.
- `.github/workflows/build-companion.yml` — Portable Companion archives (`linux-x64`, `linux-arm64`, `windows-x64`, `windows-arm64`) with SHA256-verified Node.js `v22.23.5` runtime.
- `.github/workflows/build-mod.yml` — Builds `hzn_voice.hmod` against pinned `rdbtCVS/horizon` (`f1bb66f353cf67f2aa4665293fc75c8d91186fc7`) and validates via `cargo horizon-mod check --json`.
- `.github/workflows/release.yml` — Triggered on `v*` tags to run CI, build all platforms + `.hmod`, generate `SHA256SUMS.txt`, and publish a GitHub Release.

---

## License

- `hzn-voice` source code: [MIT](LICENSE)
- Third-party attributions: [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)
