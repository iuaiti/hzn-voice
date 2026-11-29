import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { IPC_VERSION, type ModToCompanionMessage } from '@hzn-voice/protocol-common';
import { FileIpcBridge, IpcManager, resolveSettingsOutboxPath } from '../src/ipc/index.js';

test('FileIpcBridge exchanges mod_to_companion and companion_to_mod snapshots atomically', () => {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'hzn-voice-ipc-'));
  try {
    const received: ModToCompanionMessage[] = [];
    const bridge = new FileIpcBridge(tmpDir, (msgs) => received.push(...msgs));
    const ipcDir = bridge.getIpcDirectory();
    fs.mkdirSync(ipcDir, { recursive: true });

    // Simulate HMod writing atomic outbox file
    const outboxPath = path.join(ipcDir, 'mod_to_companion.json');
    fs.writeFileSync(
      outboxPath,
      JSON.stringify({
        v: IPC_VERSION,
        updatedAtMs: Date.now(),
        messages: [
          {
            type: 'hello',
            v: IPC_VERSION,
            seq: 1,
            modVersion: '0.1.5',
            transport: 'files',
          },
          {
            type: 'svc_server_payload',
            v: IPC_VERSION,
            seq: 2,
            channel: 'voicechat:secret',
            dataBase64: Buffer.from([1, 2, 3]).toString('base64'),
          },
        ],
      }),
      'utf8',
    );

    bridge.pollOnce();
    assert.equal(received.length, 2);
    assert.equal(received[0]!.type, 'hello');
    assert.equal(received[1]!.type, 'svc_server_payload');

    // Polling again with unchanged seq produces zero duplicate events
    bridge.pollOnce();
    assert.equal(received.length, 2);

    // Companion writes status + outgoing relay payload to inbox
    bridge.queueOutgoingPayload('voicechat:request_secret', Buffer.from([0, 0, 0, 21]));
    const wroteInitial = bridge.writeInboxSnapshot({
      type: 'status',
      v: IPC_VERSION,
      seq: 1,
      connected: true,
      protocol: 'svc',
      svcCompatVersion: 21,
      muted: false,
      deafened: false,
      disabled: false,
      transmitting: false,
      whispering: false,
      micLevelDb: -127,
      talkingUuids: [],
      players: [],
      groups: [],
    });
    assert.equal(wroteInitial, true);

    const inboxRaw = fs.readFileSync(path.join(ipcDir, 'companion_to_mod.json'), 'utf8');
    const inbox = JSON.parse(inboxRaw);
    assert.equal(inbox.status.connected, true);
    assert.equal(inbox.lastAckSeq, 2);
    assert.equal(inbox.outgoingPayloads.length, 1);
    assert.equal(inbox.outgoingPayloads[0].channel, 'voicechat:request_secret');

    // Back-to-back unchanged snapshot skips redundant disk write
    const wroteUnchanged = bridge.writeInboxSnapshot({
      type: 'status',
      v: IPC_VERSION,
      seq: 2,
      connected: true,
      protocol: 'svc',
      svcCompatVersion: 21,
      muted: false,
      deafened: false,
      disabled: false,
      transmitting: false,
      whispering: false,
      micLevelDb: -127,
      talkingUuids: [],
      players: [],
      groups: [],
    });
    assert.equal(wroteUnchanged, false);
    const inboxRaw2 = fs.readFileSync(path.join(ipcDir, 'companion_to_mod.json'), 'utf8');
    const inbox2 = JSON.parse(inboxRaw2);
    assert.equal(inbox2.outgoingPayloads.length, 1);
    assert.equal(inbox2.outgoingPayloads[0].seq, inbox.outgoingPayloads[0].seq);

    // Discrete state change (muted=true) or new outgoing payload immediately writes
    const wroteMuted = bridge.writeInboxSnapshot({
      type: 'status',
      v: IPC_VERSION,
      seq: 3,
      connected: true,
      protocol: 'svc',
      svcCompatVersion: 21,
      muted: true,
      deafened: false,
      disabled: false,
      transmitting: false,
      whispering: false,
      micLevelDb: -127,
      talkingUuids: [],
      players: [],
      groups: [],
    });
    assert.equal(wroteMuted, true);
    bridge.queueOutgoingPayload('voicechat:client_state', Buffer.from([1, 0]));
    const wroteQueued = bridge.writeInboxSnapshot({
      type: 'status',
      v: IPC_VERSION,
      seq: 4,
      connected: true,
      protocol: 'svc',
      svcCompatVersion: 21,
      muted: true,
      deafened: false,
      disabled: false,
      transmitting: false,
      whispering: false,
      micLevelDb: -127,
      talkingUuids: [],
      players: [],
      groups: [],
    });
    assert.equal(wroteQueued, true);

    // Simulate restarted HMod writing seq=1 with a newer updatedAtMs -> Companion resets lastSeenSeq
    fs.writeFileSync(
      outboxPath,
      JSON.stringify({
        v: IPC_VERSION,
        updatedAtMs: Date.now() + 5000,
        messages: [
          {
            type: 'hello',
            v: IPC_VERSION,
            seq: 1,
            modVersion: '0.1.5',
            transport: 'files',
          },
        ],
      }),
      'utf8',
    );
    bridge.pollOnce();
    assert.equal(received.length, 3);
    assert.equal(received[2]!.seq, 1);

    const mgr = new IpcManager(null, tmpDir);
    assert.equal(mgr.isProxyInBandActive(), false);
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
});

