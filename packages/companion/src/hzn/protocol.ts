import crypto from 'node:crypto';
import { ByteReader, ByteWriter, type Vec3 } from '@hzn-voice/protocol-common';

export const HZN_MAGIC = Buffer.from('HZN1', 'ascii');
export const HZN_PROTOCOL_VERSION = 1;
export const HZN_HEADER_LEN = 20;
export const HZN_GCM_TAG_LEN = 16;

export enum HznDirection {
  ClientToServer = 0x01,
  ServerToClient = 0x02,
}

export enum HznPacketId {
  AuthPing = 0x01,
  AuthPong = 0x02,
  KeepAlive = 0x03,
  VoiceTx = 0x10,
  VoiceRx = 0x11,
  PositionUpdate = 0x20,
  StateSync = 0x21,
  GroupCmd = 0x22,
  GroupEvent = 0x23,
}

export interface HznHandshakeRequest {
  protocolVersion: number;
  playerUuid: string;
  playerName: string;
  clientPublicKeyB64: string;
  timestampMs: number;
  authToken: string;
}

export interface HznHandshakeResponse {
  protocolVersion: number;
  sessionId: number;
  udpPort: number;
  serverPublicKeyB64: string;
  saltB64: string;
  maxVoiceDistance: number;
  whisperDistance: number;
  keepAliveMs: number;
  codec: 'opus';
}

export function generateX25519KeyPair(): { publicKeyDerB64: string; privateKey: crypto.KeyObject } {
  const { publicKey, privateKey } = crypto.generateKeyPairSync('x25519');
  const spki = publicKey.export({ format: 'der', type: 'spki' });
  return { publicKeyDerB64: Buffer.from(spki).toString('base64'), privateKey };
}

export function deriveHznSessionKey(
  localPrivateKey: crypto.KeyObject,
  remotePublicKeyDerB64: string,
  salt: Buffer,
): Buffer {
  const remotePub = crypto.createPublicKey({
    key: Buffer.from(remotePublicKeyDerB64, 'base64'),
    format: 'der',
    type: 'spki',
  });
  const shared = crypto.diffieHellman({ privateKey: localPrivateKey, publicKey: remotePub });
  return Buffer.from(crypto.hkdfSync('sha256', shared, salt, Buffer.from('hzn-voice-v1'), 32));
}

export function computeHmacAuthProof(
  sharedSecret: string,
  playerUuid: string,
  playerName: string,
  timestampMs: number,
): string {
  return crypto
    .createHmac('sha256', sharedSecret)
    .update(`${playerUuid}:${playerName}:${timestampMs}`)
    .digest('hex');
}

export function buildNonce(direction: HznDirection, counter: bigint): Buffer {
  const nonce = Buffer.alloc(12, 0);
  nonce.writeUInt8(direction, 0);
  nonce.writeBigUInt64BE(counter, 4);
  return nonce;
}

export function buildOuterHeader(sessionId: number, counter: bigint, flags = 1): Buffer {
  const hdr = Buffer.allocUnsafe(HZN_HEADER_LEN);
  HZN_MAGIC.copy(hdr, 0);
  hdr.writeUInt16BE(HZN_PROTOCOL_VERSION, 4);
  hdr.writeUInt16BE(flags, 6);
  hdr.writeUInt32BE(sessionId >>> 0, 8);
  hdr.writeBigUInt64BE(counter, 12);
  return hdr;
}

export function parseOuterHeader(
  datagram: Buffer,
): { version: number; flags: number; sessionId: number; counter: bigint } | null {
  if (datagram.length < HZN_HEADER_LEN + HZN_GCM_TAG_LEN) {
    return null;
  }
  if (!datagram.subarray(0, 4).equals(HZN_MAGIC)) {
    return null;
  }
  const version = datagram.readUInt16BE(4);
  const flags = datagram.readUInt16BE(6);
  const sessionId = datagram.readUInt32BE(8);
  const counter = datagram.readBigUInt64BE(12);
  return { version, flags, sessionId, counter };
}

export function sealHznPacket(
  sessionKey: Buffer,
  sessionId: number,
  direction: HznDirection,
  counter: bigint,
  plaintext: Buffer,
): Buffer {
  const header = buildOuterHeader(sessionId, counter, 1);
  const nonce = buildNonce(direction, counter);
  const cipher = crypto.createCipheriv('aes-256-gcm', sessionKey, nonce);
  cipher.setAAD(header);
  const ciphertext = Buffer.concat([cipher.update(plaintext), cipher.final()]);
  const tag = cipher.getAuthTag();
  return Buffer.concat([header, ciphertext, tag]);
}

export function openHznPacket(
  sessionKey: Buffer,
  direction: HznDirection,
  datagram: Buffer,
): { sessionId: number; counter: bigint; plaintext: Buffer } {
  const hdr = parseOuterHeader(datagram);
  if (!hdr || hdr.version !== HZN_PROTOCOL_VERSION) {
    throw new Error('Invalid HZN1 outer header');
  }
  const aad = datagram.subarray(0, HZN_HEADER_LEN);
  const tag = datagram.subarray(datagram.length - HZN_GCM_TAG_LEN);
  const ciphertext = datagram.subarray(HZN_HEADER_LEN, datagram.length - HZN_GCM_TAG_LEN);
  const nonce = buildNonce(direction, hdr.counter);
  const decipher = crypto.createDecipheriv('aes-256-gcm', sessionKey, nonce);
  decipher.setAAD(aad);
  decipher.setAuthTag(tag);
  const plaintext = Buffer.concat([decipher.update(ciphertext), decipher.final()]);
  return { sessionId: hdr.sessionId, counter: hdr.counter, plaintext };
}

/**
 * 64-packet sliding-window anti-replay filter.
 */
