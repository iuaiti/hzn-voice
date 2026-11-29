import test from 'node:test';
import assert from 'node:assert/strict';
import net from 'node:net';
import { ByteReader, ByteWriter } from '@hzn-voice/protocol-common';
import {
  encodeMcPacket,
  encodeRegisterChannels,
  HZN_IPC_CHANNEL,
  MC_PROTOCOL_26_3,
  McPacketFramer,
  McProxy,
  PROTOCOL_777_IDS,
} from '../src/proxy/index.js';

function makeHandshakeBody(nextState: number): Buffer {
  return new ByteWriter()
    .writeVarInt(MC_PROTOCOL_26_3)
    .writeString('proxy-client.local')
    .writeUInt16(25566)
    .writeVarInt(nextState)
    .toBuffer();
}

function makeCustomPayloadBody(channel: string, data: Buffer): Buffer {
  return new ByteWriter().writeString(channel).writeBytes(data).toBuffer();
}

async function readPackets(
  socket: net.Socket,
  framer: McPacketFramer,
  count: number,
): Promise<Array<{ packetId: number; body: Buffer }>> {
  const out: Array<{ packetId: number; body: Buffer }> = [];
  return await new Promise((resolve, reject) => {
    const onData = (chunk: Buffer) => {
      try {
        framer.append(chunk);
        let f;
        while ((f = framer.nextFrame()) !== null) {
          out.push({ packetId: f.packetId, body: f.body });
        }
        if (out.length >= count) {
          socket.off('data', onData);
          socket.off('error', onErr);
          resolve(out);
        }
      } catch (err) {
        socket.off('data', onData);
        socket.off('error', onErr);
        reject(err);
      }
    };
    const onErr = (err: Error) => {
      socket.off('data', onData);
      reject(err);
    };
    socket.on('data', onData);
    socket.on('error', onErr);
  });
}

