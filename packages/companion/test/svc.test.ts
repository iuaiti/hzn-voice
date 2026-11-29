import test from 'node:test';
import assert from 'node:assert/strict';
import crypto from 'node:crypto';
import dgram from 'node:dgram';
import {
  decodeClientUdpDatagramHeader,
  decodeSvcUdpInner,
  decryptSvcPayload,
  encodeAddGroupPacket,
  encodePlayerState,
  encodeSecretPacket,
  encodeServerUdpDatagram,
  parseVoiceHost,
  SvcAdapter,
  SvcUdpPacketId,
} from '../src/svc/index.js';
import { ByteReader } from '@hzn-voice/protocol-common';

test('parseVoiceHost handles empty, port-only, hostname, and host:port', () => {
  assert.deepEqual(parseVoiceHost('', 'play.example.com', 24454), {
    host: 'play.example.com',
    port: 24454,
  });
  assert.deepEqual(parseVoiceHost('25000', 'play.example.com', 24454), {
    host: 'play.example.com',
    port: 25000,
  });
  assert.deepEqual(parseVoiceHost('voice.example.com', 'play.example.com', 24454), {
    host: 'voice.example.com',
    port: 24454,
  });
  assert.deepEqual(parseVoiceHost('voice.example.com:24455', 'play.example.com', 24454), {
    host: 'voice.example.com',
    port: 24455,
  });
});

async function runMockSvcServerTest(compatVersion: 21 | 20): Promise<void> {
  const secret = crypto.randomBytes(16);
  const playerUuid = '11111111-2222-4333-8444-555555555555';
  const connectionId = compatVersion >= 21 ? 'aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee' : playerUuid;
  const nonce = compatVersion >= 21 ? crypto.randomBytes(16) : undefined;
  const sentPluginPackets: Array<{ channel: string; data: Buffer }> = [];
  const serverReceivedAudio: Buffer[] = [];

  const udpServer = dgram.createSocket('udp4');
  const clientEndpointRef: { current: { address: string; port: number } | null } = {
    current: null,
  };

  udpServer.on('message', (raw, rinfo) => {
    clientEndpointRef.current = { address: rinfo.address, port: rinfo.port };
    const hdr = decodeClientUdpDatagramHeader(raw);
    assert.ok(hdr);
    assert.equal(hdr.headerIdUuid, connectionId);

    const plaintext = decryptSvcPayload(secret, hdr.encryptedPayload, 'gcm');
    const msg = decodeSvcUdpInner(plaintext, compatVersion);

    if (msg.id === SvcUdpPacketId.Authenticate) {
      if (compatVersion === 20) {
        assert.equal(msg.playerUuid, playerUuid);
        assert.deepEqual(msg.secret, secret);
      }
      udpServer.send(
        encodeServerUdpDatagram(
          secret,
          { id: SvcUdpPacketId.AuthenticateAck, nonce },
          compatVersion,
          'gcm',
        ),
        rinfo.port,
        rinfo.address,
      );
    } else if (msg.id === SvcUdpPacketId.ConnectionCheck) {
      if (compatVersion >= 21) {
        assert.deepEqual(msg.nonce, nonce);
      }
      udpServer.send(
        encodeServerUdpDatagram(
          secret,
          { id: SvcUdpPacketId.ConnectionCheckAck },
          compatVersion,
          'gcm',
        ),
        rinfo.port,
        rinfo.address,
      );
    } else if (msg.id === SvcUdpPacketId.Mic) {
      serverReceivedAudio.push(msg.data);
    }
  });

  await new Promise<void>((resolve) => udpServer.bind(0, '127.0.0.1', resolve));
  const udpPort = udpServer.address().port;

  const adapter = new SvcAdapter({
    mcServerHost: '127.0.0.1',
    preferredCompatVersion: 'auto',
    sendPluginPayload: (channel, data) => {
      sentPluginPackets.push({ channel, data });
    },
  });

  try {
    const regChannels =
      compatVersion >= 21
        ? ['voicechat:secret', 'voicechat:client_state']
        : ['voicechat:secret', 'voicechat:update_state'];
    adapter.onServerRegisteredChannels(regChannels);

    assert.equal(adapter.getCompatibilityVersion(), compatVersion);
    assert.equal(sentPluginPackets.length, 1);
    assert.equal(sentPluginPackets[0]!.channel, 'voicechat:request_secret');
    assert.equal(new ByteReader(sentPluginPackets[0]!.data).readInt32(), compatVersion);

    const connectedPromise = new Promise<void>((resolve) => adapter.once('connected', resolve));

    const secretPayload = encodeSecretPacket(
      {
        secret,
        connectionId,
        serverPort: udpPort,
        playerUuid,
        codec: 0,
        mtuSize: 1024,
        voiceChatDistance: 48,
        keepAlive: 1000,
        groupsEnabled: true,
        voiceHost: '',
        allowRecording: false,
      },
      compatVersion,
    );
    adapter.onServerPluginPayload('voicechat:secret', secretPayload);

    await connectedPromise;
    assert.equal(adapter.isConnected(), true);

    // Check client synced initial state on right channel
    const stateChannel =
      compatVersion >= 21 ? 'voicechat:client_state' : 'voicechat:update_state';
    assert.ok(sentPluginPackets.some((p) => p.channel === stateChannel));

    // Send mic audio frame -> server decrypts and checks payload
    const fakeOpus = Buffer.from([0xf8, 0xff, 0xfe, 0x01, 0x02, 0x03]);
    adapter.sendMicFrame(fakeOpus, true);
    await new Promise((r) => setTimeout(r, 40));
    assert.equal(serverReceivedAudio.length, 1);
    assert.deepEqual(serverReceivedAudio[0], fakeOpus);

    // Receive PlayerSoundPacket & GroupSoundPacket from server
    const receivedFrames: Array<{ kind: string; senderUuid: string; opusData: Buffer }> = [];
    adapter.on('audio', (f) =>
      receivedFrames.push({ kind: f.kind, senderUuid: f.senderUuid, opusData: f.opusData }),
    );
    const otherPlayer = '99999999-8888-4777-8666-555555555555';
    const endpoint = clientEndpointRef.current;
    assert.ok(endpoint);
    udpServer.send(
      encodeServerUdpDatagram(
        secret,
        {
          id: SvcUdpPacketId.PlayerSound,
          channelId: otherPlayer,
          sender: otherPlayer,
          data: Buffer.from([1, 2, 3]),
          sequenceNumber: 1n,
          distance: 48,
          whispering: false,
        },
        compatVersion,
        'gcm',
      ),
      endpoint.port,
      endpoint.address,
    );
    udpServer.send(
      encodeServerUdpDatagram(
        secret,
        {
          id: SvcUdpPacketId.GroupSound,
          channelId: otherPlayer,
          sender: otherPlayer,
          data: Buffer.from([4, 5, 6]),
          sequenceNumber: 2n,
        },
        compatVersion,
        'gcm',
      ),
      endpoint.port,
      endpoint.address,
    );
    await new Promise((r) => setTimeout(r, 40));
    assert.equal(receivedFrames.length, 2);
    assert.equal(receivedFrames[0]!.kind, 'player');
    assert.equal(receivedFrames[1]!.kind, 'group');

    // Receive player state + group add
    const groupId = '77777777-6666-4555-8444-333333333333';
    adapter.onServerPluginPayload(
      'voicechat:add_group',
      encodeAddGroupPacket({
        id: groupId,
        name: 'Squad',
        hasPassword: false,
        persistent: false,
        hidden: false,
        type: 'open',
      }),
    );
    adapter.onServerPluginPayload(
      'voicechat:state',
      encodePlayerState(
        {
          uuid: otherPlayer,
          name: 'Ally',
          muted: false,
          forceMuted: false,
          disabled: false,
          forceDisabled: false,
          disconnected: false,
          groupId,
        },
        compatVersion,
      ).toBuffer(),
    );

    const snap = adapter.getSnapshot();
    assert.equal(snap.groups.length, 1);
    assert.equal(snap.groups[0]!.name, 'Squad');
    assert.equal(snap.groups[0]!.groupType, 'open');
    assert.equal(snap.players.length, 1);
    assert.equal(snap.players[0]!.name, 'Ally');
    assert.equal(snap.players[0]!.groupId, groupId);
  } finally {
    adapter.disconnect();
    await new Promise<void>((resolve) => udpServer.close(() => resolve()));
  }
}

