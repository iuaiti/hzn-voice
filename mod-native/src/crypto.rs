//! Clean-room AES-128-GCM (NIST SP 800-38D) and AES-128-CBC (PKCS#7) over `aes::Aes128`
//! for Simple Voice Chat UDP transport.

use aes::Aes128;
use aes::cipher::{BlockDecrypt, BlockEncrypt, KeyInit, generic_array::GenericArray};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SvcCipherMode {
    Gcm,
    Cbc,
}

const GCM_IV_LEN: usize = 12;
const GCM_TAG_LEN: usize = 16;
const CBC_IV_LEN: usize = 16;

fn gf128_mul(x: u128, y: u128) -> u128 {
    // Reduction polynomial x^128 + x^7 + x^2 + x + 1 in big-endian bit order.
    const R: u128 = 0xe100_0000_0000_0000_0000_0000_0000_0000;
    let mut z = 0u128;
    let mut v = y;
    for i in 0..128 {
        if (x >> (127 - i)) & 1 != 0 {
            z ^= v;
        }
        let lsb = v & 1;
        v >>= 1;
        if lsb != 0 {
            v ^= R;
        }
    }
    z
}

fn ghash_empty_aad(h: u128, ciphertext: &[u8]) -> [u8; 16] {
    let mut y = 0u128;
    for chunk in ciphertext.chunks(16) {
        let mut block = [0u8; 16];
        block[..chunk.len()].copy_from_slice(chunk);
        y = gf128_mul(y ^ u128::from_be_bytes(block), h);
    }
    let mut len_block = [0u8; 16];
    let c_bits = (ciphertext.len() as u64).saturating_mul(8);
    len_block[8..16].copy_from_slice(&c_bits.to_be_bytes());
    y = gf128_mul(y ^ u128::from_be_bytes(len_block), h);
    y.to_be_bytes()
}

fn inc32(counter: &mut [u8; 16]) {
    let n = u32::from_be_bytes([counter[12], counter[13], counter[14], counter[15]]);
    counter[12..16].copy_from_slice(&n.wrapping_add(1).to_be_bytes());
}

fn gcm_crypt_ctr(cipher: &Aes128, icb: [u8; 16], data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut cb = icb;
    for chunk in data.chunks(16) {
        let mut ks = GenericArray::from(cb);
        cipher.encrypt_block(&mut ks);
        for (i, &b) in chunk.iter().enumerate() {
            out.push(b ^ ks[i]);
        }
        inc32(&mut cb);
    }
    out
}

pub fn encrypt_aes_128_gcm_with_iv(
    key: &[u8; 16],
    iv: &[u8; GCM_IV_LEN],
    plaintext: &[u8],
) -> Vec<u8> {
    let cipher = Aes128::new(GenericArray::from_slice(key));

    let mut h_block = GenericArray::from([0u8; 16]);
    cipher.encrypt_block(&mut h_block);
    let h = u128::from_be_bytes(h_block.into());

    let mut j0 = [0u8; 16];
    j0[..12].copy_from_slice(iv);
    j0[15] = 1;

    let mut icb = j0;
    inc32(&mut icb);
    let ciphertext = gcm_crypt_ctr(&cipher, icb, plaintext);

    let s = ghash_empty_aad(h, &ciphertext);
    let mut tag_mask = GenericArray::from(j0);
    cipher.encrypt_block(&mut tag_mask);

    let mut tag = [0u8; 16];
    for i in 0..16 {
        tag[i] = s[i] ^ tag_mask[i];
    }

    let mut out = Vec::with_capacity(GCM_IV_LEN + ciphertext.len() + GCM_TAG_LEN);
    out.extend_from_slice(iv);
    out.extend_from_slice(&ciphertext);
    out.extend_from_slice(&tag);
    out
}

