//! Real-time audio codec decoder for [`crate::receiver::ap2::AirPlay2Receiver`].
//!
//! Supports all `AirPlay` 2 stereo music codecs:
//! - **PCM** (`ct = 1`): 16-bit big-endian (`L16`) and 24-bit big-endian (`L24`)
//! - **ALAC** (`ct = 2`): 16-bit and 24-bit stereo (full compressed + verbatim via `symphonia` when
//!   the `decoders` feature is enabled; pure-Rust verbatim escape-frame decoder always available)
//! - **AAC-LC** (`ct = 4`) and **AAC-ELD** (`ct = 8`) via `fdk-aac`

use fdk_aac::dec::{Decoder as FdkDecoder, Transport as FdkTransport};

/// Stateful per-stream audio decoder for an active `AirPlay` 2 session.
pub struct Ap2AudioDecoder {
    inner: DecoderKind,
}

enum DecoderKind {
    Pcm {
        bit_depth: u8,
    },
    #[cfg(feature = "decoders")]
    SymphoniaAlac {
        decoder: Box<dyn symphonia::core::codecs::Decoder>,
        frames_per_packet: usize,
    },
    #[cfg(not(feature = "decoders"))]
    VerbatimAlac {
        bit_depth: u8,
        frames_per_packet: usize,
    },
    Aac {
        decoder: FdkDecoder,
        pcm_buf: Vec<i16>,
        strip_rfc3640: bool,
    },
    Unsupported,
}

impl Ap2AudioDecoder {
    /// Construct a decoder for the negotiated `SETUP Step 2` stream parameters.
    ///
    /// - `ct`: `1` = PCM, `2` = ALAC, `4` = AAC-LC, `8` = AAC-ELD
    /// - `sample_rate`: `44100` or `48000`
    /// - `bit_depth`: `16` or `24`
    /// - `spf`: samples per frame (`352` PCM/ALAC, `1024` AAC-LC, `512` AAC-ELD)
    /// - `aac_asc`: optional `AudioSpecificConfig` bytes (from `ANNOUNCE` SDP for AAC-ELD)
    #[must_use]
    pub fn new(ct: u64, sample_rate: u32, bit_depth: u8, spf: u32, aac_asc: Option<&[u8]>) -> Self {
        let inner = match ct {
            0x1 => DecoderKind::Pcm { bit_depth },
            0x2 => Self::build_alac(sample_rate, bit_depth, spf),
            0x4 => Self::build_aac_lc(sample_rate),
            0x8 => Self::build_aac_eld(sample_rate, aac_asc),
            _ => DecoderKind::Unsupported,
        };
        Self { inner }
    }

    /// Build the 24-byte `ALACSpecificConfig` magic cookie used by Apple ALAC decoders.
    #[must_use]
    pub fn alac_magic_cookie(sample_rate: u32, bit_depth: u8, spf: u32) -> [u8; 24] {
        let mut cookie = [0u8; 24];
        cookie[0..4].copy_from_slice(&spf.to_be_bytes());
        cookie[4] = 0; // compatibleVersion
        cookie[5] = if bit_depth == 24 { 24 } else { 16 };
        cookie[6] = 40; // pb
        cookie[7] = 10; // mb
        cookie[8] = 14; // kb
        cookie[9] = 2; // numChannels (stereo)
        cookie[10..12].copy_from_slice(&255u16.to_be_bytes()); // maxRun
        // [12..16] maxFrameBytes = 0, [16..20] avgBitRate = 0
        cookie[20..24].copy_from_slice(&sample_rate.to_be_bytes());
        cookie
    }

    #[cfg(feature = "decoders")]
    fn build_alac(sample_rate: u32, bit_depth: u8, spf: u32) -> DecoderKind {
        use symphonia::core::codecs::{CODEC_TYPE_ALAC, CodecParameters, DecoderOptions};

        let cookie = Self::alac_magic_cookie(sample_rate, bit_depth, spf);
        let mut params = CodecParameters::new();
        params
            .for_codec(CODEC_TYPE_ALAC)
            .with_sample_rate(sample_rate)
            .with_bits_per_sample(if bit_depth == 24 { 24 } else { 16 })
            .with_extra_data(cookie.to_vec().into_boxed_slice());

        match symphonia::default::get_codecs().make(&params, &DecoderOptions::default()) {
            Ok(decoder) => DecoderKind::SymphoniaAlac {
                decoder,
                frames_per_packet: (spf as usize).max(1),
            },
            Err(e) => {
                tracing::warn!("Failed to initialize Symphonia ALAC decoder: {e}");
                DecoderKind::Unsupported
            }
        }
    }

