//! The ALAC encoder must survive long streams and extreme input, losslessly.

#![cfg(feature = "decoders")]

use airplay2::audio::alac_encoder::{AlacEncoder, FormatDescription};
use airplay2::receiver::ap2::Ap2AudioDecoder;

const FRAMES: usize = 352;

/// Encode `packets` packets with one encoder, checking each decodes exactly.
fn round_trip(packets: usize, mut sample: impl FnMut(usize) -> i16) {
    let pcm_format = FormatDescription::pcm::<i16>(44_100.0, 2);
    let mut encoder = AlacEncoder::new(&FormatDescription::alac(44_100.0, 352, 2));
    let mut decoder = Ap2AudioDecoder::new(2, 44_100, 16, 352, None);
    let mut n = 0;
    for packet in 0..packets {
        let samples: Vec<i16> = (0..FRAMES * 2)
            .map(|_| {
                n += 1;
                sample(n - 1)
            })
            .collect();
        let pcm: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        let mut out = vec![0u8; 4096];
        let size = encoder.encode(&pcm_format, &pcm, &mut out);
        let decoded = decoder.decode(&out[..size]).expect("decodes");
        assert_eq!(decoded, samples, "packet {packet}");
    }
}

/// A quiet steady tone overflowed the predictor in `alac-encoder` 0.3.0
/// after about four minutes, panicking debug builds.
#[test]
#[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
fn steady_tone_for_six_minutes() {
    let step = 440.0 * std::f64::consts::TAU / 44_100.0;
    // Both channels carry the same value.
    round_trip(45_000, |n| (((n / 2) as f64 * step).sin() * 2000.0) as i16);
}

#[test]
fn full_scale_noise_and_square_waves() {
    let mut seed = 0x2545_f491_u32;
    round_trip(2_000, |_| {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        let [low, high, ..] = seed.to_le_bytes();
        i16::from_le_bytes([low, high])
    });
    round_trip(2_000, |n| {
        if (n / 100) % 2 == 0 {
            i16::MIN
        } else {
            i16::MAX
        }
    });
}