pub fn decrypt_aes_128_gcm(key: &[u8; 16], payload: &[u8]) -> Result<Vec<u8>, String> {
    if payload.len() < GCM_IV_LEN + GCM_TAG_LEN {
        return Err("SVC GCM payload too short".to_owned());
    }
    let iv = &payload[..GCM_IV_LEN];
    let ciphertext = &payload[GCM_IV_LEN..payload.len() - GCM_TAG_LEN];
    let received_tag = &payload[payload.len() - GCM_TAG_LEN..];

    let cipher = Aes128::new(GenericArray::from_slice(key));

    let mut h_block = GenericArray::from([0u8; 16]);
    cipher.encrypt_block(&mut h_block);
    let h = u128::from_be_bytes(h_block.into());

    let mut j0 = [0u8; 16];
    j0[..12].copy_from_slice(iv);
    j0[15] = 1;

    let s = ghash_empty_aad(h, ciphertext);
    let mut tag_mask = GenericArray::from(j0);
    cipher.encrypt_block(&mut tag_mask);

    let mut diff = 0u8;
    for i in 0..16 {
        diff |= (s[i] ^ tag_mask[i]) ^ received_tag[i];
    }
    if diff != 0 {
        return Err("SVC GCM authentication tag mismatch".to_owned());
    }

    let mut icb = j0;
    inc32(&mut icb);
    Ok(gcm_crypt_ctr(&cipher, icb, ciphertext))
}

pub fn encrypt_aes_128_cbc_with_iv(
    key: &[u8; 16],
    iv: &[u8; CBC_IV_LEN],
    plaintext: &[u8],
) -> Vec<u8> {
    let cipher = Aes128::new(GenericArray::from_slice(key));
    let rem = plaintext.len() % 16;
    let pad_len = 16 - rem;
    let total = plaintext.len() + pad_len;

    let mut out = Vec::with_capacity(CBC_IV_LEN + total);
    out.extend_from_slice(iv);

    let mut prev = *iv;
    for offset in (0..total).step_by(16) {
        let mut block = [0u8; 16];
        for i in 0..16 {
            let idx = offset + i;
            let p = if idx < plaintext.len() {
                plaintext[idx]
            } else {
                pad_len as u8
            };
            block[i] = p ^ prev[i];
        }
        let mut ga = GenericArray::from(block);
        cipher.encrypt_block(&mut ga);
        let enc: [u8; 16] = ga.into();
        out.extend_from_slice(&enc);
        prev = enc;
    }
    out
}

pub fn decrypt_aes_128_cbc(key: &[u8; 16], payload: &[u8]) -> Result<Vec<u8>, String> {
    if payload.len() <= CBC_IV_LEN || !payload.len().is_multiple_of(16) {
        return Err("SVC CBC payload invalid length".to_owned());
    }
    let cipher = Aes128::new(GenericArray::from_slice(key));
    let mut prev = [0u8; 16];
    prev.copy_from_slice(&payload[..CBC_IV_LEN]);

    let body = &payload[CBC_IV_LEN..];
    let mut out = Vec::with_capacity(body.len());
    for chunk in body.chunks_exact(16) {
        let mut ga = *GenericArray::from_slice(chunk);
        cipher.decrypt_block(&mut ga);
        for i in 0..16 {
            out.push(ga[i] ^ prev[i]);
        }
        prev.copy_from_slice(chunk);
    }

    let pad = *out.last().ok_or_else(|| "Empty CBC plaintext".to_owned())? as usize;
    if pad == 0 || pad > 16 || pad > out.len() {
        return Err("Invalid PKCS#7 padding length".to_owned());
    }
    let split = out.len() - pad;
    if out[split..].iter().any(|&b| usize::from(b) != pad) {
        return Err("Invalid PKCS#7 padding bytes".to_owned());
    }
    out.truncate(split);
    Ok(out)
}

pub fn encrypt_svc_payload(
    secret: &[u8; 16],
    plaintext: &[u8],
    mode: SvcCipherMode,
) -> Result<Vec<u8>, String> {
    match mode {
        SvcCipherMode::Gcm => {
            let mut iv = [0u8; GCM_IV_LEN];
            getrandom::fill(&mut iv).map_err(|e| format!("CSPRNG failed: {e}"))?;
            Ok(encrypt_aes_128_gcm_with_iv(secret, &iv, plaintext))
        }
        SvcCipherMode::Cbc => {
            let mut iv = [0u8; CBC_IV_LEN];
            getrandom::fill(&mut iv).map_err(|e| format!("CSPRNG failed: {e}"))?;
            Ok(encrypt_aes_128_cbc_with_iv(secret, &iv, plaintext))
        }
    }
}

