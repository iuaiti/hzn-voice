//! Binary wire reader/writer and UUID helpers matching Minecraft & Simple Voice Chat codecs.

pub struct ByteReader<'a> {
    buf: &'a [u8],
    offset: usize,
}

impl<'a> ByteReader<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Self { buf, offset: 0 }
    }

    pub fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.offset)
    }

    pub fn read_u8(&mut self) -> Result<u8, String> {
        let b = *self
            .buf
            .get(self.offset)
            .ok_or_else(|| "Unexpected EOF reading u8".to_owned())?;
        self.offset += 1;
        Ok(b)
    }

    pub fn read_bool(&mut self) -> Result<bool, String> {
        Ok(self.read_u8()? != 0)
    }

    pub fn read_i16(&mut self) -> Result<i16, String> {
        let bytes = self.read_fixed::<2>()?;
        Ok(i16::from_be_bytes(bytes))
    }

    pub fn read_i32(&mut self) -> Result<i32, String> {
        let bytes = self.read_fixed::<4>()?;
        Ok(i32::from_be_bytes(bytes))
    }

    pub fn read_i64(&mut self) -> Result<i64, String> {
        let bytes = self.read_fixed::<8>()?;
        Ok(i64::from_be_bytes(bytes))
    }

    pub fn read_f32(&mut self) -> Result<f32, String> {
        let bytes = self.read_fixed::<4>()?;
        Ok(f32::from_be_bytes(bytes))
    }

    pub fn read_f64(&mut self) -> Result<f64, String> {
        let bytes = self.read_fixed::<8>()?;
        Ok(f64::from_be_bytes(bytes))
    }

    pub fn read_varint(&mut self) -> Result<i32, String> {
        let mut value = 0i32;
        let mut shift = 0u32;
        loop {
            let byte = self.read_u8()?;
            value |= i32::from(byte & 0x7F) << shift;
            if (byte & 0x80) == 0 {
                return Ok(value);
            }
            shift += 7;
            if shift >= 32 {
                return Err("VarInt too long".to_owned());
            }
        }
    }

    pub fn read_fixed<const N: usize>(&mut self) -> Result<[u8; N], String> {
        if self.remaining() < N {
            return Err(format!(
                "Unexpected EOF reading {N} bytes (remaining={})",
                self.remaining()
            ));
        }
        let mut out = [0u8; N];
        out.copy_from_slice(&self.buf[self.offset..self.offset + N]);
        self.offset += N;
        Ok(out)
    }

    pub fn read_bytes(&mut self, len: usize) -> Result<Vec<u8>, String> {
        if self.remaining() < len {
            return Err(format!(
                "Unexpected EOF reading {len} bytes (remaining={})",
                self.remaining()
            ));
        }
        let out = self.buf[self.offset..self.offset + len].to_vec();
        self.offset += len;
        Ok(out)
    }

    pub fn read_remaining(&mut self) -> Vec<u8> {
        let out = self.buf[self.offset..].to_vec();
        self.offset = self.buf.len();
        out
    }

    pub fn read_byte_array(&mut self, max_length: usize) -> Result<Vec<u8>, String> {
        let len = self.read_varint()?;
        if len < 0 || (len as usize) > max_length {
            return Err(format!("ByteArray length {len} out of bounds (max={max_length})"));
        }
        self.read_bytes(len as usize)
    }

    pub fn read_string(&mut self, max_chars: usize) -> Result<String, String> {
        let byte_len = self.read_varint()?;
        let max_bytes = max_chars.saturating_mul(3);
        if byte_len < 0 || (byte_len as usize) > max_bytes {
            return Err(format!(
                "String byte length {byte_len} out of bounds (max={max_bytes})"
            ));
        }
        let raw = self.read_bytes(byte_len as usize)?;
        let s = String::from_utf8(raw).map_err(|e| format!("Invalid UTF-8 string: {e}"))?;
        if s.chars().count() > max_chars {
            return Err(format!("String exceeds {max_chars} chars"));
        }
        Ok(s)
    }

    pub fn read_uuid(&mut self) -> Result<u128, String> {
        let bytes = self.read_fixed::<16>()?;
        Ok(u128::from_be_bytes(bytes))
    }
}

#[derive(Default)]
pub struct ByteWriter {
    buf: Vec<u8>,
}

impl ByteWriter {
    pub fn with_capacity(cap: usize) -> Self {
        Self {
            buf: Vec::with_capacity(cap),
        }
    }

    pub fn write_u8(mut self, val: u8) -> Self {
        self.buf.push(val);
        self
    }

    pub fn write_bool(self, val: bool) -> Self {
        self.write_u8(u8::from(val))
    }

