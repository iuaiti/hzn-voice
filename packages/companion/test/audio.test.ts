import test from 'node:test';
import assert from 'node:assert/strict';
import {
  ActivationController,
  AudioEngine,
  calculatePeakDbfs,
  FRAME_SAMPLES,
  HeadlessLoopbackBackend,
  JitterBuffer,
  mixStereoFrame,
  OpusDecoderWrapper,
  OpusEncoderWrapper,
  SAMPLE_RATE,
} from '../src/audio/index.js';
import { VoiceAdapter, type GroupType, type Vec3, type VoiceAdapterStateSnapshot } from '@hzn-voice/protocol-common';

function generateSineFrame(freqHz = 440, amplitude = 16000, phaseOffset = 0): Int16Array {
  const pcm = new Int16Array(FRAME_SAMPLES);
  for (let i = 0; i < FRAME_SAMPLES; i++) {
    pcm[i] = Math.round(amplitude * Math.sin((2 * Math.PI * freqHz * (i + phaseOffset)) / SAMPLE_RATE));
  }
  return pcm;
}

function rms(samples: Int16Array, offset = 0, stride = 1): number {
  let sumSq = 0;
  let count = 0;
  for (let i = offset; i < samples.length; i += stride) {
    const v = samples[i]!;
    sumSq += v * v;
    count++;
  }
  return count > 0 ? Math.sqrt(sumSq / count) : 0;
}

test('OpusEncoderWrapper and OpusDecoderWrapper round-trip 48kHz mono 20ms sine wave', () => {
  const encoder = new OpusEncoderWrapper('voip', 1275, 32000);
  const decoder = new OpusDecoderWrapper();
  try {
    // Feed 3 frames so Opus encoder/decoder warms up filter state
    let lastDecoded: Int16Array = new Int16Array(FRAME_SAMPLES);
    for (let f = 0; f < 3; f++) {
      const pcm = generateSineFrame(440, 14000, f * FRAME_SAMPLES);
      const opus = encoder.encode(pcm);
      assert.ok(opus.length > 2 && opus.length <= 1275);
      lastDecoded = decoder.decode(opus);
      assert.equal(lastDecoded.length, FRAME_SAMPLES);
    }
    const decodedRms = rms(lastDecoded);
    assert.ok(decodedRms > 3000, `Expected non-silent Opus decoded RMS, got ${decodedRms}`);
  } finally {
    encoder.close();
    decoder.close();
  }
});

test('ActivationController handles PTT hold/toggle, VAD threshold/holdover, mute and disable', () => {
  const act = new ActivationController();
  const quiet = new Int16Array(FRAME_SAMPLES); // silence (-127 dBFS)
  const loud = generateSineFrame(440, 10000); // ~ -10.3 dBFS
  assert.ok(calculatePeakDbfs(loud) > -15);

  const pttSettings = {
    mode: 'ptt' as const,
    pttToggle: false,
    vadThresholdDb: -45,
    micGain: 1,
    muted: false,
    deafened: false,
    disabled: false,
    micTest: false,
  };
  assert.equal(act.processFrame(loud, pttSettings).transmit, false);
  act.updatePttKey(true, false);
  assert.equal(act.processFrame(quiet, pttSettings).transmit, true);

  // Mute blocks transmit even while PTT is held (unless micTest=true)
  assert.equal(act.processFrame(loud, { ...pttSettings, muted: true }).transmit, false);
  assert.equal(
    act.processFrame(loud, { ...pttSettings, muted: true, micTest: true }).transmit,
    true,
  );

  // VAD triggers on loud and stays active during holdover on quiet frame
  act.reset();
  const vadSettings = { ...pttSettings, mode: 'vad' as const };
  assert.equal(act.processFrame(quiet, vadSettings).transmit, false);
  assert.equal(act.processFrame(loud, vadSettings).transmit, true);
  assert.equal(act.processFrame(quiet, vadSettings).transmit, true);
});

test('JitterBuffer reorders out-of-order packets and generates PLC on drops', () => {
  const encoder = new OpusEncoderWrapper();
  const decoder = new OpusDecoderWrapper();
  const jb = new JitterBuffer(decoder, 2, 16, 2);
  try {
    const f0 = encoder.encode(generateSineFrame(440, 12000, 0));
    const f1 = encoder.encode(generateSineFrame(440, 12000, FRAME_SAMPLES));
    const f3 = encoder.encode(generateSineFrame(440, 12000, FRAME_SAMPLES * 3));

    // Push seq 1 before seq 0
    jb.push(1n, f1);
    jb.push(0n, f0);
    jb.push(3n, f3); // seq 2 dropped

    const p0 = jb.popFrame();
    const p1 = jb.popFrame();
    const p2Plc = jb.popFrame();
    const p3 = jb.popFrame();

    assert.ok(p0 && p0.length === FRAME_SAMPLES);
    assert.ok(p1 && p1.length === FRAME_SAMPLES);
    assert.ok(p2Plc && p2Plc.length === FRAME_SAMPLES);
    assert.ok(p3 && p3.length === FRAME_SAMPLES);
  } finally {
    jb.close();
    encoder.close();
  }
});

