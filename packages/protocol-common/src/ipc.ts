import type { ListenerPose, Vec3 } from './spatial.js';

export const IPC_VERSION = 1;
export const IPC_PLUGIN_CHANNEL = 'hzn_voice:ipc';

export type ProtocolKind = 'none' | 'svc' | 'hzn';
export type GroupType = 'normal' | 'open' | 'isolated';
export type ActivationModeKind = 'ptt' | 'vad';

export interface SpatialPlayerSnapshot extends Vec3 {
  uuid: string;
  entityId: number;
  name: string;
}

export interface ModHelloMessage {
  type: 'hello';
  v: number;
  seq: number;
  modVersion: string;
  playerUuid?: string;
  playerName?: string;
  serverAddress?: string;
  transport: 'proxy' | 'files';
}

export interface ModControlMessage {
  type: 'control';
  v: number;
  seq: number;
  pttActive: boolean;
  whispering: boolean;
  muted: boolean;
  deafened: boolean;
  disabled: boolean;
  micTest: boolean;
  activationMode?: ActivationModeKind;
}

export interface ModSpatialMessage {
  type: 'spatial';
  v: number;
  seq: number;
  listener: ListenerPose;
  dimension: string;
  players: SpatialPlayerSnapshot[];
}

export interface ModSvcPayloadMessage {
  type: 'svc_server_payload';
  v: number;
  seq: number;
  channel: string;
  dataBase64: string;
}

export interface ModGroupActionMessage {
  type: 'group_action';
  v: number;
  seq: number;
  action: 'create' | 'join' | 'leave';
  name?: string;
  groupId?: string;
  password?: string;
  groupType?: GroupType;
}

export interface ModDisconnectMessage {
  type: 'disconnect';
  v: number;
  seq: number;
}

export type ModToCompanionMessage =
  | ModHelloMessage
  | ModControlMessage
  | ModSpatialMessage
  | ModSvcPayloadMessage
  | ModGroupActionMessage
  | ModDisconnectMessage;

export interface VoicePlayerView {
  uuid: string;
  name: string;
  muted: boolean;
  disabled: boolean;
  disconnected: boolean;
  groupId?: string;
}

export interface VoiceGroupView {
  id: string;
  name: string;
  hasPassword: boolean;
  groupType: GroupType;
}

export interface CompanionStatusMessage {
  type: 'status';
  v: number;
  seq: number;
  connected: boolean;
  protocol: ProtocolKind;
  svcCompatVersion?: number;
  serverHost?: string;
  muted: boolean;
  deafened: boolean;
  disabled: boolean;
  transmitting: boolean;
  whispering: boolean;
  micLevelDb: number;
  selfUuid?: string;
  talkingUuids: string[];
  players: VoicePlayerView[];
  groups: VoiceGroupView[];
  myGroupId?: string;
  activationMode?: ActivationModeKind;
  lastError?: string;
}

export interface CompanionSvcClientPayloadMessage {
  type: 'svc_client_payload';
  v: number;
  seq: number;
  channel: string;
  dataBase64: string;
}

export interface CompanionNoticeMessage {
  type: 'notice';
  v: number;
  seq: number;
  level: 'info' | 'warn' | 'error';
  text: string;
}

export type CompanionToModMessage =
  | CompanionStatusMessage
  | CompanionSvcClientPayloadMessage
  | CompanionNoticeMessage;

/**
 * File-bridge batch envelope written atomically into horizon-mod-data/hzn_voice/ipc/.
 */
export interface ModIpcOutboxFile {
  v: number;
  updatedAtMs: number;
  messages: ModToCompanionMessage[];
}

export interface CompanionIpcInboxFile {
  v: number;
  updatedAtMs: number;
  lastAckSeq?: number;
  status: CompanionStatusMessage;
  outgoingPayloads: CompanionSvcClientPayloadMessage[];
  notices: CompanionNoticeMessage[];
}
