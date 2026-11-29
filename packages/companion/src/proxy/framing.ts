import zlib from 'node:zlib';
import { decodeVarInt, encodeVarInt } from '@hzn-voice/protocol-common';

export interface DecodedMcFrame {
  /** Exact wire bytes including packet length prefix (for zero-overhead forwarding). */
  rawFrame: Buffer;
  packetId: number;
  body: Buffer;
}

/**
 * Incremental Minecraft TCP packet framer supporting optional zlib compression.
 * Parses one frame per `nextFrame()` call so state transitions (`login_compression`,
 * `login.hello` raw passthrough) take effect before subsequent coalesced frames.
 */
export class McPacketFramer {
  private buffer: Buffer = Buffer.alloc(0);
  private compressionThreshold = -1;

  setCompressionThreshold(threshold: number): void {
    this.compressionThreshold = threshold;
  }

  getCompressionThreshold(): number {
    return this.compressionThreshold;
  }

  append(chunk: Buffer): void {
    this.buffer = this.buffer.length === 0 ? chunk : Buffer.concat([this.buffer, chunk]);
  }

  nextFrame(): DecodedMcFrame | null {
    if (this.buffer.length === 0) {
      return null;
    }

    let lenResult: { value: number; bytesRead: number };
    try {
      lenResult = decodeVarInt(this.buffer, 0);
    } catch {
      if (this.buffer.length >= 5) {
        throw new Error('Malformed VarInt packet length prefix');
      }
      return null;
    }

    const packetLen = lenResult.value;
    if (packetLen < 0 || packetLen > 8 * 1024 * 1024) {
      throw new Error(`Invalid packet length: ${packetLen}`);
    }

    const totalLen = lenResult.bytesRead + packetLen;
    if (this.buffer.length < totalLen) {
      return null;
    }

    const rawFrame = Buffer.from(this.buffer.subarray(0, totalLen));
    let payload = this.buffer.subarray(lenResult.bytesRead, totalLen);
    this.buffer = this.buffer.subarray(totalLen);

    if (this.compressionThreshold >= 0) {
      const dataLen = decodeVarInt(payload, 0);
      const compressedOrRaw = payload.subarray(dataLen.bytesRead);
      if (dataLen.value === 0) {
        payload = compressedOrRaw;
      } else {
        payload = zlib.inflateSync(compressedOrRaw);
        if (payload.length !== dataLen.value) {
          throw new Error(
            `Decompressed size mismatch: expected ${dataLen.value}, got ${payload.length}`,
          );
        }
      }
    }

    const idRes = decodeVarInt(payload, 0);
    const body = Buffer.from(payload.subarray(idRes.bytesRead));
    return { rawFrame, packetId: idRes.value, body };
  }

  drainUnparsed(): Buffer {
    const rest = this.buffer;
    this.buffer = Buffer.alloc(0);
    return rest;
  }
}

export function encodeMcPacket(
  packetId: number,
  body: Uint8Array,
  compressionThreshold = -1,
): Buffer {
  const inner = Buffer.concat([encodeVarInt(packetId), Buffer.from(body)]);

  if (compressionThreshold < 0) {
    return Buffer.concat([encodeVarInt(inner.length), inner]);
  }

  if (inner.length >= compressionThreshold) {
    const compressed = zlib.deflateSync(inner);
    const dataLenPrefix = encodeVarInt(inner.length);
    const payloadLen = dataLenPrefix.length + compressed.length;
    return Buffer.concat([encodeVarInt(payloadLen), dataLenPrefix, compressed]);
  }

  const zeroPrefix = encodeVarInt(0);
  return Buffer.concat([encodeVarInt(zeroPrefix.length + inner.length), zeroPrefix, inner]);
}
