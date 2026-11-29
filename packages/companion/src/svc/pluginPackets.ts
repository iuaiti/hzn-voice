import { ByteReader, ByteWriter, type GroupType } from '@hzn-voice/protocol-common';

export type SvcCodecMode = 0 | 1 | 2; // 0=VOIP, 1=AUDIO, 2=RESTRICTED_LOWDELAY

export interface SvcSecretData {
  secret: Buffer;
  connectionId: string;
  serverPort: number;
  playerUuid: string;
  codec: SvcCodecMode;
  mtuSize: number;
  voiceChatDistance: number;
  keepAlive: number;
  groupsEnabled: boolean;
  voiceHost: string;
  allowRecording: boolean;
}

export interface SvcPlayerState {
  uuid: string;
  name: string;
  muted: boolean;
  forceMuted: boolean;
  disabled: boolean;
  forceDisabled: boolean;
  disconnected: boolean;
  groupId?: string;
}

export interface SvcClientGroup {
  id: string;
  name: string;
  hasPassword: boolean;
  persistent: boolean;
  hidden: boolean;
  type: GroupType;
}

export interface SvcJoinedGroup {
  groupId?: string;
  wrongPassword: boolean;
}

export function groupTypeToInt(type: GroupType): number {
  switch (type) {
    case 'open':
      return 1;
    case 'isolated':
      return 2;
    case 'normal':
    default:
      return 0;
  }
}

export function intToGroupType(val: number): GroupType {
  if (val === 1) {
    return 'open';
  }
  if (val === 2) {
    return 'isolated';
  }
  return 'normal';
}

export function parseVoiceHost(
  voiceHost: string,
  mcServerIp: string,
  serverPort: number,
): { host: string; port: number } {
  const trimmed = voiceHost.trim();
  if (trimmed.length === 0) {
    return { host: mcServerIp, port: serverPort };
  }
  if (/^\d+$/.test(trimmed)) {
    const parsedPort = Number.parseInt(trimmed, 10);
    if (parsedPort > 0 && parsedPort <= 65535) {
      return { host: mcServerIp, port: parsedPort };
    }
    return { host: mcServerIp, port: serverPort };
  }
  try {
    const url = new URL(`voicechat://${trimmed}`);
    const host = url.hostname || mcServerIp;
    const port = url.port ? Number.parseInt(url.port, 10) : serverPort;
    return {
      host,
      port: port > 0 && port <= 65535 ? port : serverPort,
    };
  } catch {
    return { host: mcServerIp, port: serverPort };
  }
}

export function encodeRequestSecret(compatibilityVersion: number): Buffer {
  return new ByteWriter().writeInt32(compatibilityVersion).toBuffer();
}

export function decodeSecretPacket(buf: Buffer, compatibilityVersion: number): SvcSecretData {
  const r = new ByteReader(buf);
  const secret = r.readFixedBytes(16);
  const hasConnectionId = compatibilityVersion >= 21;
  const connectionId = hasConnectionId ? r.readUuid() : '';
  const serverPort = r.readInt32();
  const playerUuid = r.readUuid();
  const codecRaw = r.readByte();
  const codec: SvcCodecMode = codecRaw === 1 ? 1 : codecRaw === 2 ? 2 : 0;
  const mtuRaw = r.readInt32();
  const mtuSize = Math.max(512, Math.min(2048, mtuRaw));
  const voiceChatDistance = r.readDouble();
  const keepAlive = r.readInt32();
  const groupsEnabled = r.readBoolean();
  const voiceHost = r.readString(32767);
  const allowRecording = r.readBoolean();

  return {
    secret,
    connectionId: hasConnectionId ? connectionId : playerUuid,
    serverPort,
    playerUuid,
    codec,
    mtuSize,
    voiceChatDistance,
    keepAlive,
    groupsEnabled,
    voiceHost,
    allowRecording,
  };
}

export function encodeSecretPacket(data: SvcSecretData, compatibilityVersion: number): Buffer {
  const w = new ByteWriter().writeBytes(data.secret);
  if (compatibilityVersion >= 21) {
    w.writeUuid(data.connectionId);
  }
  return w
    .writeInt32(data.serverPort)
    .writeUuid(data.playerUuid)
    .writeByte(data.codec)
    .writeInt32(data.mtuSize)
    .writeDouble(data.voiceChatDistance)
    .writeInt32(data.keepAlive)
    .writeBoolean(data.groupsEnabled)
    .writeString(data.voiceHost, 32767)
    .writeBoolean(data.allowRecording)
    .toBuffer();
}

export function encodeClientState(
  compatibilityVersion: number,
  muted: boolean,
  disabled: boolean,
): { channel: string; data: Buffer } {
  if (compatibilityVersion >= 21) {
    return {
      channel: 'voicechat:client_state',
      data: new ByteWriter().writeBoolean(muted).writeBoolean(disabled).toBuffer(),
    };
  }
  return {
    channel: 'voicechat:update_state',
    data: new ByteWriter().writeBoolean(disabled).toBuffer(),
  };
}

