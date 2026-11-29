import fs from 'node:fs';
import path from 'node:path';
import { pathToFileURL } from 'node:url';
import { CompanionRuntime, type CompanionConfig } from './companionRuntime.js';
import { resolveDefaultHorizonDirs } from './ipc/index.js';

export * from './proxy/index.js';
export * from './svc/index.js';
export * from './audio/index.js';
export * from './ipc/index.js';
export * from './hzn/index.js';
export * from './companionRuntime.js';

const VERSION = '0.1.5';

function parseArg(name: string): string | undefined {
  const prefix = `--${name}=`;
  const hit = process.argv.find((a) => a.startsWith(prefix));
  return hit ? hit.slice(prefix.length) : undefined;
}

function hasFlag(name: string): boolean {
  return process.argv.includes(`--${name}`);
}

function parseHostPort(spec: string, defaultPort: number): { host: string; port: number } {
  const idx = spec.lastIndexOf(':');
  if (idx <= 0) {
    return { host: spec, port: defaultPort };
  }
  const host = spec.slice(0, idx);
  const port = Number.parseInt(spec.slice(idx + 1), 10);
  return { host, port: Number.isFinite(port) && port > 0 ? port : defaultPort };
}

function printHelp(): void {
  console.log(`hzn-voice Companion v${VERSION}

Usage:
  hzn-voice --target=<host:port> [options]

Options:
  --protocol=auto|svc|hzn       Voice protocol adapter (default: auto)
  --listen=<host:port>          Local proxy bind address (default: 127.0.0.1:25566)
  --target=<host:port>          Upstream Minecraft server address (default: 127.0.0.1:25565)
  --svc-version=auto|21|20|18   Simple Voice Chat compatibility version (default: auto)
  --hzn-server=<url>            HZN Voice Server HTTP endpoint (for --protocol=hzn)
  --hzn-secret=<secret>         Shared HMAC secret for HZN handshake
  --hzn-token=<token>           Bearer token for HZN handshake
  --horizon-dir=<path>          Horizon game directory for file IPC fallback
  --audio=auto|native|headless  Audio backend mode (default: auto)
  --input-device=<name>         Microphone device name
  --output-device=<name>        Speaker device name
  --activation=vad|ptt          Mic activation mode (default: vad)
  --ptt-toggle                  Use toggle mode for Push-to-Talk
  --vad-threshold=<dBFS>        VAD activation threshold (default: -45)
  --version                     Print version and exit
  --help                        Print help and exit`);
}

const entryUrl = process.argv[1] ? pathToFileURL(path.resolve(process.argv[1])).href : '';
const isEntrypoint =
  import.meta.url === entryUrl ||
  process.argv[1]?.endsWith('companion.mjs') ||
  process.argv[1]?.endsWith('hzn-voice');

if (isEntrypoint) {
  if (hasFlag('version')) {
    console.log(`hzn-voice ${VERSION}`);
    process.exit(0);
  }
  if (hasFlag('help') || hasFlag('h')) {
    printHelp();
    process.exit(0);
  }

  const listen = parseHostPort(parseArg('listen') ?? '127.0.0.1:25566', 25566);
  const targetSpec = parseArg('target');
  const target = targetSpec ? parseHostPort(targetSpec, 25565) : { host: '127.0.0.1', port: 25565 };

  const protoRaw = parseArg('protocol') ?? 'auto';
  const protocol: CompanionConfig['protocol'] =
    protoRaw === 'svc' || protoRaw === 'hzn' ? protoRaw : 'auto';

  const svcVerRaw = parseArg('svc-version') ?? 'auto';
  const svcCompatVersion: CompanionConfig['svcCompatVersion'] =
    svcVerRaw === '21' ? 21 : svcVerRaw === '20' ? 20 : svcVerRaw === '18' ? 18 : 'auto';

  const audioRaw = parseArg('audio') ?? 'auto';
  const audioMode: CompanionConfig['audioMode'] =
    audioRaw === 'native' || audioRaw === 'headless' ? audioRaw : 'auto';

  const activationMode: CompanionConfig['activationMode'] =
    parseArg('activation') === 'ptt' ? 'ptt' : 'vad';

  const explicitHorizonDir = parseArg('horizon-dir');
  if (explicitHorizonDir && !fs.existsSync(path.join(explicitHorizonDir, 'horizon-mods'))) {
    const detected = resolveDefaultHorizonDirs().find((d) =>
      fs.existsSync(path.join(d, 'horizon-mods')),
    );
    if (detected && path.resolve(detected) !== path.resolve(explicitHorizonDir)) {
      console.warn(
        `[hzn-voice] WARN: --horizon-dir="${explicitHorizonDir}" does not contain horizon-mods/; detected Horizon at "${detected}". Consider omitting --horizon-dir or using --horizon-dir="${detected}".`,
      );
    }
  }

  const runtime = new CompanionRuntime({
    protocol,
    listenHost: listen.host,
    listenPort: listen.port,
    targetHost: target.host,
    targetPort: target.port,
    hznServerUrl: parseArg('hzn-server'),
    hznSharedSecret: parseArg('hzn-secret') ?? process.env['HZN_VOICE_SECRET'],
    hznToken: parseArg('hzn-token'),
    horizonDir: explicitHorizonDir,
    audioMode,
    inputDevice: parseArg('input-device'),
    outputDevice: parseArg('output-device'),
    activationMode,
    pttToggle: hasFlag('ptt-toggle'),
    vadThresholdDb: Number.parseFloat(parseArg('vad-threshold') ?? '-45'),
    micGain: Number.parseFloat(parseArg('mic-gain') ?? '1.0'),
    svcCompatVersion,
    playerUuid: parseArg('player-uuid'),
    playerName: parseArg('player-name'),
    onLog: (line) => console.log(`[hzn-voice] ${line}`),
  });

  runtime
    .start()
    .then(({ proxyPort }) => {
      console.log(
        `[hzn-voice] Companion v${VERSION} ready (audio=${runtime.backend.kind}, protocol=${protocol}, activation=${activationMode}, ipcDir=${runtime.ipc.getFileIpcDir()}, outbox=${runtime.ipc.getFileOutboxPath()})`,
      );
      if (proxyPort !== undefined) {
        console.log(
          `[hzn-voice] Minecraft proxy listening on ${listen.host}:${proxyPort} -> ${target.host}:${target.port}`,
        );
      }
    })
    .catch((err) => {
      console.error('[hzn-voice] Fatal startup error:', err);
      process.exit(1);
    });

  const shutdown = () => {
    void runtime.stop().then(() => process.exit(0));
  };
  process.on('SIGINT', shutdown);
  process.on('SIGTERM', shutdown);
}
