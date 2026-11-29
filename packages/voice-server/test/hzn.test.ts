import test from 'node:test';
import assert from 'node:assert/strict';
import { HznAdapter, ReplayWindow } from '@hzn-voice/companion/hzn';
import { HznVoiceServer } from '../src/server.js';

test('ReplayWindow rejects duplicates and stale counters beyond 64-frame window', () => {
  const rw = new ReplayWindow();
  assert.equal(rw.accept(0n), true);
  assert.equal(rw.accept(0n), false);
  assert.equal(rw.accept(10n), true);
  assert.equal(rw.accept(5n), true);
  assert.equal(rw.accept(5n), false);
  assert.equal(rw.accept(100n), true);
  assert.equal(rw.accept(10n), false);
});

test('HznVoiceServer + two HznAdapters enforce auth, proximity range, whisper range, and group routing', async () => {
  const srv = new HznVoiceServer({
    host: '127.0.0.1',
    sharedSecret: 'horizon-test-secret',
    maxVoiceDistance: 48,
    whisperDistance: 12,
    keepAliveMs: 200,
  });
  const info = await srv.start();
  const baseUrl = `http://${info.host}:${info.httpPort}`;

  const alice = new HznAdapter({
    serverUrl: baseUrl,
    playerUuid: '11111111-1111-4111-8111-111111111111',
    playerName: 'Alice',
    sharedSecret: 'horizon-test-secret',
  });
  const bob = new HznAdapter({
    serverUrl: baseUrl,
    playerUuid: '22222222-2222-4222-8222-222222222222',
    playerName: 'Bob',
    sharedSecret: 'horizon-test-secret',
  });

  try {
    await Promise.all([alice.connect(), bob.connect()]);
    await Promise.all([
      alice.isConnected() ? Promise.resolve() : new Promise<void>((r) => alice.once('connected', r)),
      bob.isConnected() ? Promise.resolve() : new Promise<void>((r) => bob.once('connected', r)),
    ]);

    const bobHeard: Array<{ kind: string; opus: Buffer }> = [];
    bob.on('audio', (f) => bobHeard.push({ kind: f.kind, opus: f.opusData }));

    // 1. Place Alice & Bob 20 blocks apart: normal talk heard, whisper (<=12) NOT heard
    alice.updatePosition({ x: 0, y: 64, z: 0 }, 'minecraft:overworld');
    bob.updatePosition({ x: 20, y: 64, z: 0 }, 'minecraft:overworld');
    await new Promise((r) => setTimeout(r, 30));

    alice.sendMicFrame(Buffer.from([0xaa, 0xbb]), false);
    alice.sendMicFrame(Buffer.from([0xcc, 0xdd]), true);
    await new Promise((r) => setTimeout(r, 40));

    assert.equal(bobHeard.length, 1);
    assert.equal(bobHeard[0]!.kind, 'player');
    assert.deepEqual(bobHeard[0]!.opus, Buffer.from([0xaa, 0xbb]));

    // 2. Move Bob 100 blocks away -> proximity dropped; join same group -> heard at any distance!
    bob.updatePosition({ x: 100, y: 64, z: 0 }, 'minecraft:overworld');
    await new Promise((r) => setTimeout(r, 30));
    alice.sendMicFrame(Buffer.from([0x11]), false);
    await new Promise((r) => setTimeout(r, 40));
    assert.equal(bobHeard.length, 1);

    alice.createGroup('Raiders', undefined, 'normal');
    await new Promise((r) => setTimeout(r, 40));
    const gid = alice.getSnapshot().myGroupId;
    assert.ok(gid);
    bob.joinGroup(gid);
    await new Promise((r) => setTimeout(r, 40));

    alice.sendMicFrame(Buffer.from([0x22, 0x33]), false);
    await new Promise((r) => setTimeout(r, 40));
    assert.equal(bobHeard.length, 2);
    assert.equal(bobHeard[1]!.kind, 'group');
    assert.deepEqual(bobHeard[1]!.opus, Buffer.from([0x22, 0x33]));
  } finally {
    alice.disconnect();
    bob.disconnect();
    await srv.stop();
  }
});