test('SvcAdapter completes full handshake and encrypted UDP audio with SVC v21 server', async () => {
  await runMockSvcServerTest(21);
});

test('SvcAdapter auto-negotiates and completes handshake with legacy SVC v20 server', async () => {
  await runMockSvcServerTest(20);
});

test('SvcAdapter startProactiveHandshake registers channels and falls back 21 -> 20 -> 18 over AES-CBC', async () => {
  const secret = crypto.randomBytes(16);
  const playerUuid = '11111111-2222-4333-8444-555555555555';
  const sentPluginPackets: Array<{ channel: string; data: Buffer }> = [];
  const udpServer = dgram.createSocket('udp4');

  udpServer.on('message', (raw, rinfo) => {
    const hdr = decodeClientUdpDatagramHeader(raw);
    assert.ok(hdr);
    assert.equal(hdr.headerIdUuid, playerUuid);
    const plaintext = decryptSvcPayload(secret, hdr.encryptedPayload, 'cbc');
    const msg = decodeSvcUdpInner(plaintext, 18);
    if (msg.id === SvcUdpPacketId.Authenticate) {
      udpServer.send(
        encodeServerUdpDatagram(secret, { id: SvcUdpPacketId.AuthenticateAck }, 18, 'cbc'),
        rinfo.port,
        rinfo.address,
      );
    } else if (msg.id === SvcUdpPacketId.ConnectionCheck) {
      udpServer.send(
        encodeServerUdpDatagram(secret, { id: SvcUdpPacketId.ConnectionCheckAck }, 18, 'cbc'),
        rinfo.port,
        rinfo.address,
      );
    }
  });

  await new Promise<void>((resolve) => udpServer.bind(0, '127.0.0.1', resolve));
  const udpPort = udpServer.address().port;

  let connectedPromiseResolve: (() => void) | null = null;
  const connectedPromise = new Promise<void>((resolve) => {
    connectedPromiseResolve = resolve;
  });

  const adapter = new SvcAdapter({
    mcServerHost: '127.0.0.1',
    preferredCompatVersion: 'auto',
    sendPluginPayload: (channel, data) => {
      sentPluginPackets.push({ channel, data });
      if (channel === 'voicechat:request_secret') {
        const ver = new ByteReader(data).readInt32();
        if (ver === 18) {
          // Simulate server accepting only compat v18 and responding asynchronously
          queueMicrotask(() => {
            adapter.onServerPluginPayload(
              'voicechat:secret',
              encodeSecretPacket(
                {
                  secret,
                  connectionId: playerUuid,
                  serverPort: udpPort,
                  playerUuid,
                  codec: 0,
                  mtuSize: 1024,
                  voiceChatDistance: 48,
                  keepAlive: 1000,
                  groupsEnabled: true,
                  voiceHost: '',
                  allowRecording: false,
                },
                18,
              ),
            );
          });
        }
      }
    },
  });
  adapter.on('connected', () => connectedPromiseResolve?.());

  try {
    adapter.startProactiveHandshake(10, 20);
    await connectedPromise;

    assert.equal(adapter.isConnected(), true);
    assert.equal(adapter.getCompatibilityVersion(), 18);
    assert.equal(sentPluginPackets[0]!.channel, 'minecraft:register');
    const requestedVersions = sentPluginPackets
      .filter((p) => p.channel === 'voicechat:request_secret')
      .map((p) => new ByteReader(p.data).readInt32());
    assert.deepEqual(requestedVersions, [21, 20, 18]);
  } finally {
    adapter.disconnect();
    await new Promise<void>((resolve) => udpServer.close(() => resolve()));
  }
});