export class ReplayWindow {
  private highest: bigint | null = null;
  private bitmap = 0n;

  accept(counter: bigint): boolean {
    if (this.highest === null) {
      this.highest = counter;
      this.bitmap = 1n;
      return true;
    }
    if (counter > this.highest) {
      const shift = counter - this.highest;
      this.bitmap = shift >= 64n ? 1n : ((this.bitmap << shift) & ((1n << 64n) - 1n)) | 1n;
      this.highest = counter;
      return true;
    }
    const delta = this.highest - counter;
    if (delta >= 64n) {
      return false;
    }
    const mask = 1n << delta;
    if ((this.bitmap & mask) !== 0n) {
      return false;
    }
    this.bitmap |= mask;
    return true;
  }
}

export type HznInnerMessage =
  | { id: HznPacketId.AuthPing; clientTimeMs: bigint }
  | { id: HznPacketId.AuthPong; clientTimeMs: bigint; serverTimeMs: bigint }
  | { id: HznPacketId.KeepAlive }
  | { id: HznPacketId.VoiceTx; seq: number; whispering: boolean; opusData: Buffer }
  | {
      id: HznPacketId.VoiceRx;
      senderUuid: string;
      seq: number;
      kind: 0 | 1 | 2;
      whispering: boolean;
      maxDistance: number;
      opusData: Buffer;
    }
  | { id: HznPacketId.PositionUpdate; pos: Vec3; dimension: string }
  | { id: HznPacketId.StateSync; muted: boolean; disabled: boolean; jsonPeers?: string }
  | { id: HznPacketId.GroupCmd; op: number; jsonPayload: string }
  | { id: HznPacketId.GroupEvent; jsonPayload: string };

export function encodeHznInner(msg: HznInnerMessage): Buffer {
  const w = new ByteWriter().writeByte(msg.id);
  switch (msg.id) {
    case HznPacketId.AuthPing:
      w.writeInt64(msg.clientTimeMs);
      break;
    case HznPacketId.AuthPong:
      w.writeInt64(msg.clientTimeMs).writeInt64(msg.serverTimeMs);
      break;
    case HznPacketId.KeepAlive:
      break;
    case HznPacketId.VoiceTx:
      w.writeUInt32(msg.seq)
        .writeByte(msg.whispering ? 1 : 0)
        .writeByteArray(msg.opusData);
      break;
    case HznPacketId.VoiceRx:
      w.writeUuid(msg.senderUuid)
        .writeUInt32(msg.seq)
        .writeByte(msg.kind)
        .writeByte(msg.whispering ? 1 : 0)
        .writeFloat(msg.maxDistance)
        .writeByteArray(msg.opusData);
      break;
    case HznPacketId.PositionUpdate:
      w.writeDouble(msg.pos.x)
        .writeDouble(msg.pos.y)
        .writeDouble(msg.pos.z)
        .writeString(msg.dimension, 128);
      break;
    case HznPacketId.StateSync:
      w.writeByte((msg.muted ? 1 : 0) | (msg.disabled ? 2 : 0));
      if (msg.jsonPeers !== undefined) {
        w.writeString(msg.jsonPeers, 32767);
      }
      break;
    case HznPacketId.GroupCmd:
      w.writeByte(msg.op).writeString(msg.jsonPayload, 4096);
      break;
    case HznPacketId.GroupEvent:
      w.writeString(msg.jsonPayload, 32767);
      break;
  }
  return w.toBuffer();
}

export function decodeHznInner(buf: Buffer): HznInnerMessage {
  const r = new ByteReader(buf);
  const id = r.readByte();
  switch (id) {
    case HznPacketId.AuthPing:
      return { id: HznPacketId.AuthPing, clientTimeMs: r.readInt64() };
    case HznPacketId.AuthPong:
      return {
        id: HznPacketId.AuthPong,
        clientTimeMs: r.readInt64(),
        serverTimeMs: r.readInt64(),
      };
    case HznPacketId.KeepAlive:
      return { id: HznPacketId.KeepAlive };
    case HznPacketId.VoiceTx:
      return {
        id: HznPacketId.VoiceTx,
        seq: r.readUInt32(),
        whispering: (r.readByte() & 1) !== 0,
        opusData: r.readByteArray(1275),
      };
    case HznPacketId.VoiceRx: {
      const senderUuid = r.readUuid();
      const seq = r.readUInt32();
      const kindRaw = r.readByte();
      const kind = kindRaw === 1 ? 1 : kindRaw === 2 ? 2 : 0;
      const whispering = (r.readByte() & 1) !== 0;
      const maxDistance = r.readFloat();
      const opusData = r.readByteArray(1275);
      return {
        id: HznPacketId.VoiceRx,
        senderUuid,
        seq,
        kind,
        whispering,
        maxDistance,
        opusData,
      };
    }
    case HznPacketId.PositionUpdate:
      return {
        id: HznPacketId.PositionUpdate,
        pos: { x: r.readDouble(), y: r.readDouble(), z: r.readDouble() },
        dimension: r.readString(128),
      };
    case HznPacketId.StateSync: {
      const flags = r.readByte();
      const jsonPeers = r.remaining > 0 ? r.readString(32767) : undefined;
      return {
        id: HznPacketId.StateSync,
        muted: (flags & 1) !== 0,
        disabled: (flags & 2) !== 0,
        jsonPeers,
      };
    }
    case HznPacketId.GroupCmd:
      return {
        id: HznPacketId.GroupCmd,
        op: r.readByte(),
        jsonPayload: r.readString(4096),
      };
    case HznPacketId.GroupEvent:
      return {
        id: HznPacketId.GroupEvent,
        jsonPayload: r.readString(32767),
      };
    default:
      throw new Error(`Unknown HZN1 packet id: 0x${id.toString(16)}`);
  }
}