    pub fn write_i16(mut self, val: i16) -> Self {
        self.buf.extend_from_slice(&val.to_be_bytes());
        self
    }

    pub fn write_i32(mut self, val: i32) -> Self {
        self.buf.extend_from_slice(&val.to_be_bytes());
        self
    }

    pub fn write_i64(mut self, val: i64) -> Self {
        self.buf.extend_from_slice(&val.to_be_bytes());
        self
    }

    pub fn write_f32(mut self, val: f32) -> Self {
        self.buf.extend_from_slice(&val.to_be_bytes());
        self
    }

    pub fn write_f64(mut self, val: f64) -> Self {
        self.buf.extend_from_slice(&val.to_be_bytes());
        self
    }

    pub fn write_varint(mut self, val: i32) -> Self {
        let mut v = val as u32;
        loop {
            let byte = (v & 0x7F) as u8;
            v >>= 7;
            if v == 0 {
                self.buf.push(byte);
                break;
            }
            self.buf.push(byte | 0x80);
        }
        self
    }

    pub fn write_bytes(mut self, data: &[u8]) -> Self {
        self.buf.extend_from_slice(data);
        self
    }

    pub fn write_byte_array(self, data: &[u8]) -> Self {
        self.write_varint(data.len() as i32).write_bytes(data)
    }

    pub fn write_string(self, s: &str, max_chars: usize) -> Result<Self, String> {
        let char_len = s.chars().count();
        if char_len > max_chars {
            return Err(format!("String exceeds {max_chars} chars (got {char_len})"));
        }
        let bytes = s.as_bytes();
        if bytes.len() > max_chars.saturating_mul(3) {
            return Err("Encoded string exceeds byte limit".to_owned());
        }
        Ok(self.write_varint(bytes.len() as i32).write_bytes(bytes))
    }

    pub fn write_uuid(mut self, uuid: u128) -> Self {
        self.buf.extend_from_slice(&uuid.to_be_bytes());
        self
    }

    pub fn into_vec(self) -> Vec<u8> {
        self.buf
    }
}

/// Encodes a `minecraft:custom_payload` serverbound body: VarInt string length + UTF-8 channel + data bytes.
pub fn encode_custom_payload_body(channel: &str, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(channel.len() + data.len() + 5);
    let mut v = channel.len() as u32;
    loop {
        let byte = (v & 0x7F) as u8;
        v >>= 7;
        if v == 0 {
            out.push(byte);
            break;
        }
        out.push(byte | 0x80);
    }
    out.extend_from_slice(channel.as_bytes());
    out.extend_from_slice(data);
    out
}

pub fn format_uuid(uuid: u128) -> String {
    let b = uuid.to_be_bytes();
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
    )
}

#[cfg(test)]
pub fn parse_uuid(s: &str) -> Option<u128> {
    let hex: String = s.chars().filter(|&c| c != '-').collect();
    if hex.len() != 32 {
        return None;
    }
    u128::from_str_radix(&hex, 16).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_primitives_round_trip() {
        let uuid = 0x1111_1111_2222_4333_8444_5555_5555_5555_u128;
        let encoded = ByteWriter::default()
            .write_varint(300)
            .write_string("hello-hzn", 32)
            .unwrap()
            .write_uuid(uuid)
            .write_byte_array(&[1, 2, 3, 4])
            .write_i64(-42)
            .write_f32(48.5)
            .write_f64(-123.25)
            .write_bool(true)
            .into_vec();

        let mut r = ByteReader::new(&encoded);
        assert_eq!(r.read_varint().unwrap(), 300);
        assert_eq!(r.read_string(32).unwrap(), "hello-hzn");
        assert_eq!(r.read_uuid().unwrap(), uuid);
        assert_eq!(r.read_byte_array(16).unwrap(), vec![1, 2, 3, 4]);
        assert_eq!(r.read_i64().unwrap(), -42);
        assert_eq!(r.read_f32().unwrap(), 48.5);
        assert_eq!(r.read_f64().unwrap(), -123.25);
        assert!(r.read_bool().unwrap());
        assert_eq!(r.remaining(), 0);
    }

    #[test]
    fn custom_payload_body_encodes_channel() {
        let body = encode_custom_payload_body("voicechat:request_secret", &[0, 0, 0, 21]);
        assert_eq!(body[0], 24);
        assert_eq!(&body[1..25], b"voicechat:request_secret");
        assert_eq!(&body[25..], &[0, 0, 0, 21]);
    }

    #[test]
    fn uuid_format_and_parse_round_trip() {
        let s = "12345678-9abc-4def-8123-456789abcdef";
        let u = parse_uuid(s).unwrap();
        assert_eq!(format_uuid(u), s);
    }
}