test('McProxy forwards MC 26.3 compressed packets and intercepts hzn_voice:ipc + voicechat:*', async () => {
  const serverReceivedPayloads: Array<{ packetId: number; body: Buffer }> = [];
  const serverRegisterChannels: string[] = [];
  let receivedHandshake: { serverAddress: string; serverPort: number } | null = null;

  const mockMcServer = net.createServer((sock) => {
    const framer = new McPacketFramer();
    let phase: 'handshaking' | 'login' | 'config' | 'play' = 'handshaking';

    sock.on('data', (chunk) => {
      framer.append(chunk);
      let frame;
      while ((frame = framer.nextFrame()) !== null) {
        if (phase === 'handshaking') {
          const r = new ByteReader(frame.body);
          r.readVarInt();
          receivedHandshake = {
            serverAddress: r.readString(255),
            serverPort: r.readUInt16(),
          };
          phase = 'login';
        } else if (phase === 'login') {
          if (frame.packetId === PROTOCOL_777_IDS.login.c2s.hello) {
            const threshold = 64;
            const compressPkt = encodeMcPacket(
              PROTOCOL_777_IDS.login.s2c.compression,
              new ByteWriter().writeVarInt(threshold).toBuffer(),
              -1,
            );
            framer.setCompressionThreshold(threshold);
            const loginFinishedBody = new ByteWriter()
              .writeUuid('00000000-0000-0000-0000-000000000042')
              .writeString('HorizonTester')
              .writeVarInt(0)
              .toBuffer();
            const finishedPkt = encodeMcPacket(
              PROTOCOL_777_IDS.login.s2c.loginFinished,
              loginFinishedBody,
              threshold,
            );
            // Coalesce both frames in one TCP write to test framing boundary!
            sock.write(Buffer.concat([compressPkt, finishedPkt]));
          } else if (frame.packetId === PROTOCOL_777_IDS.login.c2s.loginAcknowledged) {
            phase = 'config';
            sock.write(
              encodeMcPacket(
                PROTOCOL_777_IDS.configuration.s2c.finishConfiguration,
                Buffer.alloc(0),
                64,
              ),
            );
          }
        } else if (phase === 'config') {
          if (frame.packetId === PROTOCOL_777_IDS.configuration.c2s.finishConfiguration) {
            phase = 'play';
            // Send minecraft:register with SVC v21 channels and a large uncompressed/compressed play packet.
            sock.write(
              encodeMcPacket(
                PROTOCOL_777_IDS.play.s2c.customPayload,
                makeCustomPayloadBody(
                  'minecraft:register',
                  encodeRegisterChannels(['voicechat:secret', 'voicechat:client_state']),
                ),
                64,
              ),
            );
          }
        } else if (phase === 'play') {
          serverReceivedPayloads.push({ packetId: frame.packetId, body: frame.body });
          if (frame.packetId === PROTOCOL_777_IDS.play.c2s.customPayload) {
            const r = new ByteReader(frame.body);
            serverRegisterChannels.push(r.readString());
          }
          // Echo back an arbitrary non-custom play packet (e.g. packetId 0x55) to verify passthrough.
          if (frame.packetId === 0x33) {
            sock.write(encodeMcPacket(0x55, frame.body, 64));
          }
        }
      }
    });
  });

  await new Promise<void>((resolve) => mockMcServer.listen(0, '127.0.0.1', resolve));
  const serverPort = (mockMcServer.address() as net.AddressInfo).port;

  const proxy = new McProxy({
    listenHost: '127.0.0.1',
    listenPort: 0,
    targetHost: '127.0.0.1',
    targetPort: serverPort,
  });
  const { port: proxyPort } = await proxy.start();

  const proxyEvents: {
    registered: string[][];
    ipc: Buffer[];
    svc: Array<{ channel: string; data: Buffer }>;
  } = { registered: [], ipc: [], svc: [] };

  proxy.on('registerChannels', (_side, channels) => proxyEvents.registered.push(channels));
  proxy.on('ipcPayload', (data) => proxyEvents.ipc.push(data));
  proxy.on('svcPayload', (_side, channel, data) => proxyEvents.svc.push({ channel, data }));

  const client = net.createConnection({ host: '127.0.0.1', port: proxyPort });
  const cFramer = new McPacketFramer();

  try {
    await new Promise<void>((resolve) => client.once('connect', resolve));
    client.write(encodeMcPacket(0, makeHandshakeBody(2), -1));
    client.write(
      encodeMcPacket(
        PROTOCOL_777_IDS.login.c2s.hello,
        new ByteWriter().writeString('HorizonTester').toBuffer(),
        -1,
      ),
    );

    const loginFrames = await readPackets(client, cFramer, 2);
    assert.equal(loginFrames[0]!.packetId, PROTOCOL_777_IDS.login.s2c.compression);
    const threshold = new ByteReader(loginFrames[0]!.body).readVarInt();
    assert.equal(threshold, 64);
    cFramer.setCompressionThreshold(threshold);

    // Wait for config finish
    client.write(encodeMcPacket(PROTOCOL_777_IDS.login.c2s.loginAcknowledged, Buffer.alloc(0), 64));
    const cfgFrames = await readPackets(client, cFramer, 1);
    assert.equal(cfgFrames[0]!.packetId, PROTOCOL_777_IDS.configuration.s2c.finishConfiguration);

    client.write(
      encodeMcPacket(PROTOCOL_777_IDS.configuration.c2s.finishConfiguration, Buffer.alloc(0), 64),
    );

    // Receive minecraft:register from server
    const playInit = await readPackets(client, cFramer, 1);
    assert.equal(playInit[0]!.packetId, PROTOCOL_777_IDS.play.s2c.customPayload);
    assert.deepEqual(proxyEvents.registered[0], ['voicechat:secret', 'voicechat:client_state']);

    // 1. Send hzn_voice:ipc (MUST be intercepted and NOT forwarded to server!)
    const ipcMsg = Buffer.from('{"type":"hello"}', 'utf8');
    client.write(
      encodeMcPacket(
        PROTOCOL_777_IDS.play.c2s.customPayload,
        makeCustomPayloadBody(HZN_IPC_CHANNEL, ipcMsg),
        64,
      ),
    );

    // 2. Send a regular gameplay packet (0x33) > threshold to force zlib compression
    const gamePayload = Buffer.alloc(120, 0xab);
    client.write(encodeMcPacket(0x33, gamePayload, 64));

    const echoed = await readPackets(client, cFramer, 1);
    assert.equal(echoed[0]!.packetId, 0x55);
    assert.deepEqual(echoed[0]!.body, gamePayload);

    // Verify server NEVER received hzn_voice:ipc, while forwarding gameplay packet 0x33
    assert.deepEqual(receivedHandshake, { serverAddress: '127.0.0.1', serverPort });
    assert.equal(serverRegisterChannels.includes(HZN_IPC_CHANNEL), false);
    assert.ok(serverReceivedPayloads.some((p) => p.packetId === 0x33));
    assert.equal(proxyEvents.ipc.length, 1);
    assert.deepEqual(proxyEvents.ipc[0], ipcMsg);

    // 3. Inject clientbound hzn_voice:ipc from Companion -> Client
    const replyBytes = Buffer.from('{"type":"status"}', 'utf8');
    assert.equal(proxy.sendClientboundCustomPayload(HZN_IPC_CHANNEL, replyBytes), true);
    const ipcFromProxy = await readPackets(client, cFramer, 1);
    assert.equal(ipcFromProxy[0]!.packetId, PROTOCOL_777_IDS.play.s2c.customPayload);
    const reader = new ByteReader(ipcFromProxy[0]!.body);
    assert.equal(reader.readString(), HZN_IPC_CHANNEL);
    assert.deepEqual(reader.readRemaining(), replyBytes);

    // 4. Inject serverbound voicechat:request_secret from Companion -> Server
    const reqSecret = new ByteWriter().writeInt32(21).toBuffer();
    assert.equal(proxy.sendServerboundCustomPayload('voicechat:request_secret', reqSecret), true);
    await new Promise((r) => setTimeout(r, 40));
    assert.ok(serverRegisterChannels.includes('voicechat:request_secret'));
  } finally {
    client.destroy();
    await proxy.stop();
    await new Promise<void>((resolve) => mockMcServer.close(() => resolve()));
  }
});