    #[cfg(not(feature = "decoders"))]
    fn build_alac(_sample_rate: u32, bit_depth: u8, spf: u32) -> DecoderKind {
        DecoderKind::VerbatimAlac {
            bit_depth: if bit_depth == 24 { 24 } else { 16 },
            frames_per_packet: spf as usize,
        }
    }

    fn build_aac_lc(sample_rate: u32) -> DecoderKind {
        // ISO/IEC 14496-3 AudioSpecificConfig for AAC-LC (AOT=2), stereo (ch=2):
        //   5 bits AOT (00010) | 4 bits freq_idx | 4 bits ch (0010) | 3 bits 0
        //   44100 Hz -> freq_idx = 4 (0100) -> 0x12 0x10
        //   48000 Hz -> freq_idx = 3 (0011) -> 0x11 0x90
        let asc: [u8; 2] = if sample_rate == 48_000 {
            [0x11, 0x90]
        } else {
            [0x12, 0x10]
        };
        Self::build_fdk_decoder(&asc, 2048 * 2, false)
    }

    fn build_aac_eld(sample_rate: u32, aac_asc: Option<&[u8]>) -> DecoderKind {
        let owned_asc;
        let asc: &[u8] = if let Some(explicit) = aac_asc.filter(|b| !b.is_empty()) {
            explicit
        } else {
            // Synthesize standard AAC-ELD stereo ASC using fdk-aac encoder defaults
            owned_asc = crate::audio::AacEncoder::new(
                sample_rate,
                2,
                64_000,
                fdk_aac::enc::AudioObjectType::Mpeg4EnhancedLowDelay,
            )
            .ok()
            .and_then(|e| e.get_asc());
            match owned_asc.as_deref() {
                Some(b) if !b.is_empty() => b,
                _ => return DecoderKind::Unsupported,
            }
        };
        Self::build_fdk_decoder(asc, 1024 * 2, true)
    }

    fn build_fdk_decoder(asc: &[u8], pcm_capacity: usize, strip_rfc3640: bool) -> DecoderKind {
        let mut decoder = FdkDecoder::new(FdkTransport::Raw);
        if let Err(e) = decoder.config_raw(asc) {
            tracing::warn!(
                "Failed to configure fdk-aac decoder with ASC {:02X?}: {e:?}",
                asc
            );
            return DecoderKind::Unsupported;
        }
        DecoderKind::Aac {
            decoder,
            pcm_buf: vec![0i16; pcm_capacity],
            strip_rfc3640,
        }
    }

    /// Decode one decrypted RTP audio payload into interleaved stereo `i16` PCM samples.
    ///
    /// Returns `None` if the codec is unsupported or the packet is malformed/empty.
    pub fn decode(&mut self, payload: &[u8]) -> Option<Vec<i16>> {
        if payload.is_empty() {
            return None;
        }
        match &mut self.inner {
            DecoderKind::Pcm { bit_depth } => {
                let samples: Vec<i16> = if *bit_depth == 24 {
                    payload
                        .chunks_exact(3)
                        .map(|b| i16::from_be_bytes([b[0], b[1]]))
                        .collect()
                } else {
                    payload
                        .chunks_exact(2)
                        .map(|b| i16::from_be_bytes([b[0], b[1]]))
                        .collect()
                };
                if samples.is_empty() {
                    None
                } else {
                    Some(samples)
                }
            }
            #[cfg(feature = "decoders")]
            DecoderKind::SymphoniaAlac {
                decoder,
                frames_per_packet,
            } => decode_symphonia_alac(decoder.as_mut(), payload, *frames_per_packet),
            #[cfg(not(feature = "decoders"))]
            DecoderKind::VerbatimAlac {
                bit_depth,
                frames_per_packet,
            } => decode_alac_verbatim(payload, *bit_depth, *frames_per_packet),
            DecoderKind::Aac {
                decoder,
                pcm_buf,
                strip_rfc3640,
            } => {
                let raw = if *strip_rfc3640 {
                    strip_rfc3640_au_header(payload)
                } else {
                    payload
                };
                decode_fdk_aac(decoder, pcm_buf, raw)
            }
            DecoderKind::Unsupported => None,
        }
    }
}

