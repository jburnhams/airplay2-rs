//! Pure-Rust 24-bit stereo ALAC verbatim (uncompressed escape-frame) encoder.
//!
//! `alac-encoder 0.3` hardcodes `bits_per_channel = 16` in `FormatDescription::alac`.
//! This encoder emits spec-compliant Apple Lossless (`is_uncompressed = 1`) stereo
//! 24-bit frames (bit-exact lossless) that every ALAC decoder (Apple `CoreAudio`,
//! `ALACDecoder.cpp`, `FFmpeg`, Shairport Sync) accepts.

/// Encode interleaved 24-bit signed little-endian stereo PCM (`6` bytes/frame:
/// `[L0, L1, L2, R0, R1, R2]`) into a single Apple Lossless 24-bit stereo
/// verbatim frame (`ID_CPE`, `is_uncompressed = 1`, `ID_END`).
///
/// `frames_per_packet` is the nominal ALAC frame size announced in `SETUP`
/// (`spf`, typically `352`). If the input has fewer frames than
/// `frames_per_packet`, the `partial_frame` bit is set and the exact 32-bit
/// sample count is written in the header.
pub fn encode_alac_24bit_stereo_verbatim(
    pcm_i24_le: &[u8],
    frames_per_packet: usize,
    out: &mut Vec<u8>,
) {
    let num_samples = pcm_i24_le.len() / 6;
    let partial_frame = num_samples != frames_per_packet;

    out.clear();
    // 3 (ID_CPE) + 4 (tag) + 12 (unused) + 4 (flags) + [32 if partial] + 48*N + 3 (ID_END)
    let total_bits = 23 + if partial_frame { 32 } else { 0 } + num_samples * 48 + 3;
    out.reserve(total_bits.div_ceil(8));

    let mut w = BitWriter::new(out);
    // Element tag: ID_CPE = 1 (3 bits) + element_instance_tag = 0 (4 bits)
    w.write_bits(1, 3);
    w.write_bits(0, 4);
    // 12 unused bits
    w.write_bits(0, 12);
    // 4 flags bits: bit 3 = partial_frame, bits 2..1 = bytes_shifted (0), bit 0 = 1 (uncompressed)
    let flags = (u32::from(partial_frame) << 3) | 1;
    w.write_bits(flags, 4);
    if partial_frame {
        #[allow(
            clippy::cast_possible_truncation,
            reason = "ALAC packet frame count fits in u32"
        )]
        w.write_bits(num_samples as u32, 32);
    }

    // Interleaved 24-bit big-endian samples (L then R)
    for frame in pcm_i24_le.chunks_exact(6) {
        let left = (u32::from(frame[2]) << 16) | (u32::from(frame[1]) << 8) | u32::from(frame[0]);
        let right = (u32::from(frame[5]) << 16) | (u32::from(frame[4]) << 8) | u32::from(frame[3]);
        w.write_bits(left, 24);
        w.write_bits(right, 24);
    }

    // Terminator: ID_END = 7 (3 bits)
    w.write_bits(7, 3);
    w.finish();
}

/// MSB-first bit writer backed by a `Vec<u8>`.
struct BitWriter<'a> {
    out: &'a mut Vec<u8>,
    acc: u64,
    bits: u32,
}

impl<'a> BitWriter<'a> {
    fn new(out: &'a mut Vec<u8>) -> Self {
        Self {
            out,
            acc: 0,
            bits: 0,
        }
    }

    #[inline]
    fn write_bits(&mut self, value: u32, count: u32) {
        debug_assert!(count <= 32);
        let masked = if count == 32 {
            u64::from(value)
        } else {
            u64::from(value) & ((1u64 << count) - 1)
        };
        self.acc = (self.acc << count) | masked;
        self.bits += count;
        while self.bits >= 8 {
            self.bits -= 8;
            #[allow(clippy::cast_possible_truncation, reason = "Shifted to low 8 bits")]
            let byte = (self.acc >> self.bits) as u8;
            self.out.push(byte);
        }
    }

    fn finish(mut self) {
        if self.bits > 0 {
            #[allow(clippy::cast_possible_truncation, reason = "Left-aligned into 8 bits")]
            let byte = (self.acc << (8 - self.bits)) as u8;
            self.out.push(byte);
            self.bits = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_alac_24bit_verbatim_full_frame_size_and_header() {
        let pcm = vec![0u8; 352 * 6];
        let mut out = Vec::new();
        encode_alac_24bit_stereo_verbatim(&pcm, 352, &mut out);
        // 23 + 352*48 + 3 = 16922 bits -> ceil(16922 / 8) = 2116 bytes
        assert_eq!(out.len(), 2116);
        // First byte: ID_CPE(001) + tag(0000) + unused_hi(0) = 0b0010_0000 = 0x20
        assert_eq!(out[0], 0x20);
        // Byte 1: 8 unused bits = 0x00
        assert_eq!(out[1], 0x00);
        // Byte 2: unused(000) + flags(0001) + sample0_msb_hi(0) = 0b0000_0010 = 0x02
        assert_eq!(out[2], 0x02);
    }

    #[test]
    fn test_alac_24bit_verbatim_partial_frame() {
        let pcm = vec![0x12u8; 10 * 6];
        let mut out = Vec::new();
        encode_alac_24bit_stereo_verbatim(&pcm, 352, &mut out);
        // 23 + 32 + 10*48 + 3 = 538 bits -> ceil(538/8) = 68 bytes
        assert_eq!(out.len(), 68);
        // Byte 2: unused(000) + flags(1001) + count_msb(0) = 0b0001_0010 = 0x12
        assert_eq!(out[2], 0x12);
    }
}
