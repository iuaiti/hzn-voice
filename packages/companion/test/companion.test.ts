import test from 'node:test';
import assert from 'node:assert/strict';
import crypto from 'node:crypto';
import dgram from 'node:dgram';
import fs from 'node:fs';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { ByteReader, ByteWriter, IPC_VERSION } from '@hzn-voice/protocol-common';
import { CompanionRuntime } from '../src/companionRuntime.js';
import { FRAME_SAMPLES, type HeadlessLoopbackBackend, SAMPLE_RATE } from '../src/audio/index.js';
import {
  encodeMcPacket,
  encodeRegisterChannels,
  HZN_IPC_CHANNEL,
  MC_PROTOCOL_26_3,
  McPacketFramer,
  PROTOCOL_777_IDS,
} from '../src/proxy/index.js';
import {
  decodeClientUdpDatagramHeader,
  decodeSvcUdpInner,
  decryptSvcPayload,
  encodeSecretPacket,
  encodeServerUdpDatagram,
  SvcUdpPacketId,
} from '../src/svc/index.js';

function sineFrame(freq = 440): Int16Array {
  const pcm = new Int16Array(FRAME_SAMPLES);
  for (let i = 0; i < FRAME_SAMPLES; i++) {
    pcm[i] = Math.round(12000 * Math.sin((2 * Math.PI * freq * i) / SAMPLE_RATE));
  }
  return pcm;
}