#[cfg(feature = "decoders")]
fn decode_symphonia_alac(
    decoder: &mut dyn symphonia::core::codecs::Decoder,
    payload: &[u8],
    frames_per_packet: usize,
) -> Option<Vec<i16>> {
    use symphonia::core::audio::{AudioBufferRef, Signal};
    use symphonia::core::formats::Packet;

    // Pre-validate ALAC partial-frame sample count before invoking symphonia-codec-alac, which
    // otherwise panics on out-of-range partial frame counts (e.g. 0xffff_fffe in 7 bytes).
    if alac_header_has_invalid_sample_count(payload, frames_per_packet) {
        return None;
    }

    let packet = Packet::new_from_slice(0, 0, 0, payload);
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let audio_buf = match decoder.decode(&packet) {
            Ok(buffer) => buffer,
            Err(error) => {
                tracing::debug!(%error, "native ALAC packet decode failed");
                return None;
            }
        };
        let frames = audio_buf.frames();
        let channels = audio_buf.spec().channels.count();
        if frames == 0 || channels == 0 {
            return None;
        }

        let mut out = Vec::with_capacity(frames * channels);
        match audio_buf {
            AudioBufferRef::S16(buf) => {
                for f in 0..frames {
                    for ch in 0..channels {
                        out.push(buf.chan(ch)[f]);
                    }
                }
            }
            AudioBufferRef::S24(buf) => {
                for f in 0..frames {
                    for ch in 0..channels {
                        // S24 inner() is sign-extended i32 in [-2^23, 2^23-1]; shift right by 8
                        // to i16
                        #[allow(
                            clippy::cast_possible_truncation,
                            reason = "24-bit signed sample shifted right by 8 fits in i16"
                        )]
                        let s = (buf.chan(ch)[f].inner() >> 8) as i16;
                        out.push(s);
                    }
                }
            }
            AudioBufferRef::S32(buf) => {
                for f in 0..frames {
                    for ch in 0..channels {
                        #[allow(
                            clippy::cast_possible_truncation,
                            reason = "32-bit signed sample shifted right by 16 fits in i16"
                        )]
                        let s = (buf.chan(ch)[f] >> 16) as i16;
                        out.push(s);
                    }
                }
            }
            AudioBufferRef::F32(buf) => {
                for f in 0..frames {
                    for ch in 0..channels {
                        #[allow(
                            clippy::cast_possible_truncation,
                            reason = "Clamped f32 scaled to i16 range fits in i16"
                        )]
                        let s = (buf.chan(ch)[f].clamp(-1.0, 1.0) * f32::from(i16::MAX)) as i16;
                        out.push(s);
                    }
                }
            }
            _ => return None,
        }
        Some(out)
    }))
    .ok()
    .flatten()
}

#[cfg(not(feature = "decoders"))]
fn decode_alac_verbatim(
    payload: &[u8],
    bit_depth: u8,
    frames_per_packet: usize,
) -> Option<Vec<i16>> {
    // Parse uncompressed ALAC stereo CPE escape frame (ID_CPE = 1, is_uncompressed = 1)
    let mut r = BitReader::new(payload);
    let elem_tag = r.read_bits(3)?;
    if elem_tag != 1 {
        return None;
    }
    let _instance_tag = r.read_bits(4)?;
    let unused = r.read_bits(12)?;
    if unused != 0 {
        return None;
    }
    let flags = r.read_bits(4)?;
    let partial = (flags >> 3) & 1 != 0;
    let is_uncompressed = (flags & 1) != 0;
    if !is_uncompressed {
        return None;
    }
    let num_samples = if partial {
        let hi = r.read_bits(16)?;
        let lo = r.read_bits(16)?;
        ((hi << 16) | lo) as usize
    } else {
        frames_per_packet
    };

    // Bound sample count against a sane frame limit AND the remaining payload bits before
    // allocating so a malformed partial-frame header cannot trigger an OOM abort.
    let max_samples = frames_per_packet.max(4096);
    if num_samples == 0 || num_samples > max_samples || (bit_depth != 16 && bit_depth != 24) {
        return None;
    }
    let bits_per_stereo_sample = usize::from(bit_depth).checked_mul(2)?;
    let required_bits = num_samples.checked_mul(bits_per_stereo_sample)?;
    if required_bits > r.remaining_bits() {
        return None;
    }

    let bits = u32::from(bit_depth);
    let mut out = Vec::with_capacity(num_samples * 2);
    for _ in 0..num_samples {
        let l = r.read_bits(bits)?;
        let r_val = r.read_bits(bits)?;
        #[allow(
            clippy::cast_possible_truncation,
            reason = "Top 16 bits of 16/24-bit big-endian ALAC sample fit in i16"
        )]
        let (ls, rs) = if bit_depth == 24 {
            ((l >> 8) as i16, (r_val >> 8) as i16)
        } else {
            (l as i16, r_val as i16)
        };
        out.push(ls);
        out.push(rs);
    }
    Some(out)
}