test('SvcAdapter requests fresh secret on UDP keep-alive timeout recovery', async () => {
  const secret = crypto.randomBytes(16);
  const playerUuid = '11111111-2222-4333-8444-555555555555';
  const sentPluginPackets: Array<{ channel: string; data: Buffer }> = [];
  const udpServer = dgram.createSocket('udp4');

  udpServer.on('message', (raw, rinfo) => {
    const hdr = decodeClientUdpDatagramHeader(raw);
    if (!hdr) return;
    const msg = decodeSvcUdpInner(decryptSvcPayload(secret, hdr.encryptedPayload, 'gcm'), 20);
    if (msg.id === SvcUdpPacketId.Authenticate) {
      udpServer.send(
        encodeServerUdpDatagram(secret, { id: SvcUdpPacketId.AuthenticateAck }, 20, 'gcm'),
        rinfo.port,
        rinfo.address,
      );
    } else if (msg.id === SvcUdpPacketId.ConnectionCheck) {
      udpServer.send(
        encodeServerUdpDatagram(secret, { id: SvcUdpPacketId.ConnectionCheckAck }, 20, 'gcm'),
        rinfo.port,
        rinfo.address,
      );
    }
  });

  await new Promise<void>((resolve) => udpServer.bind(0, '127.0.0.1', resolve));
  const udpPort = udpServer.address().port;

  let secretReqCount = 0;
  let resolveSecondRequest: (() => void) | null = null;
  const secondRequestPromise = new Promise<void>((resolve) => {
    resolveSecondRequest = resolve;
  });

  const adapter = new SvcAdapter({
    mcServerHost: '127.0.0.1',
    preferredCompatVersion: 20,
    reconnectDelayMs: 50,
    sendPluginPayload: (channel, data) => {
      sentPluginPackets.push({ channel, data });
      if (channel === 'voicechat:request_secret') {
        secretReqCount++;
        if (secretReqCount >= 2) {
          resolveSecondRequest?.();
        }
      }
    },
  });

  const disconnectedReasons: Array<string | undefined> = [];
  adapter.on('disconnected', (reason) => disconnectedReasons.push(reason));

  try {
    adapter.onServerRegisteredChannels(['voicechat:secret', 'voicechat:update_state']);
    const connectedPromise = new Promise<void>((resolve) => adapter.once('connected', resolve));
    adapter.onServerPluginPayload(
      'voicechat:secret',
      encodeSecretPacket(
        {
          secret,
          connectionId: playerUuid,
          serverPort: udpPort,
          playerUuid,
          codec: 0,
          mtuSize: 1024,
          voiceChatDistance: 48,
          keepAlive: 250,
          groupsEnabled: true,
          voiceHost: '',
          allowRecording: false,
        },
        20,
      ),
    );
    await connectedPromise;

    await secondRequestPromise;
    assert.ok(disconnectedReasons.includes('timeout'));
    assert.ok(
      sentPluginPackets.filter((p) => p.channel === 'voicechat:request_secret').length >= 2,
    );
  } finally {
    adapter.disconnect();
    await new Promise<void>((resolve) => udpServer.close(() => resolve()));
  }
});
