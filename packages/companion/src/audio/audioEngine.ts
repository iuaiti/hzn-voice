import type {
  IncomingAudioFrame,
  ListenerPose,
  SoundPacketKind,
  Vec3,
  VoiceAdapter,
} from '@hzn-voice/protocol-common';
import type { AudioBackend } from './backend.js';
import { JitterBuffer } from './jitterBuffer.js';
import { mixStereoFrame, type MixSettings, type SpatialMixInput } from './mixer.js';
import { OpusDecoderWrapper, OpusEncoderWrapper, type OpusApplicationMode } from './opusCodec.js';
import {
  ActivationController,
  FRAME_DURATION_MS,
  FRAME_SAMPLES,
  LOWEST_DBFS,
  type ActivationMode,
  type ActivationSettings,
} from './vad.js';

const EMPTY_PLAYER_POSITIONS: ReadonlyMap<string, Vec3> = new Map();

interface SpeakerStreamState {
  channelId: string;
  senderUuid: string;
  kind: SoundPacketKind;
  maxDistance: number;
  location?: Vec3;
  jitter: JitterBuffer;
}

export interface AudioEngineConfig {
  inputDevice?: string;
  outputDevice?: string;
  activationMode?: ActivationMode;
  pttToggle?: boolean;
  vadThresholdDb?: number;
  micGain?: number;
  outputVolume?: number;
  groupVolume?: number;
  codecMode?: OpusApplicationMode;
}

export class AudioEngine {
  private readonly activation = new ActivationController();
  private readonly streams = new Map<string, SpeakerStreamState>();
  private readonly activeTalkers = new Map<string, number>();
  private readonly playerPositions = new Map<string, Vec3>();
  private readonly playerVolumes = new Map<string, number>();
  private readonly micTestQueue: Int16Array[] = [];

  private encoder: OpusEncoderWrapper;
  private adapter: VoiceAdapter | null = null;
  private mixTimer: NodeJS.Timeout | null = null;
  private running = false;

  private pttKeyDown = false;
  private whisperKeyDown = false;
  private wasTransmitting = false;
  private transmittingNow = false;
  private micLevelDb = LOWEST_DBFS;

  private listener: ListenerPose = { x: 0, y: 64, z: 0, yawDeg: 0 };
  private lastSpatialUpdateMs = 0;
  private settings: ActivationSettings;
  private mixSettings: MixSettings;
  private inputDevice: string | undefined;
  private outputDevice: string | undefined;

  constructor(
    private readonly backend: AudioBackend,
    config: AudioEngineConfig = {},
  ) {
    this.inputDevice = config.inputDevice;
    this.outputDevice = config.outputDevice;
    this.settings = {
      mode: config.activationMode ?? 'ptt',
      pttToggle: config.pttToggle ?? false,
      vadThresholdDb: config.vadThresholdDb ?? -45,
      micGain: config.micGain ?? 1.0,
      muted: false,
      deafened: false,
      disabled: false,
      micTest: false,
    };
    this.mixSettings = {
      outputVolume: config.outputVolume ?? 1.0,
      groupVolume: config.groupVolume ?? 1.0,
      deafened: false,
      playerVolumes: this.playerVolumes,
    };
    this.encoder = new OpusEncoderWrapper(config.codecMode ?? 'voip');
  }

  attachAdapter(adapter: VoiceAdapter | null): void {
    this.adapter = adapter;
  }

  async start(onStatus?: (status: string) => void): Promise<void> {
    if (this.running) {
      return;
    }
    this.running = true;
    await this.backend.start(
      this.inputDevice,
      this.outputDevice,
      (monoPcm) => this.handleCaptureFrame(monoPcm),
      onStatus,
    );
    this.mixTimer = setInterval(() => this.tickPlayback(), FRAME_DURATION_MS);
    this.mixTimer.unref();
  }

  async stop(): Promise<void> {
    this.running = false;
    if (this.mixTimer) {
      clearInterval(this.mixTimer);
      this.mixTimer = null;
    }
    this.stopTransmissionIfNeeded();
    for (const s of this.streams.values()) {
      s.jitter.close();
    }
    this.streams.clear();
    this.activeTalkers.clear();
    this.micTestQueue.length = 0;
    await this.backend.stop();
    this.encoder.close();
  }

  setControlState(input: {
    pttActive?: boolean;
    whispering?: boolean;
    muted?: boolean;
    deafened?: boolean;
    disabled?: boolean;
    micTest?: boolean;
  }): void {
    if (input.pttActive !== undefined) {
      this.pttKeyDown = input.pttActive;
      this.activation.updatePttKey(this.pttKeyDown, this.settings.pttToggle);
    }
    if (input.whispering !== undefined) {
      this.whisperKeyDown = input.whispering;
    }
    if (input.muted !== undefined) {
      this.settings.muted = input.muted;
    }
    if (input.deafened !== undefined) {
      this.settings.deafened = input.deafened;
      this.mixSettings.deafened = input.deafened;
    }
    if (input.disabled !== undefined) {
      this.settings.disabled = input.disabled;
    }
    if (input.micTest !== undefined) {
      this.settings.micTest = input.micTest;
      if (!input.micTest) {
        this.micTestQueue.length = 0;
      }
    }
    if (this.adapter) {
      this.adapter.setClientState(this.settings.muted, this.settings.disabled);
    }
  }