#[cfg(feature = "decoders")]
fn alac_header_has_invalid_sample_count(payload: &[u8], frames_per_packet: usize) -> bool {
    let mut r = BitReader::new(payload);
    let Some(elem_tag) = r.read_bits(3) else {
        return true;
    };
    // Only SCE (0) and CPE (1) carry audio frames; let other tags fail cleanly
    if elem_tag != 0 && elem_tag != 1 {
        return false;
    }
    let Some(_instance_tag) = r.read_bits(4) else {
        return true;
    };
    let Some(_unused) = r.read_bits(12) else {
        return true;
    };
    let Some(flags) = r.read_bits(4) else {
        return true;
    };
    let has_size = (flags >> 3) & 1 != 0;
    if has_size {
        let (Some(hi), Some(lo)) = (r.read_bits(16), r.read_bits(16)) else {
            return true;
        };
        let num_samples = ((hi << 16) | lo) as usize;
        if num_samples == 0 || num_samples > frames_per_packet {
            return true;
        }
    }
    false
}

struct BitReader<'a> {
    data: &'a [u8],
    bit_pos: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit_pos: 0 }
    }

    fn remaining_bits(&self) -> usize {
        self.data
            .len()
            .saturating_mul(8)
            .saturating_sub(self.bit_pos)
    }

    fn read_bits(&mut self, count: u32) -> Option<u32> {
        let count = count as usize;
        if count > self.remaining_bits() {
            return None;
        }
        let mut val = 0u32;
        for _ in 0..count {
            let byte = self.data[self.bit_pos / 8];
            let bit = (byte >> (7 - (self.bit_pos % 8))) & 1;
            val = (val << 1) | u32::from(bit);
            self.bit_pos += 1;
        }
        Some(val)
    }
}

/// Strip an RFC 3640 `mpeg4-generic` 4-byte single-AU header (`0x00 0x10` + 13-bit size + 3-bit
/// index) when present, returning the raw AAC-ELD access unit slice.
fn strip_rfc3640_au_header(payload: &[u8]) -> &[u8] {
    if payload.len() >= 4 && payload[0] == 0x00 && payload[1] == 0x10 {
        let au_size = usize::from(u16::from_be_bytes([payload[2], payload[3]]) >> 3);
        if au_size > 0 && 4 + au_size <= payload.len() {
            return &payload[4..4 + au_size];
        }
    }
    payload
}

