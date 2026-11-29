import { ByteReader, ByteWriter, type Vec3 } from '@hzn-voice/protocol-common';
import { decryptSvcPayload, encryptSvcPayload, type SvcCipherMode } from './crypto.js';

export const SVC_MAGIC_BYTE = 0xff;
export const SVC_NONCE_SIZE = 16;
export const SVC_MAX_VOICE_PACKET_SIZE = 2048;
export const SVC_MAX_OPUS_PAYLOAD_SIZE = 1275;

const WHISPER_MASK = 0b01;
const HAS_CATEGORY_MASK = 0b10;

export enum SvcUdpPacketId {
  Mic = 0x01,
  PlayerSound = 0x02,
  GroupSound = 0x03,
  LocationSound = 0x04,
  Authenticate = 0x05,
  AuthenticateAck = 0x06,
  Ping = 0x07,
  KeepAlive = 0x08,
  ConnectionCheck = 0x09,
  ConnectionCheckAck = 0x0a,
}

export type SvcUdpMessage =
  | { id: SvcUdpPacketId.Mic; data: Buffer; sequenceNumber: bigint; whispering: boolean }
  | {
      id: SvcUdpPacketId.PlayerSound;
      channelId: string;
      sender: string;
      data: Buffer;
      sequenceNumber: bigint;
      distance: number;
      whispering: boolean;
      category?: string;
    }
  | {
      id: SvcUdpPacketId.GroupSound;
      channelId: string;
      sender: string;
      data: Buffer;
      sequenceNumber: bigint;
      category?: string;
    }
  | {
      id: SvcUdpPacketId.LocationSound;
      channelId: string;
      sender: string;
      location: Vec3;
      data: Buffer;
      sequenceNumber: bigint;
      distance: number;
      category?: string;
    }
  | { id: SvcUdpPacketId.Authenticate; playerUuid?: string; secret?: Buffer }
  | { id: SvcUdpPacketId.AuthenticateAck; nonce?: Buffer }
  | { id: SvcUdpPacketId.Ping; rawBody: Buffer }
  | { id: SvcUdpPacketId.KeepAlive }
  | { id: SvcUdpPacketId.ConnectionCheck; nonce?: Buffer }
  | { id: SvcUdpPacketId.ConnectionCheckAck };

export function encodeSvcUdpInner(
  msg: SvcUdpMessage,
  compatibilityVersion: number,
): Buffer {
  const w = new ByteWriter().writeByte(msg.id);

  switch (msg.id) {
    case SvcUdpPacketId.Mic:
      w.writeByteArray(msg.data).writeInt64(msg.sequenceNumber).writeBoolean(msg.whispering);
      break;
    case SvcUdpPacketId.PlayerSound: {
      w.writeUuid(msg.channelId)
        .writeUuid(msg.sender)
        .writeByteArray(msg.data)
        .writeInt64(msg.sequenceNumber)
        .writeFloat(msg.distance);
      let flags = 0;
      if (msg.whispering) flags |= WHISPER_MASK;
      if (msg.category !== undefined) flags |= HAS_CATEGORY_MASK;
      w.writeByte(flags);
      if (msg.category !== undefined) {
        w.writeString(msg.category, 16);
      }
      break;
    }
    case SvcUdpPacketId.GroupSound: {
      w.writeUuid(msg.channelId)
        .writeUuid(msg.sender)
        .writeByteArray(msg.data)
        .writeInt64(msg.sequenceNumber);
      const flags = msg.category !== undefined ? HAS_CATEGORY_MASK : 0;
      w.writeByte(flags);
      if (msg.category !== undefined) {
        w.writeString(msg.category, 16);
      }
      break;
    }
    case SvcUdpPacketId.LocationSound: {
      w.writeUuid(msg.channelId)
        .writeUuid(msg.sender)
        .writeDouble(msg.location.x)
        .writeDouble(msg.location.y)
        .writeDouble(msg.location.z)
        .writeByteArray(msg.data)
        .writeInt64(msg.sequenceNumber)
        .writeFloat(msg.distance);
      const flags = msg.category !== undefined ? HAS_CATEGORY_MASK : 0;
      w.writeByte(flags);
      if (msg.category !== undefined) {
        w.writeString(msg.category, 16);
      }
      break;
    }
    case SvcUdpPacketId.Authenticate:
      if (compatibilityVersion < 21 && msg.playerUuid && msg.secret) {
        w.writeUuid(msg.playerUuid).writeBytes(msg.secret);
      }
      break;
    case SvcUdpPacketId.AuthenticateAck:
      if (compatibilityVersion >= 21 && msg.nonce) {
        w.writeBytes(msg.nonce);
      }
      break;
    case SvcUdpPacketId.Ping:
      w.writeBytes(msg.rawBody);
      break;
    case SvcUdpPacketId.KeepAlive:
    case SvcUdpPacketId.ConnectionCheckAck:
      break;
    case SvcUdpPacketId.ConnectionCheck:
      if (compatibilityVersion >= 21 && msg.nonce) {
        w.writeBytes(msg.nonce);
      }
      break;
  }

  return w.toBuffer();
}

