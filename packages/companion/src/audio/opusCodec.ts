import { createRequire } from 'node:module';
import type { ChannelDecoder } from './jitterBuffer.js';
import { CHANNELS, FRAME_SAMPLES, MAX_OPUS_PAYLOAD_SIZE, SAMPLE_RATE } from './vad.js';

const require = createRequire(import.meta.url);

interface OpusScriptInstance {
  encode(buffer: Buffer, frameSize: number): Buffer;
  decode(buffer: Buffer): Buffer;
  setBitrate(bitrate: number): void;
  encoderCTL(ctl: number, arg: number): void;
  decoderCTL(ctl: number, arg: number): void;
  delete(): void;
}

interface OpusScriptConstructor {
  Application: {
    VOIP: number;
    AUDIO: number;
    RESTRICTED_LOWDELAY: number;
  };
  new (
    samplingRate: 8000 | 12000 | 16000 | 24000 | 48000,
    channels?: number,
    application?: number,
    options?: { wasm?: boolean },
  ): OpusScriptInstance;
}

let cachedOpusScript: OpusScriptConstructor | null = null;
function loadOpusScript(): OpusScriptConstructor {
  if (!cachedOpusScript) {
    cachedOpusScript = require('opusscript') as OpusScriptConstructor;
  }
  return cachedOpusScript;
}

const OPUS_RESET_STATE = 4028;

export type OpusApplicationMode = 'voip' | 'audio' | 'restricted_lowdelay';

export function int16ToLeBuffer(pcm: Int16Array): Buffer {
  const buf = Buffer.allocUnsafe(pcm.length * 2);
  for (let i = 0; i < pcm.length; i++) {
    buf.writeInt16LE(pcm[i]!, i * 2);
  }
  return buf;
}

export function leBufferToInt16(buf: Buffer): Int16Array {
  const count = Math.floor(buf.length / 2);
  const pcm = new Int16Array(count);
  for (let i = 0; i < count; i++) {
    pcm[i] = buf.readInt16LE(i * 2);
  }
  return pcm;
}

export class OpusEncoderWrapper {
  private readonly inner: OpusScriptInstance;
  private closed = false;

  constructor(
    mode: OpusApplicationMode = 'voip',
    private readonly maxPayloadSize = MAX_OPUS_PAYLOAD_SIZE,
    bitrate = 32_000,
  ) {
    const OpusScript = loadOpusScript();
    const app =
      mode === 'audio'
        ? OpusScript.Application.AUDIO
        : mode === 'restricted_lowdelay'
          ? OpusScript.Application.RESTRICTED_LOWDELAY
          : OpusScript.Application.VOIP;
    this.inner = new OpusScript(SAMPLE_RATE, CHANNELS, app, { wasm: true });
    this.inner.setBitrate(bitrate);
  }

  encode(pcm: Int16Array): Buffer {
    if (this.closed) {
      throw new Error('OpusEncoder is closed');
    }
    if (pcm.length !== FRAME_SAMPLES) {
      throw new RangeError(`Expected ${FRAME_SAMPLES} mono samples, got ${pcm.length}`);
    }
    const encoded = this.inner.encode(int16ToLeBuffer(pcm), FRAME_SAMPLES);
    if (encoded.length > this.maxPayloadSize) {
      return Buffer.from(encoded.subarray(0, this.maxPayloadSize));
    }
    return encoded;
  }

  reset(): void {
    if (!this.closed) {
      this.inner.encoderCTL(OPUS_RESET_STATE, 0);
    }
  }

  close(): void {
    if (!this.closed) {
      this.closed = true;
      this.inner.delete();
    }
  }
}

export class OpusDecoderWrapper implements ChannelDecoder {
  private readonly inner: OpusScriptInstance;
  private closed = false;
  private lastPcm: Int16Array | null = null;

  constructor() {
    const OpusScript = loadOpusScript();
    this.inner = new OpusScript(SAMPLE_RATE, CHANNELS, OpusScript.Application.VOIP, { wasm: true });
  }

  decode(opusData: Buffer): Int16Array {
    if (this.closed) {
      throw new Error('OpusDecoder is closed');
    }
    const raw = this.inner.decode(opusData);
    const pcm = leBufferToInt16(raw);
    this.lastPcm = pcm;
    return pcm;
  }

  decodePlc(frameSamples = FRAME_SAMPLES): Int16Array {
    if (!this.lastPcm || this.lastPcm.length !== frameSamples) {
      return new Int16Array(frameSamples);
    }
    const faded = new Int16Array(frameSamples);
    for (let i = 0; i < frameSamples; i++) {
      faded[i] = Math.round(this.lastPcm[i]! * 0.5);
    }
    this.lastPcm = faded;
    return faded;
  }

  reset(): void {
    this.lastPcm = null;
    if (!this.closed) {
      this.inner.decoderCTL(OPUS_RESET_STATE, 0);
    }
  }

  close(): void {
    if (!this.closed) {
      this.closed = true;
      this.lastPcm = null;
      this.inner.delete();
    }
  }
}
