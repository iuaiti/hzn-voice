import { EventEmitter } from 'node:events';
import type { GroupType, ProtocolKind, VoiceGroupView, VoicePlayerView } from './ipc.js';
import type { Vec3 } from './spatial.js';

export type SoundPacketKind = 'player' | 'group' | 'location';

export interface IncomingAudioFrame {
  channelId: string;
  senderUuid: string;
  opusData: Buffer;
  sequence: bigint;
  kind: SoundPacketKind;
  whispering: boolean;
  distance?: number;
  location?: Vec3;
  category?: string;
}

export interface VoiceAdapterStateSnapshot {
  connected: boolean;
  protocol: ProtocolKind;
  compatVersion?: number;
  serverHost?: string;
  selfUuid?: string;
  groupsEnabled: boolean;
  voiceDistance: number;
  players: VoicePlayerView[];
  groups: VoiceGroupView[];
  myGroupId?: string;
  lastError?: string;
}

export interface VoiceAdapterEvents {
  audio: [frame: IncomingAudioFrame];
  state: [snapshot: VoiceAdapterStateSnapshot];
  connected: [];
  disconnected: [reason?: string];
  notice: [level: 'info' | 'warn' | 'error', text: string];
}

/**
 * Shared contract implemented by both SvcAdapter (Simple Voice Chat) and HznAdapter (HZN1).
 */
export abstract class VoiceAdapter extends EventEmitter<VoiceAdapterEvents> {
  abstract readonly protocol: Exclude<ProtocolKind, 'none'>;

  abstract isConnected(): boolean;
  abstract getSnapshot(): VoiceAdapterStateSnapshot;

  abstract sendMicFrame(opusData: Buffer, whispering: boolean): void;
  abstract sendStopTalking(): void;
  abstract setClientState(muted: boolean, disabled: boolean): void;
  abstract updatePosition(pos: Vec3, dimension: string): void;

  abstract createGroup(name: string, password: string | undefined, groupType: GroupType): void;
  abstract joinGroup(groupId: string, password?: string): void;
  abstract leaveGroup(): void;
  abstract disconnect(): void;
}
