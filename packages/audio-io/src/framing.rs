//! Framed binary stdio protocol and linear sample-rate / channel converters for `hzn-audio-io`.
//! Pure Rust with zero audio-device dependency so CI unit tests run headlessly.

pub const TARGET_SAMPLE_RATE: u32 = 48_000;
pub const CAPTURE_FRAME_SAMPLES: usize = 960; // 20 ms mono @ 48 kHz
pub const PLAYBACK_FRAME_SAMPLES: usize = 960 * 2; // 20 ms stereo interleaved @ 48 kHz

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum FrameType {
    /// Helper -> Companion: 960 mono i16 LE samples (1920 bytes)
    CapturePcm = 0x01,
    /// Companion -> Helper: 960 stereo interleaved i16 LE frames (3840 bytes)
    PlaybackPcm = 0x02,
    /// Companion -> Helper: UTF-8 JSON command or control ping
    Control = 0x03,
    /// Helper -> Companion: UTF-8 log/status line
    Status = 0x04,
}

impl FrameType {
    pub fn from_byte(b: u8) -> Option<Self> {
        match b {
            0x01 => Some(Self::CapturePcm),
            0x02 => Some(Self::PlaybackPcm),
            0x03 => Some(Self::Control),
            0x04 => Some(Self::Status),
            _ => None,
        }
    }
}

pub fn encode_frame(kind: FrameType, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + payload.len());
    out.push(kind as u8);
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(payload);
    out
}

pub fn decode_frame(buf: &[u8]) -> Option<(FrameType, &[u8], usize)> {
    if buf.len() < 5 {
        return None;
    }
    let kind = FrameType::from_byte(buf[0])?;
    let len = u32::from_le_bytes([buf[1], buf[2], buf[3], buf[4]]) as usize;
    if len > 1_048_576 || buf.len() < 5 + len {
        return None;
    }
    Some((kind, &buf[5..5 + len], 5 + len))
}

pub fn i16_slice_to_le_bytes(samples: &[i16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(samples.len() * 2);
    for &s in samples {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

pub fn le_bytes_to_i16_vec(bytes: &[u8]) -> Vec<i16> {
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for chunk in bytes.chunks_exact(2) {
        out.push(i16::from_le_bytes([chunk[0], chunk[1]]));
    }
    out
}

/// Converts interleaved multi-channel f32 samples at `src_rate` into 48 kHz mono i16 samples.
pub fn downsample_to_mono_48k(input: &[f32], channels: usize, src_rate: u32) -> Vec<i16> {
    if channels == 0 || input.is_empty() || src_rate == 0 {
        return Vec::new();
    }
    let frame_count = input.len() / channels;
    if frame_count == 0 {
        return Vec::new();
    }

    let mut mono = Vec::with_capacity(frame_count);
    for frame in input.chunks_exact(channels) {
        let sum: f32 = frame.iter().copied().sum();
        mono.push(sum / channels as f32);
    }

    let resampled_len = ((frame_count as u64 * u64::from(TARGET_SAMPLE_RATE)) / u64::from(src_rate))
        .max(1) as usize;
    let mut out = Vec::with_capacity(resampled_len);
    for i in 0..resampled_len {
        let src_pos = (i as f64) * (f64::from(src_rate) / f64::from(TARGET_SAMPLE_RATE));
        let idx = (src_pos.floor() as usize).min(frame_count - 1);
        let frac = (src_pos - idx as f64) as f32;
        let a = mono[idx];
        let b = mono[(idx + 1).min(frame_count - 1)];
        let sample = (a + (b - a) * frac).clamp(-1.0, 1.0);
        out.push((sample * 32767.0) as i16);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_round_trip() {
        let samples = vec![100_i16, -200, 32767, -32768];
        let payload = i16_slice_to_le_bytes(&samples);
        let encoded = encode_frame(FrameType::CapturePcm, &payload);
        let (kind, decoded_payload, consumed) = decode_frame(&encoded).unwrap();
        assert_eq!(kind, FrameType::CapturePcm);
        assert_eq!(consumed, encoded.len());
        assert_eq!(le_bytes_to_i16_vec(decoded_payload), samples);
    }

    #[test]
    fn control_frame_and_decode_edge_cases() {
        let ctrl = encode_frame(FrameType::Control, b"clear");
        let (kind, payload, consumed) = decode_frame(&ctrl).unwrap();
        assert_eq!(kind, FrameType::Control);
        assert_eq!(payload, b"clear");
        assert_eq!(consumed, ctrl.len());

        // Truncated header / payload returns None
        assert!(decode_frame(&ctrl[..4]).is_none());
        assert!(decode_frame(&ctrl[..ctrl.len() - 1]).is_none());

        // Invalid frame tag returns None
        let mut bad = ctrl.clone();
        bad[0] = 0xff;
        assert!(decode_frame(&bad).is_none());

        // Status variant round-trip
        let status = encode_frame(FrameType::Status, b"ok");
        assert_eq!(decode_frame(&status).unwrap().0, FrameType::Status);
    }

    #[test]
    fn resamples_44100_stereo_to_48k_mono() {
        // 441 stereo frames (10 ms @ 44.1 kHz) -> ~480 mono frames @ 48 kHz
        let input = vec![0.5_f32; 441 * 2];
        let out = downsample_to_mono_48k(&input, 2, 44_100);
        assert!((out.len() as isize - 480).abs() <= 1);
        assert!((out[0] - 16383).abs() <= 2);
    }
}