test('FileIpcBridge reads zero-fsync settings outbox, prefers newer source, and ignores scalars', () => {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'hzn-voice-settings-ipc-'));
  try {
    const received: ModToCompanionMessage[] = [];
    const bridge = new FileIpcBridge(tmpDir, (msgs) => received.push(...msgs));
    const settingsOutbox = resolveSettingsOutboxPath(tmpDir);
    assert.equal(bridge.getOutboxPath(), settingsOutbox);

    fs.mkdirSync(path.dirname(settingsOutbox), { recursive: true });
    fs.mkdirSync(bridge.getIpcDirectory(), { recursive: true });

    // Scalar value written if user toggles the choice in Options -> Mods must be safely ignored
    fs.writeFileSync(settingsOutbox, '0', 'utf8');
    const legacyOutbox = path.join(bridge.getIpcDirectory(), 'mod_to_companion.json');
    fs.writeFileSync(
      legacyOutbox,
      JSON.stringify({
        v: IPC_VERSION,
        updatedAtMs: 100,
        messages: [
          {
            type: 'hello',
            v: IPC_VERSION,
            seq: 10,
            modVersion: '0.1.3',
            transport: 'files',
          },
        ],
      }),
      'utf8',
    );
    const tOld = new Date(Date.now() - 5000);
    fs.utimesSync(legacyOutbox, tOld, tOld);

    bridge.pollOnce();
    assert.equal(received.length, 1);
    assert.equal(received[0]!.seq, 10);

    // Writing a valid JSON outbox to the zero-fsync setting file switches source and resets seq
    fs.writeFileSync(
      settingsOutbox,
      JSON.stringify({
        v: IPC_VERSION,
        updatedAtMs: 200,
        messages: [
          {
            type: 'hello',
            v: IPC_VERSION,
            seq: 1,
            modVersion: '0.1.5',
            transport: 'files',
          },
          {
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
          },
        ],
      }),
      'utf8',
    );
    const tNew = new Date(Date.now() + 5000);
    fs.utimesSync(settingsOutbox, tNew, tNew);

    bridge.pollOnce();
    assert.equal(received.length, 3);
    assert.equal(received[1]!.seq, 1);
    assert.equal(received[2]!.type, 'control');

    // Writing snapshot after processing seq=2 reports lastAckSeq=2
    const wroteAfterSwitch = bridge.writeInboxSnapshot({
      type: 'status',
      v: IPC_VERSION,
      seq: 1,
      connected: true,
      protocol: 'svc',
      svcCompatVersion: 20,
      muted: false,
      deafened: false,
      disabled: false,
      transmitting: false,
      whispering: false,
      micLevelDb: -40,
      talkingUuids: [],
      players: [],
      groups: [],
    });
    assert.equal(wroteAfterSwitch, true);
    const settingsInbox = JSON.parse(
      fs.readFileSync(path.join(bridge.getIpcDirectory(), 'companion_to_mod.json'), 'utf8'),
    );
    assert.equal(settingsInbox.lastAckSeq, 2);
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
});