export function decodeSvcUdpInner(
  plaintext: Buffer,
  compatibilityVersion: number,
): SvcUdpMessage {
  const r = new ByteReader(plaintext);
  const packetId = r.readByte();

  switch (packetId) {
    case SvcUdpPacketId.Mic: {
      const data = r.readByteArray(SVC_MAX_OPUS_PAYLOAD_SIZE);
      const sequenceNumber = r.readInt64();
      const whispering = r.readBoolean();
      return { id: SvcUdpPacketId.Mic, data, sequenceNumber, whispering };
    }
    case SvcUdpPacketId.PlayerSound: {
      const channelId = r.readUuid();
      const sender = r.readUuid();
      const data = r.readByteArray(SVC_MAX_OPUS_PAYLOAD_SIZE);
      const sequenceNumber = r.readInt64();
      const distance = r.readFloat();
      const flags = r.readByte();
      const whispering = (flags & WHISPER_MASK) !== 0;
      const category = (flags & HAS_CATEGORY_MASK) !== 0 ? r.readString(16) : undefined;
      return {
        id: SvcUdpPacketId.PlayerSound,
        channelId,
        sender,
        data,
        sequenceNumber,
        distance,
        whispering,
        category,
      };
    }
    case SvcUdpPacketId.GroupSound: {
      const channelId = r.readUuid();
      const sender = r.readUuid();
      const data = r.readByteArray(SVC_MAX_OPUS_PAYLOAD_SIZE);
      const sequenceNumber = r.readInt64();
      const flags = r.readByte();
      const category = (flags & HAS_CATEGORY_MASK) !== 0 ? r.readString(16) : undefined;
      return {
        id: SvcUdpPacketId.GroupSound,
        channelId,
        sender,
        data,
        sequenceNumber,
        category,
      };
    }
    case SvcUdpPacketId.LocationSound: {
      const channelId = r.readUuid();
      const sender = r.readUuid();
      const location: Vec3 = { x: r.readDouble(), y: r.readDouble(), z: r.readDouble() };
      const data = r.readByteArray(SVC_MAX_OPUS_PAYLOAD_SIZE);
      const sequenceNumber = r.readInt64();
      const distance = r.readFloat();
      const flags = r.readByte();
      const category = (flags & HAS_CATEGORY_MASK) !== 0 ? r.readString(16) : undefined;
      return {
        id: SvcUdpPacketId.LocationSound,
        channelId,
        sender,
        location,
        data,
        sequenceNumber,
        distance,
        category,
      };
    }
    case SvcUdpPacketId.Authenticate: {
      if (compatibilityVersion < 21 && r.remaining >= 32) {
        const playerUuid = r.readUuid();
        const secret = r.readFixedBytes(16);
        return { id: SvcUdpPacketId.Authenticate, playerUuid, secret };
      }
      return { id: SvcUdpPacketId.Authenticate };
    }
    case SvcUdpPacketId.AuthenticateAck: {
      const nonce =
        compatibilityVersion >= 21 && r.remaining >= SVC_NONCE_SIZE
          ? r.readFixedBytes(SVC_NONCE_SIZE)
          : undefined;
      return { id: SvcUdpPacketId.AuthenticateAck, nonce };
    }
    case SvcUdpPacketId.Ping:
      return { id: SvcUdpPacketId.Ping, rawBody: r.readRemaining() };
    case SvcUdpPacketId.KeepAlive:
      return { id: SvcUdpPacketId.KeepAlive };
    case SvcUdpPacketId.ConnectionCheck: {
      const nonce =
        compatibilityVersion >= 21 && r.remaining >= SVC_NONCE_SIZE
          ? r.readFixedBytes(SVC_NONCE_SIZE)
          : undefined;
      return { id: SvcUdpPacketId.ConnectionCheck, nonce };
    }
    case SvcUdpPacketId.ConnectionCheckAck:
      return { id: SvcUdpPacketId.ConnectionCheckAck };
    default:
      throw new Error(`Unknown SVC UDP packet ID: 0x${packetId.toString(16)}`);
  }
}

export function encodeClientUdpDatagram(
  headerIdUuid: string,
  secret: Buffer,
  msg: SvcUdpMessage,
  compatibilityVersion: number,
  cipherMode: SvcCipherMode = 'gcm',
): Buffer {
  const inner = encodeSvcUdpInner(msg, compatibilityVersion);
  const encrypted = encryptSvcPayload(secret, inner, cipherMode);
  return new ByteWriter()
    .writeByte(SVC_MAGIC_BYTE)
    .writeUuid(headerIdUuid)
    .writeByteArray(encrypted)
    .toBuffer();
}

export function decodeServerUdpDatagram(
  raw: Buffer,
  secret: Buffer,
  compatibilityVersion: number,
  cipherMode: SvcCipherMode = 'gcm',
): SvcUdpMessage | null {
  const r = new ByteReader(raw);
  if (r.readByte() !== SVC_MAGIC_BYTE) {
    return null;
  }
  const encrypted = r.readByteArray(SVC_MAX_VOICE_PACKET_SIZE);
  const plaintext = decryptSvcPayload(secret, encrypted, cipherMode);
  return decodeSvcUdpInner(plaintext, compatibilityVersion);
}

export function encodeServerUdpDatagram(
  secret: Buffer,
  msg: SvcUdpMessage,
  compatibilityVersion: number,
  cipherMode: SvcCipherMode = 'gcm',
): Buffer {
  const inner = encodeSvcUdpInner(msg, compatibilityVersion);
  const encrypted = encryptSvcPayload(secret, inner, cipherMode);
  return new ByteWriter().writeByte(SVC_MAGIC_BYTE).writeByteArray(encrypted).toBuffer();
}

export function decodeClientUdpDatagramHeader(
  raw: Buffer,
): { headerIdUuid: string; encryptedPayload: Buffer } | null {
  const r = new ByteReader(raw);
  if (r.readByte() !== SVC_MAGIC_BYTE) {
    return null;
  }
  const headerIdUuid = r.readUuid();
  const encryptedPayload = r.readByteArray(SVC_MAX_VOICE_PACKET_SIZE);
  return { headerIdUuid, encryptedPayload };
}