fn decode_fdk_aac(
    decoder: &mut FdkDecoder,
    pcm_buf: &mut [i16],
    payload: &[u8],
) -> Option<Vec<i16>> {
    let mut offset = 0;
    let mut out = Vec::new();
    while offset < payload.len() {
        let consumed = decoder.fill(&payload[offset..]).ok()?;
        offset += consumed;
        while decoder.decode_frame(pcm_buf).is_ok() {
            let size = decoder.decoded_frame_size();
            if size > 0 && size <= pcm_buf.len() {
                out.extend_from_slice(&pcm_buf[..size]);
            }
        }
        if consumed == 0 {
            break;
        }
    }
    if out.is_empty() { None } else { Some(out) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_decode_pcm_16bit_and_24bit_big_endian() {
        let mut dec16 = Ap2AudioDecoder::new(0x1, 44_100, 16, 352, None);
        let l16 = [0x12u8, 0x34, 0xFE, 0xDC];
        assert_eq!(
            dec16.decode(&l16),
            Some(vec![
                i16::from_be_bytes([0x12, 0x34]),
                i16::from_be_bytes([0xFE, 0xDC])
            ])
        );

        let mut dec24 = Ap2AudioDecoder::new(0x1, 48_000, 24, 352, None);
        let l24 = [0x12u8, 0x34, 0x56, 0xFE, 0xDC, 0xBA];
        assert_eq!(
            dec24.decode(&l24),
            Some(vec![
                i16::from_be_bytes([0x12, 0x34]),
                i16::from_be_bytes([0xFE, 0xDC])
            ])
        );
    }

    #[test]
    fn test_decode_alac_24bit_verbatim_roundtrip() {
        let mut pcm_i24_le = Vec::with_capacity(352 * 6);
        let mut expected_i16 = Vec::with_capacity(352 * 2);
        for i in 0..352i32 {
            #[allow(clippy::cast_possible_truncation, reason = "Fits in i16")]
            let l16 = ((i * 50) % 16000) as i16;
            #[allow(clippy::cast_possible_truncation, reason = "Fits in i16")]
            let r16 = -((i * 30) % 16000) as i16;
            let l24 = i32::from(l16) << 8;
            let r24 = i32::from(r16) << 8;
            pcm_i24_le.extend_from_slice(&l24.to_le_bytes()[..3]);
            pcm_i24_le.extend_from_slice(&r24.to_le_bytes()[..3]);
            expected_i16.push(l16);
            expected_i16.push(r16);
        }

        let mut encoded = Vec::new();
        crate::audio::alac24::encode_alac_24bit_stereo_verbatim(&pcm_i24_le, 352, &mut encoded);

        let mut dec = Ap2AudioDecoder::new(0x2, 44_100, 24, 352, None);
        let decoded = dec.decode(&encoded).expect("24-bit ALAC must decode");
        assert_eq!(decoded, expected_i16);
    }

    #[cfg(feature = "decoders")]
    #[test]
    fn test_decode_alac_16bit_compressed_roundtrip() {
        let alac_fmt = crate::audio::alac_encoder::FormatDescription::alac(44_100.0, 352, 2);
        let pcm_fmt = crate::audio::alac_encoder::FormatDescription::pcm::<i16>(44_100.0, 2);
        let mut enc = crate::audio::alac_encoder::AlacEncoder::new(&alac_fmt);

        let mut pcm_bytes = Vec::with_capacity(352 * 4);
        let mut expected = Vec::with_capacity(352 * 2);
        for i in 0..352u16 {
            let phase = f32::from(i) * 440.0 / 44_100.0 * std::f32::consts::TAU;
            #[allow(clippy::cast_possible_truncation, reason = "Fits in i16")]
            let s = (phase.sin() * 16_000.0) as i16;
            pcm_bytes.extend_from_slice(&s.to_le_bytes());
            pcm_bytes.extend_from_slice(&s.to_le_bytes());
            expected.push(s);
            expected.push(s);
        }

        let mut alac_buf = vec![0u8; 4096];
        let n = enc.encode(&pcm_fmt, &pcm_bytes, &mut alac_buf);
        let mut dec = Ap2AudioDecoder::new(0x2, 44_100, 16, 352, None);
        let decoded = dec.decode(&alac_buf[..n]).expect("16-bit ALAC must decode");
        assert_eq!(decoded, expected);
    }

    #[test]
    fn test_decode_aac_lc_roundtrip() {
        let mut enc = crate::audio::AacEncoder::new(
            44_100,
            2,
            128_000,
            fdk_aac::enc::AudioObjectType::Mpeg4LowComplexity,
        )
        .expect("AAC-LC encoder init");
        let mut dec = Ap2AudioDecoder::new(0x4, 44_100, 16, 1024, None);

        let mut total_decoded = 0usize;
        let mut peak: i16 = 0;
        for frame_idx in 0..6u16 {
            let mut pcm = Vec::with_capacity(1024 * 2);
            for i in 0..1024u16 {
                let t = f32::from(frame_idx * 1024 + i) * 440.0 / 44_100.0 * std::f32::consts::TAU;
                #[allow(clippy::cast_possible_truncation, reason = "Fits in i16")]
                let s = (t.sin() * 16_000.0) as i16;
                pcm.push(s);
                pcm.push(s);
            }
            if let Ok(encoded) = enc.encode(&pcm) {
                if !encoded.is_empty() {
                    if let Some(samples) = dec.decode(&encoded) {
                        total_decoded += samples.len();
                        for s in samples {
                            peak = peak.max(s.saturating_abs());
                        }
                    }
                }
            }
        }
        assert!(
            total_decoded >= 2048,
            "expected decoded AAC-LC samples, got {total_decoded}"
        );
        assert!(
            peak > 10_000,
            "expected decoded AAC-LC sine peak > 10000, got {peak}"
        );
    }

    #[test]
    fn test_decode_alac_rejects_oversized_partial_frame_without_oom() {
        // Malformed ALAC partial-frame payload advertising 0xffff_fffe samples in 7 bytes
        let malicious = [0x20, 0x00, 0x13, 0xff, 0xff, 0xff, 0xfe];
        let mut dec24 = Ap2AudioDecoder::new(0x2, 44_100, 24, 352, None);
        assert!(dec24.decode(&malicious).is_none());
        let mut dec16 = Ap2AudioDecoder::new(0x2, 44_100, 16, 352, None);
        assert!(dec16.decode(&malicious).is_none());
    }
}
