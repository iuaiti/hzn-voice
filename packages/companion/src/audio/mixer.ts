import {
  computeDistanceAttenuation,
  computeStereoPanGains,
  type ListenerPose,
  type SoundPacketKind,
  type Vec3,
} from '@hzn-voice/protocol-common';
import { FRAME_SAMPLES } from './vad.js';

export interface SpatialMixInput {
  channelId: string;
  senderUuid: string;
  kind: SoundPacketKind;
  monoPcm: Int16Array;
  maxDistance: number;
  location?: Vec3;
}

export interface MixSettings {
  outputVolume: number;
  groupVolume: number;
  deafened: boolean;
  playerVolumes: ReadonlyMap<string, number>;
}

/**
 * Mixes active mono 20 ms speaker streams into a single interleaved 48 kHz stereo Int16Array.
 */
export function mixStereoFrame(
  inputs: SpatialMixInput[],
  listener: ListenerPose,
  playerPositions: ReadonlyMap<string, Vec3>,
  settings: MixSettings,
): Int16Array {
  const out = new Int16Array(FRAME_SAMPLES * 2);
  if (settings.deafened || inputs.length === 0) {
    return out;
  }

  const accum = new Float32Array(FRAME_SAMPLES * 2);

  for (const stream of inputs) {
    const playerVol = settings.playerVolumes.get(stream.senderUuid) ?? 1.0;
    let leftGain = settings.outputVolume * playerVol;
    let rightGain = leftGain;

    if (stream.kind === 'group') {
      const g = leftGain * settings.groupVolume;
      leftGain = g * Math.SQRT1_2;
      rightGain = g * Math.SQRT1_2;
    } else {
      const srcPos = stream.location ?? playerPositions.get(stream.senderUuid);
      if (srcPos) {
        const atten = computeDistanceAttenuation(listener, srcPos, stream.maxDistance);
        if (atten <= 0) {
          continue;
        }
        const [panL, panR] = computeStereoPanGains(listener, srcPos);
        leftGain *= atten * panL;
        rightGain *= atten * panR;
      } else {
        leftGain *= Math.SQRT1_2;
        rightGain *= Math.SQRT1_2;
      }
    }

    const len = Math.min(FRAME_SAMPLES, stream.monoPcm.length);
    for (let i = 0; i < len; i++) {
      const sample = stream.monoPcm[i]!;
      accum[i * 2]! += sample * leftGain;
      accum[i * 2 + 1]! += sample * rightGain;
    }
  }

  for (let i = 0; i < accum.length; i++) {
    const v = Math.round(accum[i]!);
    out[i] = Math.max(-32768, Math.min(32767, v));
  }
  return out;
}
