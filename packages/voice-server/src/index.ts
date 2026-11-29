import path from 'node:path';
import { pathToFileURL } from 'node:url';
import { HznVoiceServer } from './server.js';

export * from './server.js';

function parseArg(name: string): string | undefined {
  const prefix = `--${name}=`;
  const hit = process.argv.find((a) => a.startsWith(prefix));
  return hit ? hit.slice(prefix.length) : undefined;
}

const entryUrl = process.argv[1] ? pathToFileURL(path.resolve(process.argv[1])).href : '';
if (import.meta.url === entryUrl || process.argv[1]?.endsWith('voice-server.mjs')) {
  const host = parseArg('host') ?? '0.0.0.0';
  const httpPort = Number.parseInt(parseArg('http-port') ?? '24455', 10);
  const udpPort = Number.parseInt(parseArg('udp-port') ?? '24455', 10);
  const sharedSecret = parseArg('secret') ?? process.env['HZN_VOICE_SECRET'];
  const maxVoiceDistance = Number.parseFloat(parseArg('distance') ?? '48');

  const srv = new HznVoiceServer({
    host,
    httpPort,
    udpPort,
    sharedSecret,
    maxVoiceDistance,
  });

  srv.start().then((info) => {
    console.log(
      `[hzn-voice-server] Listening HTTP=${info.host}:${info.httpPort} UDP=${info.host}:${info.udpPort}`,
    );
  });

  const shutdown = () => {
    void srv.stop().then(() => process.exit(0));
  };
  process.on('SIGINT', shutdown);
  process.on('SIGTERM', shutdown);
}
