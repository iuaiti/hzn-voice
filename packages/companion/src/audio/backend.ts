import { spawn, spawnSync, type ChildProcess } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import { FRAME_SAMPLES } from './vad.js';

export interface AudioDeviceList {
  inputs: string[];
  outputs: string[];
}

export interface AudioBackend {
  readonly kind: 'native' | 'headless';
  listDevices(): Promise<AudioDeviceList>;
  start(
    inputDevice: string | undefined,
    outputDevice: string | undefined,
    onCaptureFrame: (monoPcm: Int16Array) => void,
    onStatus?: (status: string) => void,
  ): Promise<void>;
  writePlaybackFrame(stereoPcm: Int16Array): void;
  stop(): Promise<void>;
}

export enum BridgeFrameType {
  CapturePcm = 0x01,
  PlaybackPcm = 0x02,
  Control = 0x03,
  Status = 0x04,
}

export function resolveAudioHelperPath(): string | null {
  const exeName = process.platform === 'win32' ? 'hzn-audio-io.exe' : 'hzn-audio-io';
  const envOverride = process.env['HZN_AUDIO_IO_BIN'];
  if (envOverride && fs.existsSync(envOverride)) {
    return envOverride;
  }
  const candidates = [
    path.resolve(path.dirname(process.argv[1] ?? process.cwd()), '..', 'bin', exeName),
    path.resolve(path.dirname(process.argv[1] ?? process.cwd()), 'bin', exeName),
    path.resolve(process.cwd(), 'bin', exeName),
    path.resolve(process.cwd(), 'packages', 'audio-io', 'target', 'release', exeName),
  ];
  for (const c of candidates) {
    if (fs.existsSync(c)) {
      return c;
    }
  }
  return null;
}

export function encodeBridgeFrame(type: BridgeFrameType, payload: Uint8Array): Buffer {
  const header = Buffer.allocUnsafe(5);
  header.writeUInt8(type, 0);
  header.writeUInt32LE(payload.length, 1);
  return Buffer.concat([header, Buffer.from(payload)]);
}

/**
 * Bridges 48 kHz mono capture and stereo playback via the bundled Rust `hzn-audio-io` cpal binary.
 */
export class NativeCpalBackend implements AudioBackend {
  readonly kind = 'native' as const;
  private child: ChildProcess | null = null;
  private rxBuf: Buffer = Buffer.alloc(0);

  constructor(private readonly helperPath: string) {}

  async listDevices(): Promise<AudioDeviceList> {
    const res = spawnSync(this.helperPath, ['--list-devices'], { encoding: 'utf8', timeout: 5000 });
    if (res.status !== 0 || !res.stdout) {
      return { inputs: [], outputs: [] };
    }
    try {
      return JSON.parse(res.stdout) as AudioDeviceList;
    } catch {
      return { inputs: [], outputs: [] };
    }
  }

  async start(
    inputDevice: string | undefined,
    outputDevice: string | undefined,
    onCaptureFrame: (monoPcm: Int16Array) => void,
    onStatus?: (status: string) => void,
  ): Promise<void> {
    await this.stop();
    const args: string[] = [];
    if (inputDevice) args.push('--input', inputDevice);
    if (outputDevice) args.push('--output', outputDevice);

    const child = spawn(this.helperPath, args, { stdio: ['pipe', 'pipe', 'pipe'] });
    this.child = child;
    this.rxBuf = Buffer.alloc(0);

    child.stdout?.on('data', (chunk: Buffer) => {
      this.rxBuf = this.rxBuf.length === 0 ? chunk : Buffer.concat([this.rxBuf, chunk]);
      while (this.rxBuf.length >= 5) {
        const type = this.rxBuf.readUInt8(0);
        const len = this.rxBuf.readUInt32LE(1);
        if (this.rxBuf.length < 5 + len) {
          break;
        }
        const payload = this.rxBuf.subarray(5, 5 + len);
        this.rxBuf = this.rxBuf.subarray(5 + len);

        if (type === BridgeFrameType.CapturePcm && payload.length === FRAME_SAMPLES * 2) {
          const samples = new Int16Array(FRAME_SAMPLES);
          for (let i = 0; i < FRAME_SAMPLES; i++) {
            samples[i] = payload.readInt16LE(i * 2);
          }
          onCaptureFrame(samples);
        } else if (type === BridgeFrameType.Status && onStatus) {
          onStatus(payload.toString('utf8'));
        }
      }
    });

    child.stderr?.on('data', (chunk: Buffer) => {
      onStatus?.(`stderr:${chunk.toString('utf8').trim()}`);
    });
  }

  writePlaybackFrame(stereoPcm: Int16Array): void {
    if (!this.child?.stdin || this.child.stdin.destroyed) {
      return;
    }
    const bytes = Buffer.allocUnsafe(stereoPcm.length * 2);
    for (let i = 0; i < stereoPcm.length; i++) {
      bytes.writeInt16LE(stereoPcm[i]!, i * 2);
    }
    this.child.stdin.write(encodeBridgeFrame(BridgeFrameType.PlaybackPcm, bytes));
  }

  async stop(): Promise<void> {
    if (!this.child) {
      return;
    }
    const c = this.child;
    this.child = null;
    try {
      c.stdin?.end();
      c.kill();
    } catch {
      // Ignore already exited child
    }
  }
}

/**
 * In-memory audio backend for headless CI tests and systems without audio hardware.
 */
export class HeadlessLoopbackBackend implements AudioBackend {
  readonly kind = 'headless' as const;
  private onCapture: ((monoPcm: Int16Array) => void) | null = null;
  readonly playbackHistory: Int16Array[] = [];

  async listDevices(): Promise<AudioDeviceList> {
    return { inputs: ['headless-virtual-mic'], outputs: ['headless-virtual-speaker'] };
  }

  async start(
    _inputDevice: string | undefined,
    _outputDevice: string | undefined,
    onCaptureFrame: (monoPcm: Int16Array) => void,
    onStatus?: (status: string) => void,
  ): Promise<void> {
    this.onCapture = onCaptureFrame;
    onStatus?.('capture:ok:headless-virtual-mic');
    onStatus?.('playback:ok:headless-virtual-speaker');
  }

  injectCaptureFrame(monoPcm: Int16Array): void {
    this.onCapture?.(monoPcm);
  }

  writePlaybackFrame(stereoPcm: Int16Array): void {
    this.playbackHistory.push(new Int16Array(stereoPcm));
    if (this.playbackHistory.length > 500) {
      this.playbackHistory.shift();
    }
  }

  async stop(): Promise<void> {
    this.onCapture = null;
  }
}
