# Third-Party Notices & Attributions

`hzn-voice` is an independent clean-room implementation for Horizon Rust and is **not affiliated with or endorsed by Simple Voice Chat or Max Henkel**. No Java source code, compiled binaries, or visual assets from Simple Voice Chat are included in this repository.

## Bundled / Referenced Third-Party Components

1. **Node.js Runtime (`v22.23.5`)**
   - License: MIT / OpenJS Foundation (includes V8 BSD-3-Clause, libuv MIT, OpenSSL Apache-2.0, zlib Zlib, etc.)
   - Source: https://nodejs.org/
   - Bundled into portable release archives by GitHub Actions so end-users do not need to install Node.js separately.

2. **opusscript (`0.1.1`) & Xiph.Org libopus**
   - `opusscript` License: MIT (https://github.com/abalabahaha/opusscript)
   - `libopus` License: BSD-3-Clause (https://opus-codec.org/)

3. **cpal (`0.15`)**
   - License: Apache-2.0
   - Source: https://github.com/RustAudio/cpal
   - Used in `packages/audio-io` (`hzn-audio-io`) for cross-platform microphone capture and speaker output.

4. **ws (`8.x`)**
   - License: MIT
   - Source: https://github.com/websockets/ws

5. **esbuild, TypeScript, ESLint, typescript-eslint**
   - Licenses: MIT / Apache-2.0 (build and development tooling only).

6. **Horizon Mod API (`horizon-mod-api`)**
   - Upstream: https://github.com/horizon-rust/horizon (pinned commit `7ec3f5b46c2cd06bff377e8080bffef3e7edff19`)
   - Compiled against upstream SDK during GitHub Actions `build-mod.yml` / `build-native-mod.yml`.

7. **Protocol Research References**
   - Minecraft 26.3 (Protocol 777) packet IDs verified against `horizon-protocol/src/ids.rs`.
   - PrismarineJS `minecraft-protocol` (BSD-3-Clause) consulted for framing & compression reference.
   - Simple Voice Chat wire compatibility (compat versions 20 and 21) implemented clean-room from protocol specification.