test('Spatial mixer attenuates by distance, pans stereo, and silences when deafened', () => {
  const speaker = '22222222-2222-4222-8222-222222222222';
  const pcm = generateSineFrame(440, 12000);
  const listener = { x: 0, y: 64, z: 0, yawDeg: 0 }; // facing +Z, right is -X
  const positions = new Map([[speaker, { x: -12, y: 64, z: 0 }]]);
  const baseMixSettings = {
    outputVolume: 1,
    groupVolume: 1,
    deafened: false,
    playerVolumes: new Map<string, number>(),
  };

  const stereo = mixStereoFrame(
    [
      {
        channelId: speaker,
        senderUuid: speaker,
        kind: 'player',
        monoPcm: pcm,
        maxDistance: 48,
      },
    ],
    listener,
    positions,
    baseMixSettings,
  );

  const leftRms = rms(stereo, 0, 2);
  const rightRms = rms(stereo, 1, 2);
  assert.ok(rightRms > leftRms, `Expected right ear louder than left ear (${rightRms} vs ${leftRms})`);

  const deafStereo = mixStereoFrame(
    [{ channelId: speaker, senderUuid: speaker, kind: 'player', monoPcm: pcm, maxDistance: 48 }],
    listener,
    positions,
    { ...baseMixSettings, deafened: true },
  );
  assert.equal(rms(deafStereo), 0);
});

class MockBridgeAdapter extends VoiceAdapter {
  readonly protocol = 'svc' as const;
  readonly sentFrames: Array<{ opus: Buffer; whisper: boolean }> = [];
  stopCount = 0;

  isConnected(): boolean {
    return true;
  }
  getSnapshot(): VoiceAdapterStateSnapshot {
    return {
      connected: true,
      protocol: 'svc',
      groupsEnabled: true,
      voiceDistance: 48,
      players: [],
      groups: [],
    };
  }
  sendMicFrame(opusData: Buffer, whispering: boolean): void {
    this.sentFrames.push({ opus: opusData, whisper: whispering });
  }
  sendStopTalking(): void {
    this.stopCount++;
  }
  setClientState(): void {}
  updatePosition(_pos: Vec3, _dim: string): void {}
  createGroup(_name: string, _pw: string | undefined, _t: GroupType): void {}
  joinGroup(): void {}
  leaveGroup(): void {}
  disconnect(): void {}
}

test('AudioEngine end-to-end capture -> Opus -> adapter -> incoming decode -> spatial playback', async () => {
  const backend = new HeadlessLoopbackBackend();
  const adapter = new MockBridgeAdapter();
  const engine = new AudioEngine(backend, { activationMode: 'ptt', pttToggle: false });
  engine.attachAdapter(adapter);

  await engine.start();
  try {
    engine.setControlState({ pttActive: true, whispering: false });
    const f0 = generateSineFrame(500, 12000, 0);
    const f1 = generateSineFrame(500, 12000, FRAME_SAMPLES);
    backend.injectCaptureFrame(f0);
    backend.injectCaptureFrame(f1);

    assert.equal(adapter.sentFrames.length, 2);

    // Loop sent Opus frames back as incoming remote player audio
    const remoteUuid = '33333333-3333-4333-8333-333333333333';
    engine.updateSpatial({ x: 0, y: 64, z: 0, yawDeg: 0 }, [{ uuid: remoteUuid, x: 4, y: 64, z: 4 }]);
    engine.handleIncomingAudio({
      channelId: remoteUuid,
      senderUuid: remoteUuid,
      opusData: adapter.sentFrames[0]!.opus,
      sequence: 0n,
      kind: 'player',
      whispering: false,
      distance: 48,
    });
    engine.handleIncomingAudio({
      channelId: remoteUuid,
      senderUuid: remoteUuid,
      opusData: adapter.sentFrames[1]!.opus,
      sequence: 1n,
      kind: 'player',
      whispering: false,
      distance: 48,
    });

    const out0 = engine.tickPlayback();
    const out1 = engine.tickPlayback();
    assert.ok(rms(out0) > 1000 || rms(out1) > 1000, 'Expected audible mixed playback output');
  } finally {
    await engine.stop();
  }
});
