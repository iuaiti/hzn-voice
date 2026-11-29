export const SAMPLE_RATE = 48_000;
export const CHANNELS = 1;
export const OUTPUT_CHANNELS = 2;
export const FRAME_DURATION_MS = 20;
export const FRAME_SAMPLES = (SAMPLE_RATE / 1000) * FRAME_DURATION_MS; // 960
export const MAX_OPUS_PAYLOAD_SIZE = 1275;
export const LOWEST_DBFS = -127;

export type ActivationMode = 'ptt' | 'vad';

export interface ActivationSettings {
  mode: ActivationMode;
  pttToggle: boolean;
  vadThresholdDb: number;
  micGain: number;
  muted: boolean;
  deafened: boolean;
  disabled: boolean;
  micTest: boolean;
}

export function calculatePeakDbfs(samples: Int16Array): number {
  let peak = 0;
  for (let i = 0; i < samples.length; i++) {
    const abs = Math.abs(samples[i]!);
    if (abs > peak) {
      peak = abs;
    }
  }
  if (peak === 0) {
    return LOWEST_DBFS;
  }
  const db = 20 * Math.log10(peak / 32768);
  if (!Number.isFinite(db)) {
    return LOWEST_DBFS;
  }
  return Math.max(LOWEST_DBFS, Math.min(0, db));
}

export function applyGainInPlace(samples: Int16Array, gain: number): void {
  if (Math.abs(gain - 1) < 1e-4) {
    return;
  }
  for (let i = 0; i < samples.length; i++) {
    const scaled = Math.round(samples[i]! * gain);
    samples[i] = Math.max(-32768, Math.min(32767, scaled));
  }
}

/**
 * Push-to-Talk (hold or toggle) + Voice Activity Detection controller with holdover tail.
 */
export class ActivationController {
  private pttLatched = false;
  private prevPttDown = false;
  private vadHoldFramesRemaining = 0;
  private pttHoldFramesRemaining = 0;

  private readonly vadHoldFrames = 12; // 240 ms holdover
  private readonly pttTailFrames = 4; // 80 ms tail

  updatePttKey(isDown: boolean, toggleMode: boolean): boolean {
    if (toggleMode) {
      if (isDown && !this.prevPttDown) {
        this.pttLatched = !this.pttLatched;
      }
    } else {
      this.pttLatched = isDown;
    }
    this.prevPttDown = isDown;
    if (this.pttLatched) {
      this.pttHoldFramesRemaining = this.pttTailFrames;
    }
    return this.pttLatched;
  }

  reset(): void {
    this.pttLatched = false;
    this.prevPttDown = false;
    this.vadHoldFramesRemaining = 0;
    this.pttHoldFramesRemaining = 0;
  }

  processFrame(
    pcm: Int16Array,
    settings: ActivationSettings,
  ): { transmit: boolean; levelDb: number } {
    applyGainInPlace(pcm, settings.micGain);
    const levelDb = calculatePeakDbfs(pcm);

    if (settings.disabled || (settings.muted && !settings.micTest)) {
      this.vadHoldFramesRemaining = 0;
      this.pttHoldFramesRemaining = 0;
      return { transmit: false, levelDb };
    }

    if (settings.mode === 'ptt') {
      if (this.pttLatched) {
        this.pttHoldFramesRemaining = this.pttTailFrames;
        return { transmit: true, levelDb };
      }
      if (this.pttHoldFramesRemaining > 0) {
        this.pttHoldFramesRemaining--;
        return { transmit: true, levelDb };
      }
      return { transmit: false, levelDb };
    }

    // VAD mode
    if (levelDb >= settings.vadThresholdDb) {
      this.vadHoldFramesRemaining = this.vadHoldFrames;
      return { transmit: true, levelDb };
    }
    if (this.vadHoldFramesRemaining > 0) {
      this.vadHoldFramesRemaining--;
      return { transmit: true, levelDb };
    }
    return { transmit: false, levelDb };
  }
}
