/**
 * Minecraft-compatible big-endian binary reader/writer (`FriendlyByteBuf` layout).
 * Clean-room implementation for Horizon Voice.
 */

const UUID_HEX_RE = /^[0-9a-f]{32}$/i;

export function normalizeUuid(uuid: string): string {
  const hex = uuid.replace(/-/g, '').toLowerCase();
  if (!UUID_HEX_RE.test(hex)) {
    throw new Error(`Invalid UUID: ${uuid}`);
  }
  return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20, 32)}`;
}

export function uuidToBytes(uuid: string): Buffer {
  const hex = uuid.replace(/-/g, '');
  if (!UUID_HEX_RE.test(hex)) {
    throw new Error(`Invalid UUID: ${uuid}`);
  }
  return Buffer.from(hex, 'hex');
}

export function bytesToUuid(bytes: Uint8Array, offset = 0): string {
  if (bytes.length - offset < 16) {
    throw new RangeError('Not enough bytes for UUID');
  }
  const hex = Buffer.from(bytes.subarray(offset, offset + 16)).toString('hex');
  return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20, 32)}`;
}

export function encodeVarInt(value: number): Buffer {
  let v = value >>> 0;
  const out: number[] = [];
  while (true) {
    const byte = v & 0x7f;
    v >>>= 7;
    if (v === 0) {
      out.push(byte);
      break;
    }
    out.push(byte | 0x80);
  }
  return Buffer.from(out);
}

export function decodeVarInt(buf: Uint8Array, offset = 0): { value: number; bytesRead: number } {
  let numRead = 0;
  let result = 0;
  let read: number;
  do {
    if (offset + numRead >= buf.length) {
      throw new RangeError('Unexpected end of buffer while reading VarInt');
    }
    read = buf[offset + numRead]!;
    const value = read & 0x7f;
    result |= value << (7 * numRead);
    numRead++;
    if (numRead > 5) {
      throw new RangeError('VarInt is too big (>5 bytes)');
    }
  } while ((read & 0x80) !== 0);
  // Convert to signed 32-bit int matching Minecraft/Java VarInt semantics.
  return { value: result | 0, bytesRead: numRead };
}

export class ByteWriter {
  private chunks: Buffer[] = [];
  private byteLen = 0;

  get length(): number {
    return this.byteLen;
  }

  writeBytes(data: Uint8Array): this {
    const buf = Buffer.from(data);
    this.chunks.push(buf);
    this.byteLen += buf.length;
    return this;
  }

  writeByte(value: number): this {
    const buf = Buffer.allocUnsafe(1);
    buf.writeUInt8(value & 0xff, 0);
    this.chunks.push(buf);
    this.byteLen += 1;
    return this;
  }

  writeBoolean(value: boolean): this {
    return this.writeByte(value ? 1 : 0);
  }

  writeInt16(value: number): this {
    const buf = Buffer.allocUnsafe(2);
    buf.writeInt16BE(value, 0);
    this.chunks.push(buf);
    this.byteLen += 2;
    return this;
  }

  writeUInt16(value: number): this {
    const buf = Buffer.allocUnsafe(2);
    buf.writeUInt16BE(value, 0);
    this.chunks.push(buf);
    this.byteLen += 2;
    return this;
  }

  writeInt32(value: number): this {
    const buf = Buffer.allocUnsafe(4);
    buf.writeInt32BE(value, 0);
    this.chunks.push(buf);
    this.byteLen += 4;
    return this;
  }

  writeUInt32(value: number): this {
    const buf = Buffer.allocUnsafe(4);
    buf.writeUInt32BE(value >>> 0, 0);
    this.chunks.push(buf);
    this.byteLen += 4;
    return this;
  }

  writeInt64(value: bigint): this {
    const buf = Buffer.allocUnsafe(8);
    buf.writeBigInt64BE(value, 0);
    this.chunks.push(buf);
    this.byteLen += 8;
    return this;
  }

  writeUInt64(value: bigint): this {
    const buf = Buffer.allocUnsafe(8);
    buf.writeBigUInt64BE(value, 0);
    this.chunks.push(buf);
    this.byteLen += 8;
    return this;
  }

  writeFloat(value: number): this {
    const buf = Buffer.allocUnsafe(4);
    buf.writeFloatBE(value, 0);
    this.chunks.push(buf);
    this.byteLen += 4;
    return this;
  }