test('CompanionRuntime integrates MC Proxy + SVC v21 + AudioEngine + In-band IPC end-to-end', async () => {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'hzn-companion-e2e-'));
  const secret = crypto.randomBytes(16);
  const playerUuid = '44444444-4444-4444-8444-444444444444';
  const connectionId = '55555555-5555-4555-8555-555555555555';
  const nonce = crypto.randomBytes(16);
  const receivedMicPackets: Buffer[] = [];

  const udpSvc = dgram.createSocket('udp4');
  udpSvc.on('message', (raw, rinfo) => {
    const hdr = decodeClientUdpDatagramHeader(raw);
    if (!hdr) return;
    const msg = decodeSvcUdpInner(decryptSvcPayload(secret, hdr.encryptedPayload, 'gcm'), 21);
    if (msg.id === SvcUdpPacketId.Authenticate) {
      udpSvc.send(
        encodeServerUdpDatagram(secret, { id: SvcUdpPacketId.AuthenticateAck, nonce }, 21, 'gcm'),
        rinfo.port,
        rinfo.address,
      );
    } else if (msg.id === SvcUdpPacketId.ConnectionCheck) {
      udpSvc.send(
        encodeServerUdpDatagram(secret, { id: SvcUdpPacketId.ConnectionCheckAck }, 21, 'gcm'),
        rinfo.port,
        rinfo.address,
      );
    } else if (msg.id === SvcUdpPacketId.Mic && msg.data.length > 0) {
      receivedMicPackets.push(msg.data);
    }
  });
  await new Promise<void>((r) => udpSvc.bind(0, '127.0.0.1', r));
  const udpPort = udpSvc.address().port;

  const mockMc = net.createServer((sock) => {
    const framer = new McPacketFramer();
    let phase: 'hs' | 'login' | 'cfg' | 'play' = 'hs';
    sock.on('data', (chunk) => {
      framer.append(chunk);
      let frame;
      while ((frame = framer.nextFrame()) !== null) {
        if (phase === 'hs') {
          phase = 'login';
        } else if (phase === 'login') {
          if (frame.packetId === PROTOCOL_777_IDS.login.c2s.hello) {
            sock.write(
              encodeMcPacket(
                PROTOCOL_777_IDS.login.s2c.loginFinished,
                new ByteWriter().writeUuid(playerUuid).writeString('PlayerA').writeVarInt(0).toBuffer(),
              ),
            );
          } else if (frame.packetId === PROTOCOL_777_IDS.login.c2s.loginAcknowledged) {
            phase = 'cfg';
            sock.write(
              encodeMcPacket(PROTOCOL_777_IDS.configuration.s2c.finishConfiguration, Buffer.alloc(0)),
            );
          }
        } else if (phase === 'cfg') {
          if (frame.packetId === PROTOCOL_777_IDS.configuration.c2s.finishConfiguration) {
            phase = 'play';
            sock.write(
              encodeMcPacket(
                PROTOCOL_777_IDS.play.s2c.customPayload,
                new ByteWriter()
                  .writeString('minecraft:register')
                  .writeBytes(encodeRegisterChannels(['voicechat:secret', 'voicechat:client_state']))
                  .toBuffer(),
              ),
            );
          }
        } else if (phase === 'play' && frame.packetId === PROTOCOL_777_IDS.play.c2s.customPayload) {
          const r = new ByteReader(frame.body);
          const ch = r.readString();
          if (ch === 'voicechat:request_secret') {
            sock.write(
              encodeMcPacket(
                PROTOCOL_777_IDS.play.s2c.customPayload,
                new ByteWriter()
                  .writeString('voicechat:secret')
                  .writeBytes(
                    encodeSecretPacket(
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
                      21,
                    ),
                  )
                  .toBuffer(),
              ),
            );
          }
        }
      }
    });
  });
  await new Promise<void>((r) => mockMc.listen(0, '127.0.0.1', r));
  const mcPort = (mockMc.address() as net.AddressInfo).port;

  const runtime = new CompanionRuntime({
    protocol: 'auto',
    listenHost: '127.0.0.1',
    listenPort: 0,
    targetHost: '127.0.0.1',
    targetPort: mcPort,
    horizonDir: tmpDir,
    audioMode: 'headless',
    activationMode: 'ptt',
    pttToggle: false,
    vadThresholdDb: -45,
    micGain: 1,
    svcCompatVersion: 'auto',
  });

  const { proxyPort } = await runtime.start();
  assert.ok(proxyPort);

  const client = net.createConnection({ host: '127.0.0.1', port: proxyPort });
  const cFramer = new McPacketFramer();
  const statusMessages: Array<{ connected: boolean; protocol: string; activationMode?: string }> = [];
  client.on('data', (chunk) => {
    cFramer.append(chunk);
    let f;
    while ((f = cFramer.nextFrame()) !== null) {
      if (f.packetId === PROTOCOL_777_IDS.play.s2c.customPayload) {
        const r = new ByteReader(f.body);
        if (r.readString() === HZN_IPC_CHANNEL) {
          const parsed = JSON.parse(r.readRemaining().toString('utf8'));
          if (parsed.type === 'status') {
            statusMessages.push(parsed);
          }
        }
      }
    }
  });

  try {
    await new Promise<void>((r) => client.once('connect', r));
    client.write(
      encodeMcPacket(
        0,
        new ByteWriter()
          .writeVarInt(MC_PROTOCOL_26_3)
          .writeString('127.0.0.1')
          .writeUInt16(proxyPort)
          .writeVarInt(2)
          .toBuffer(),
      ),
    );
    client.write(
      encodeMcPacket(
        PROTOCOL_777_IDS.login.c2s.hello,
        new ByteWriter().writeString('PlayerA').toBuffer(),
      ),
    );
    await new Promise((r) => setTimeout(r, 40));
    client.write(encodeMcPacket(PROTOCOL_777_IDS.login.c2s.loginAcknowledged, Buffer.alloc(0)));
    await new Promise((r) => setTimeout(r, 40));
    client.write(
      encodeMcPacket(PROTOCOL_777_IDS.configuration.c2s.finishConfiguration, Buffer.alloc(0)),
    );

    // Wait for SVC UDP handshake through proxy
    await new Promise((r) => setTimeout(r, 200));

    // Send PTT control via in-band hzn_voice:ipc custom_payload
    const ctrlJson = JSON.stringify({
      type: 'control',
      v: IPC_VERSION,
      seq: 1,
      pttActive: true,
      whispering: false,
      muted: false,
      deafened: false,
      disabled: false,
      micTest: false,
    });
    client.write(
      encodeMcPacket(
        PROTOCOL_777_IDS.play.c2s.customPayload,
        new ByteWriter().writeString(HZN_IPC_CHANNEL).writeBytes(Buffer.from(ctrlJson)).toBuffer(),
      ),
    );
    await new Promise((r) => setTimeout(r, 40));

    // Inject microphone PCM -> encrypted Opus MicPacket arrives at mock SVC UDP server!
    (runtime.backend as HeadlessLoopbackBackend).injectCaptureFrame(sineFrame(440));
    await new Promise((r) => setTimeout(r, 60));

    assert.ok(receivedMicPackets.length >= 1, 'Expected encrypted SVC MicPacket on UDP server');
    assert.ok(
      statusMessages.some((s) => s.connected && s.protocol === 'svc'),
      'Expected in-band status reporting SVC connected',
    );

    // Switch dynamically to VAD via Control message and verify transmission without PTT held
    const countBeforeVad = receivedMicPackets.length;
    const vadCtrlJson = JSON.stringify({
      type: 'control',
      v: IPC_VERSION,
      seq: 2,
      pttActive: false,
      whispering: false,
      muted: false,
      deafened: false,
      disabled: false,
      micTest: false,
      activationMode: 'vad',
    });
    client.write(
      encodeMcPacket(
        PROTOCOL_777_IDS.play.c2s.customPayload,
        new ByteWriter().writeString(HZN_IPC_CHANNEL).writeBytes(Buffer.from(vadCtrlJson)).toBuffer(),
      ),
    );
    await new Promise((r) => setTimeout(r, 80));
    (runtime.backend as HeadlessLoopbackBackend).injectCaptureFrame(sineFrame(520));
    await new Promise((r) => setTimeout(r, 80));

    assert.ok(
      receivedMicPackets.length > countBeforeVad,
      'Expected VAD mode switched via IPC Control to transmit without PTT held',
    );
    assert.ok(
      statusMessages.some(
        (s) => s.connected && s.protocol === 'svc' && s.activationMode === 'vad',
      ),
      'Expected status snapshot to report activationMode=vad',
    );
  } finally {
    client.destroy();
    await runtime.stop();
    await new Promise<void>((r) => mockMc.close(() => r()));
    await new Promise<void>((r) => udpSvc.close(() => r()));
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
});