  updateSpatial(listener: ListenerPose, players: Array<{ uuid: string } & Vec3>): void {
    this.listener = listener;
    this.lastSpatialUpdateMs = Date.now();
    this.playerPositions.clear();
    for (const p of players) {
      this.playerPositions.set(p.uuid, { x: p.x, y: p.y, z: p.z });
    }
  }

  getActivationMode(): ActivationMode {
    return this.settings.mode;
  }

  setPlayerVolume(uuid: string, volume: number): void {
    this.playerVolumes.set(uuid, Math.max(0, Math.min(4, volume)));
  }

  setActivationConfig(opts: {
    mode?: ActivationMode;
    pttToggle?: boolean;
    vadThresholdDb?: number;
    micGain?: number;
  }): void {
    if (opts.mode !== undefined) this.settings.mode = opts.mode;
    if (opts.pttToggle !== undefined) this.settings.pttToggle = opts.pttToggle;
    if (opts.vadThresholdDb !== undefined) this.settings.vadThresholdDb = opts.vadThresholdDb;
    if (opts.micGain !== undefined) this.settings.micGain = opts.micGain;
  }

  getTelemetry(): {
    transmitting: boolean;
    whispering: boolean;
    micLevelDb: number;
    talkingUuids: string[];
  } {
    const now = Date.now();
    const talkingUuids: string[] = [];
    for (const [uuid, ts] of this.activeTalkers.entries()) {
      if (now - ts <= 350) {
        talkingUuids.push(uuid);
      } else {
        this.activeTalkers.delete(uuid);
      }
    }
    return {
      transmitting: this.transmittingNow,
      whispering: this.transmittingNow && this.whisperKeyDown,
      micLevelDb: this.micLevelDb,
      talkingUuids,
    };
  }

  /**
   * Feeds a raw capture frame directly through VAD/PTT, Opus encode, and adapter send.
   * Exposed publicly so tests and backends share the exact same pipeline.
   */
  handleCaptureFrame(monoPcm: Int16Array): void {
    if (monoPcm.length !== FRAME_SAMPLES) {
      return;
    }
    const copy = new Int16Array(monoPcm);
    const res = this.activation.processFrame(copy, this.settings);
    this.micLevelDb = res.levelDb;
    this.transmittingNow = res.transmit;

    if (res.transmit) {
      this.wasTransmitting = true;
      if (this.settings.micTest) {
        this.micTestQueue.push(copy);
        if (this.micTestQueue.length > 6) {
          this.micTestQueue.shift();
        }
        return;
      }
      if (this.adapter?.isConnected()) {
        const opus = this.encoder.encode(copy);
        this.adapter.sendMicFrame(opus, this.whisperKeyDown);
      }
    } else {
      this.stopTransmissionIfNeeded();
    }
  }

  handleIncomingAudio(frame: IncomingAudioFrame): void {
    if (this.settings.disabled || this.settings.deafened) {
      return;
    }
    const now = Date.now();
    if (frame.opusData.length > 0) {
      this.activeTalkers.set(frame.senderUuid, now);
    }

    let stream = this.streams.get(frame.channelId);
    if (!stream) {
      if (frame.opusData.length === 0) {
        return;
      }
      stream = {
        channelId: frame.channelId,
        senderUuid: frame.senderUuid,
        kind: frame.kind,
        maxDistance: frame.distance ?? 48,
        location: frame.location,
        jitter: new JitterBuffer(new OpusDecoderWrapper()),
      };
      this.streams.set(frame.channelId, stream);
    } else {
      stream.senderUuid = frame.senderUuid;
      stream.kind = frame.kind;
      if (frame.distance !== undefined) stream.maxDistance = frame.distance;
      stream.location = frame.location;
    }

    stream.jitter.push(frame.sequence, frame.opusData, now);
  }

  /**
   * Advances one 20 ms playback mix tick. Exposed for deterministic test verification.
   */
  tickPlayback(): Int16Array {
    const now = Date.now();
    const inputs: SpatialMixInput[] = [];

    for (const [channelId, stream] of this.streams.entries()) {
      const pcm = stream.jitter.popFrame();
      if (pcm) {
        inputs.push({
          channelId,
          senderUuid: stream.senderUuid,
          kind: stream.kind,
          monoPcm: pcm,
          maxDistance: stream.maxDistance,
          location: stream.location,
        });
      } else if (stream.jitter.isIdle(now, 2500)) {
        stream.jitter.close();
        this.streams.delete(channelId);
      }
    }

    const testFrame = this.micTestQueue.shift();
    if (testFrame) {
      inputs.push({
        channelId: '__mic_test__',
        senderUuid: '__self__',
        kind: 'group',
        monoPcm: testFrame,
        maxDistance: 48,
      });
    }

    const activePositions =
      this.lastSpatialUpdateMs > 0 && now - this.lastSpatialUpdateMs <= 5000
        ? this.playerPositions
        : EMPTY_PLAYER_POSITIONS;

    const mixedStereo = mixStereoFrame(
      inputs,
      this.listener,
      activePositions,
      this.mixSettings,
    );
    if (inputs.length > 0 || !this.settings.deafened) {
      this.backend.writePlaybackFrame(mixedStereo);
    }
    return mixedStereo;
  }

  private stopTransmissionIfNeeded(): void {
    if (!this.wasTransmitting) {
      return;
    }
    this.wasTransmitting = false;
    this.encoder.reset();
    this.adapter?.sendStopTalking();
  }
}