test('McProxy switches immediately to raw TCP passthrough on online-mode login.hello', async () => {
  const serverReceivedRaw: Buffer[] = [];
  const mockOnlineServer = net.createServer((sock) => {
    const framer = new McPacketFramer();
    let rawMode = false;

    sock.on('data', (chunk) => {
      if (rawMode) {
        serverReceivedRaw.push(chunk);
        // Echo encrypted opaque bytes directly back
        sock.write(Buffer.from('OPAQUE_ENCRYPTED_REPLY'));
        return;
      }
      framer.append(chunk);
      let frame;
      while ((frame = framer.nextFrame()) !== null) {
        if (frame.packetId === PROTOCOL_777_IDS.login.c2s.hello) {
          // Send login.hello (encryption request, packetId 1)
          const encReqBody = new ByteWriter()
            .writeString('srv-id')
            .writeByteArray(Buffer.from([1, 2, 3, 4]))
            .writeByteArray(Buffer.from([5, 6, 7, 8]))
            .writeBoolean(true)
            .toBuffer();
          rawMode = true;
          sock.write(encodeMcPacket(PROTOCOL_777_IDS.login.s2c.hello, encReqBody, -1));
        }
      }
    });
  });

  await new Promise<void>((resolve) => mockOnlineServer.listen(0, '127.0.0.1', resolve));
  const serverPort = (mockOnlineServer.address() as net.AddressInfo).port;

  const proxy = new McProxy({
    listenHost: '127.0.0.1',
    listenPort: 0,
    targetHost: '127.0.0.1',
    targetPort: serverPort,
  });
  const { port: proxyPort } = await proxy.start();

  let onlineTriggered = false;
  proxy.on('onlineModePassthrough', () => {
    onlineTriggered = true;
  });

  const client = net.createConnection({ host: '127.0.0.1', port: proxyPort });
  const cFramer = new McPacketFramer();

  try {
    await new Promise<void>((resolve) => client.once('connect', resolve));
    client.write(encodeMcPacket(0, makeHandshakeBody(2), -1));
    client.write(
      encodeMcPacket(
        PROTOCOL_777_IDS.login.c2s.hello,
        new ByteWriter().writeString('OnlineUser').toBuffer(),
        -1,
      ),
    );

    const encReq = await readPackets(client, cFramer, 1);
    assert.equal(encReq[0]!.packetId, PROTOCOL_777_IDS.login.s2c.hello);
    assert.equal(onlineTriggered, true);

    // Send arbitrary non-VarInt encrypted bytes; proxy must forward raw without failing framing.
    const opaqueCipher = Buffer.from([0xfe, 0xff, 0xaa, 0xbb, 0xcc, 0xdd, 0xee]);
    client.write(opaqueCipher);

    const reply = await new Promise<Buffer>((resolve) => {
      client.once('data', resolve);
    });
    assert.equal(reply.toString('utf8'), 'OPAQUE_ENCRYPTED_REPLY');
    assert.deepEqual(Buffer.concat(serverReceivedRaw), opaqueCipher);
  } finally {
    client.destroy();
    await proxy.stop();
    await new Promise<void>((resolve) => mockOnlineServer.close(() => resolve()));
  }
});
