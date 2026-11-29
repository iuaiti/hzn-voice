import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import esbuild from 'esbuild';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(__dirname, '..', '..', '..');
const outDir = path.resolve(repoRoot, 'bundle-app');

fs.rmSync(outDir, { recursive: true, force: true });
fs.mkdirSync(outDir, { recursive: true });

await esbuild.build({
  entryPoints: [path.join(repoRoot, 'packages/companion/dist/index.js')],
  bundle: true,
  platform: 'node',
  format: 'esm',
  target: 'node22',
  outfile: path.join(outDir, 'companion.mjs'),
  external: ['opusscript'],
  banner: {
    js: '// hzn-voice companion bundle (MIT)\n',
  },
});

await esbuild.build({
  entryPoints: [path.join(repoRoot, 'packages/voice-server/dist/index.js')],
  bundle: true,
  platform: 'node',
  format: 'esm',
  target: 'node22',
  outfile: path.join(outDir, 'voice-server.mjs'),
  banner: {
    js: '// hzn-voice-server bundle (MIT)\n',
  },
});

// Copy pure-JS + WASM opusscript package alongside the ESM bundles so createRequire resolves it cleanly.
const opusSrc = path.join(repoRoot, 'node_modules', 'opusscript');
const opusDst = path.join(outDir, 'node_modules', 'opusscript');
fs.cpSync(opusSrc, opusDst, { recursive: true });

console.log('Bundled companion.mjs + voice-server.mjs + opusscript into', outDir);