  writeDouble(value: number): this {
    const buf = Buffer.allocUnsafe(8);
    buf.writeDoubleBE(value, 0);
    this.chunks.push(buf);
    this.byteLen += 8;
    return this;
  }

  writeVarInt(value: number): this {
    return this.writeBytes(encodeVarInt(value));
  }

  writeUuid(uuid: string): this {
    return this.writeBytes(uuidToBytes(uuid));
  }

  writeString(value: string, maxLength = 32767): this {
    if (value.length > maxLength) {
      throw new RangeError(`String exceeds maxLength (${value.length} > ${maxLength})`);
    }
    const utf8 = Buffer.from(value, 'utf8');
    const maxBytes = maxLength * 3;
    if (utf8.length > maxBytes) {
      throw new RangeError(`Encoded UTF-8 exceeds limit (${utf8.length} > ${maxBytes})`);
    }
    this.writeVarInt(utf8.length);
    return this.writeBytes(utf8);
  }

  writeByteArray(data: Uint8Array): this {
    this.writeVarInt(data.length);
    return this.writeBytes(data);
  }

  toBuffer(): Buffer {
    return Buffer.concat(this.chunks, this.byteLen);
  }
}

export class ByteReader {
  private offset = 0;

  constructor(private readonly buf: Buffer) {}

  get position(): number {
    return this.offset;
  }

  get remaining(): number {
    return this.buf.length - this.offset;
  }

  private ensure(n: number): void {
    if (n < 0 || this.remaining < n) {
      throw new RangeError(`Buffer underflow: need ${n} bytes, have ${this.remaining}`);
    }
  }

  readByte(): number {
    this.ensure(1);
    return this.buf.readUInt8(this.offset++);
  }

  readSignedByte(): number {
    this.ensure(1);
    return this.buf.readInt8(this.offset++);
  }

  readBoolean(): boolean {
    return this.readByte() !== 0;
  }

  readInt16(): number {
    this.ensure(2);
    const val = this.buf.readInt16BE(this.offset);
    this.offset += 2;
    return val;
  }

  readUInt16(): number {
    this.ensure(2);
    const val = this.buf.readUInt16BE(this.offset);
    this.offset += 2;
    return val;
  }

  readInt32(): number {
    this.ensure(4);
    const val = this.buf.readInt32BE(this.offset);
    this.offset += 4;
    return val;
  }

  readUInt32(): number {
    this.ensure(4);
    const val = this.buf.readUInt32BE(this.offset);
    this.offset += 4;
    return val;
  }

  readInt64(): bigint {
    this.ensure(8);
    const val = this.buf.readBigInt64BE(this.offset);
    this.offset += 8;
    return val;
  }

  readUInt64(): bigint {
    this.ensure(8);
    const val = this.buf.readBigUInt64BE(this.offset);
    this.offset += 8;
    return val;
  }

  readFloat(): number {
    this.ensure(4);
    const val = this.buf.readFloatBE(this.offset);
    this.offset += 4;
    return val;
  }

  readDouble(): number {
    this.ensure(8);
    const val = this.buf.readDoubleBE(this.offset);
    this.offset += 8;
    return val;
  }

  readVarInt(): number {
    const { value, bytesRead } = decodeVarInt(this.buf, this.offset);
    this.offset += bytesRead;
    return value;
  }

  readFixedBytes(length: number): Buffer {
    this.ensure(length);
    const slice = this.buf.subarray(this.offset, this.offset + length);
    this.offset += length;
    return Buffer.from(slice);
  }

  readRemaining(): Buffer {
    const slice = this.buf.subarray(this.offset);
    this.offset = this.buf.length;
    return Buffer.from(slice);
  }

  readUuid(): string {
    this.ensure(16);
    const id = bytesToUuid(this.buf, this.offset);
    this.offset += 16;
    return id;
  }

  readString(maxLength = 32767): string {
    const byteLength = this.readVarInt();
    if (byteLength < 0 || byteLength > maxLength * 3) {
      throw new RangeError(`String byte length out of bounds: ${byteLength}`);
    }
    const raw = this.readFixedBytes(byteLength);
    const str = raw.toString('utf8');
    if (str.length > maxLength) {
      throw new RangeError(`Decoded string exceeds maxLength (${str.length} > ${maxLength})`);
    }
    return str;
  }

  readByteArray(maxLength = 1048576): Buffer {
    const length = this.readVarInt();
    if (length < 0 || length > maxLength) {
      throw new RangeError(`ByteArray length out of bounds: ${length}`);
    }
    return this.readFixedBytes(length);
  }
}