pub fn decrypt_svc_payload(
    secret: &[u8; 16],
    payload: &[u8],
    mode: SvcCipherMode,
) -> Result<Vec<u8>, String> {
    match mode {
        SvcCipherMode::Gcm => decrypt_aes_128_gcm(secret, payload),
        SvcCipherMode::Cbc => decrypt_aes_128_cbc(secret, payload),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_hex(s: &str) -> Vec<u8> {
        assert!(s.len().is_multiple_of(2));
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn nist_sp800_38d_aes128_gcm_test_vectors() {
        // Test Case 1: zero key, zero iv, empty plaintext
        let k1 = [0u8; 16];
        let iv1 = [0u8; 12];
        let enc1 = encrypt_aes_128_gcm_with_iv(&k1, &iv1, b"");
        assert_eq!(&enc1[12..], decode_hex("58e2fccefa7e3061367f1d57a4e7455a").as_slice());
        assert_eq!(decrypt_aes_128_gcm(&k1, &enc1).unwrap(), b"");

        // Test Case 2: zero key, zero iv, 16 zero bytes
        let pt2 = [0u8; 16];
        let enc2 = encrypt_aes_128_gcm_with_iv(&k1, &iv1, &pt2);
        assert_eq!(
            &enc2[12..28],
            decode_hex("0388dace60b6a392f328c2b971b2fe78").as_slice()
        );
        assert_eq!(
            &enc2[28..44],
            decode_hex("ab6e47d42cec13bdf53a67b21257bddf").as_slice()
        );
        assert_eq!(decrypt_aes_128_gcm(&k1, &enc2).unwrap(), pt2);

        // Test Case 3: NIST multi-block vector (64-byte plaintext, no AAD)
        let k3: [u8; 16] = decode_hex("feffe9928665731c6d6a8f9467308308").try_into().unwrap();
        let iv3: [u8; 12] = decode_hex("cafebabefacedbaddecaf888").try_into().unwrap();
        let pt3 = decode_hex(
            "d9313225f88406e5a55909c5aff5269a\
             86a7a9531534f7da2e4c303d8a318a72\
             1c3c0c95956809532fcf0e2449a6b525\
             b16aedf5aa0de657ba637b391aafd255",
        );
        let expected_ct3 = decode_hex(
            "42831ec2217774244b7221b784d0d49c\
             e3aa212f2c02a4e035c17e2329aca12e\
             21d514b25466931c7d8f6a5aac84aa05\
             1ba30b396a0aac973d58e091473f5985",
        );
        let expected_tag3 = decode_hex("4d5c2af327cd64a62cf35abd2ba6fab4");
        let enc3 = encrypt_aes_128_gcm_with_iv(&k3, &iv3, &pt3);
        assert_eq!(&enc3[12..76], expected_ct3.as_slice());
        assert_eq!(&enc3[76..92], expected_tag3.as_slice());
        assert_eq!(decrypt_aes_128_gcm(&k3, &enc3).unwrap(), pt3);

        // Tamper detection
        let mut tampered = enc3.clone();
        tampered[20] ^= 0x01;
        assert!(decrypt_aes_128_gcm(&k3, &tampered).is_err());
    }

    #[test]
    fn aes128_cbc_pkcs7_round_trip_and_padding_checks() {
        let key = [0x42u8; 16];
        for len in [0usize, 1, 15, 16, 17, 31, 32, 100] {
            let pt: Vec<u8> = (0..len).map(|i| (i * 7 + 3) as u8).collect();
            let ct = encrypt_svc_payload(&key, &pt, SvcCipherMode::Cbc).unwrap();
            assert_eq!(ct.len(), 16 + ((len / 16) + 1) * 16);
            let dec = decrypt_svc_payload(&key, &ct, SvcCipherMode::Cbc).unwrap();
            assert_eq!(dec, pt);
        }

        let bad = encrypt_svc_payload(&key, b"short", SvcCipherMode::Cbc).unwrap();
        let mut corrupted = bad.clone();
        let last = corrupted.len() - 1;
        corrupted[last] ^= 0xFF;
        assert!(decrypt_svc_payload(&key, &corrupted, SvcCipherMode::Cbc).is_err());
    }
}
