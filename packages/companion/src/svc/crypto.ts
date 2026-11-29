import crypto from 'node:crypto';

export type SvcCipherMode = 'gcm' | 'cbc';

const GCM_IV_LEN = 12;
const GCM_TAG_LEN = 16;
const CBC_IV_LEN = 16;

/**
 * Clean-room AES-128 encryption for Simple Voice Chat UDP packets.
 * Compat v20/v21 use AES-128-GCM (12B random IV || ciphertext || 16B tag).
 * Legacy v18 uses AES-128-CBC with PKCS#7 padding (16B random IV || ciphertext).
 */
export function encryptSvcPayload(
  secret: Buffer,
  plaintext: Buffer,
  mode: SvcCipherMode = 'gcm',
): Buffer {
  if (secret.length !== 16) {
    throw new Error(`SVC secret must be 16 bytes, got ${secret.length}`);
  }

  if (mode === 'cbc') {
    const iv = crypto.randomBytes(CBC_IV_LEN);
    const cipher = crypto.createCipheriv('aes-128-cbc', secret, iv);
    const enc = Buffer.concat([cipher.update(plaintext), cipher.final()]);
    return Buffer.concat([iv, enc]);
  }

  const iv = crypto.randomBytes(GCM_IV_LEN);
  const cipher = crypto.createCipheriv('aes-128-gcm', secret, iv);
  const enc = Buffer.concat([cipher.update(plaintext), cipher.final()]);
  const tag = cipher.getAuthTag();
  return Buffer.concat([iv, enc, tag]);
}

export function decryptSvcPayload(
  secret: Buffer,
  payload: Buffer,
  mode: SvcCipherMode = 'gcm',
): Buffer {
  if (secret.length !== 16) {
    throw new Error(`SVC secret must be 16 bytes, got ${secret.length}`);
  }

  if (mode === 'cbc') {
    if (payload.length <= CBC_IV_LEN) {
      throw new RangeError('SVC CBC payload too short');
    }
    const iv = payload.subarray(0, CBC_IV_LEN);
    const ciphertext = payload.subarray(CBC_IV_LEN);
    const decipher = crypto.createDecipheriv('aes-128-cbc', secret, iv);
    return Buffer.concat([decipher.update(ciphertext), decipher.final()]);
  }

  if (payload.length < GCM_IV_LEN + GCM_TAG_LEN) {
    throw new RangeError('SVC GCM payload too short');
  }
  const iv = payload.subarray(0, GCM_IV_LEN);
  const tag = payload.subarray(payload.length - GCM_TAG_LEN);
  const ciphertext = payload.subarray(GCM_IV_LEN, payload.length - GCM_TAG_LEN);
  const decipher = crypto.createDecipheriv('aes-128-gcm', secret, iv);
  decipher.setAuthTag(tag);
  return Buffer.concat([decipher.update(ciphertext), decipher.final()]);
}