function readSinglePlayerState(r: ByteReader, compatibilityVersion: number): SvcPlayerState {
  if (compatibilityVersion >= 21) {
    const flags = r.readByte();
    const muted = (flags & (1 << 0)) !== 0;
    const forceMuted = (flags & (1 << 1)) !== 0;
    const disabled = (flags & (1 << 2)) !== 0;
    const forceDisabled = (flags & (1 << 3)) !== 0;
    const disconnected = (flags & (1 << 4)) !== 0;
    const hasGroup = (flags & (1 << 5)) !== 0;
    const uuid = r.readUuid();
    const name = r.readString(256);
    const groupId = hasGroup ? r.readUuid() : undefined;
    return { uuid, name, muted, forceMuted, disabled, forceDisabled, disconnected, groupId };
  }

  const disabled = r.readBoolean();
  const disconnected = r.readBoolean();
  const uuid = r.readUuid();
  const name = r.readString(256);
  const hasGroup = r.readBoolean();
  const groupId = hasGroup ? r.readUuid() : undefined;
  return {
    uuid,
    name,
    muted: false,
    forceMuted: false,
    disabled,
    forceDisabled: false,
    disconnected,
    groupId,
  };
}

export function decodePlayerStatePacket(buf: Buffer, compatibilityVersion: number): SvcPlayerState {
  return readSinglePlayerState(new ByteReader(buf), compatibilityVersion);
}

export function decodePlayerStatesPacket(
  buf: Buffer,
  compatibilityVersion: number,
): SvcPlayerState[] {
  const r = new ByteReader(buf);
  const count = r.readInt32();
  const out: SvcPlayerState[] = [];
  for (let i = 0; i < count; i++) {
    out.push(readSinglePlayerState(r, compatibilityVersion));
  }
  return out;
}

export function encodePlayerState(
  state: SvcPlayerState,
  compatibilityVersion: number,
  w = new ByteWriter(),
): ByteWriter {
  if (compatibilityVersion >= 21) {
    let flags = 0;
    if (state.muted) flags |= 1 << 0;
    if (state.forceMuted) flags |= 1 << 1;
    if (state.disabled) flags |= 1 << 2;
    if (state.forceDisabled) flags |= 1 << 3;
    if (state.disconnected) flags |= 1 << 4;
    if (state.groupId) flags |= 1 << 5;
    w.writeByte(flags).writeUuid(state.uuid).writeString(state.name, 256);
    if (state.groupId) {
      w.writeUuid(state.groupId);
    }
    return w;
  }

  w.writeBoolean(state.disabled || state.forceDisabled)
    .writeBoolean(state.disconnected)
    .writeUuid(state.uuid)
    .writeString(state.name, 256)
    .writeBoolean(Boolean(state.groupId));
  if (state.groupId) {
    w.writeUuid(state.groupId);
  }
  return w;
}

export function decodeRemovePlayerStatePacket(buf: Buffer): string {
  return new ByteReader(buf).readUuid();
}

export function decodeAddGroupPacket(buf: Buffer): SvcClientGroup {
  const r = new ByteReader(buf);
  const id = r.readUuid();
  const name = r.readString(24);
  const hasPassword = r.readBoolean();
  const persistent = r.readBoolean();
  const hidden = r.readBoolean();
  const type = intToGroupType(r.readInt16());
  return { id, name, hasPassword, persistent, hidden, type };
}

export function encodeAddGroupPacket(group: SvcClientGroup): Buffer {
  return new ByteWriter()
    .writeUuid(group.id)
    .writeString(group.name, 24)
    .writeBoolean(group.hasPassword)
    .writeBoolean(group.persistent)
    .writeBoolean(group.hidden)
    .writeInt16(groupTypeToInt(group.type))
    .toBuffer();
}

export function decodeRemoveGroupPacket(buf: Buffer): string {
  return new ByteReader(buf).readUuid();
}

export function encodeCreateGroupPacket(
  name: string,
  password: string | undefined,
  type: GroupType,
): Buffer {
  const w = new ByteWriter().writeString(name, 24).writeBoolean(password !== undefined);
  if (password !== undefined) {
    w.writeString(password, 256);
  }
  return w.writeInt16(groupTypeToInt(type)).toBuffer();
}

export function encodeJoinGroupPacket(groupId: string, password?: string): Buffer {
  const w = new ByteWriter().writeUuid(groupId).writeBoolean(password !== undefined);
  if (password !== undefined) {
    w.writeString(password, 256);
  }
  return w.toBuffer();
}

export function decodeJoinedGroupPacket(buf: Buffer): SvcJoinedGroup {
  const r = new ByteReader(buf);
  const hasGroup = r.readBoolean();
  const groupId = hasGroup ? r.readUuid() : undefined;
  const wrongPassword = r.readBoolean();
  return { groupId, wrongPassword };
}
