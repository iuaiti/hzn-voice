import test from 'node:test';
import assert from 'node:assert/strict';
import {
  ByteReader,
  ByteWriter,
  computeDistanceAttenuation,
  computeStereoPanGains,
  decodeVarInt,
  encodeVarInt,
  normalizeUuid,
} from '../src/index.js';

test('VarInt round-trip across boundary values', () => {
  const values = [0, 1, 127, 128, 255, 16384, 2097151, 2147483647, -1, -2147483648];
  for (const val of values) {
    const encoded = encodeVarInt(val);
    const decoded = decodeVarInt(encoded);
    assert.equal(decoded.value, val);
    assert.equal(decoded.bytesRead, encoded.length);
  }
});

test('ByteWriter and ByteReader round-trip Minecraft primitives', () => {
  const uuid = '12345678-9abc-4def-8123-456789abcdef';
  const writer = new ByteWriter()
    .writeByte(0xff)
    .writeBoolean(true)
    .writeInt16(-320)
    .writeInt32(24454)
    .writeInt64(9876543210123n)
    .writeFloat(1.5)
    .writeDouble(48.0)
    .writeUuid(uuid)
    .writeString('horizon-voice')
    .writeByteArray(Buffer.from([1, 2, 3, 4]));

  const reader = new ByteReader(writer.toBuffer());
  assert.equal(reader.readByte(), 0xff);
  assert.equal(reader.readBoolean(), true);
  assert.equal(reader.readInt16(), -320);
  assert.equal(reader.readInt32(), 24454);
  assert.equal(reader.readInt64(), 9876543210123n);
  assert.equal(reader.readFloat(), 1.5);
  assert.equal(reader.readDouble(), 48.0);
  assert.equal(reader.readUuid(), normalizeUuid(uuid));
  assert.equal(reader.readString(), 'horizon-voice');
  assert.deepEqual(reader.readByteArray(), Buffer.from([1, 2, 3, 4]));
  assert.equal(reader.remaining, 0);
});

test('Spatial attenuation and stereo panning symmetry', () => {
  const listener = { x: 0, y: 64, z: 0, yawDeg: 0 }; // facing +Z, right ear is -X, left ear is +X
  assert.equal(computeDistanceAttenuation(listener, { x: 0, y: 64, z: 0 }, 48), 1);
  assert.equal(computeDistanceAttenuation(listener, { x: 48, y: 64, z: 0 }, 48), 0);
  assert.equal(computeDistanceAttenuation(listener, { x: 60, y: 64, z: 0 }, 48), 0);

  const [lCenter, rCenter] = computeStereoPanGains(listener, { x: 0, y: 64, z: 10 });
  assert.ok(Math.abs(lCenter - rCenter) < 1e-6);
  assert.ok(Math.abs(lCenter * lCenter + rCenter * rCenter - 1) < 1e-6);

  const [lRight, rRight] = computeStereoPanGains(listener, { x: -10, y: 64, z: 0 });
  assert.ok(rRight > lRight);
  assert.ok(Math.abs(lRight * lRight + rRight * rRight - 1) < 1e-6);

  const [lLeft, rLeft] = computeStereoPanGains(listener, { x: 10, y: 64, z: 0 });
  assert.ok(lLeft > rLeft);
  assert.ok(Math.abs(lLeft - rRight) < 1e-6);
});
