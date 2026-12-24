//! The ALAC encoder must survive long streams and extreme input, losslessly.

#![cfg(feature = "decoders")]

use airplay2::audio::alac_encoder::{AlacEncoder, FormatDescription};
use airplay2::receiver::ap2::Ap2AudioDecoder;
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{CODEC_TYPE_ALAC, CodecParameters, DecoderOptions};
use symphonia::core::formats::Packet;

const FRAMES: usize = 352;

/// Encode `packets` packets with one encoder, checking each decodes exactly.
fn round_trip(channels: u8, packets: usize, mut sample: impl FnMut(usize) -> i16) {
    let pcm_format = FormatDescription::pcm::<i16>(44_100.0, u32::from(channels));
    let mut encoder =
        AlacEncoder::new(&FormatDescription::alac(44_100.0, 352, u32::from(channels)));
    // The receiver's decoder assumes stereo, so set up the decoder directly.
    let mut cookie = Ap2AudioDecoder::alac_magic_cookie(44_100, 16, 352);
    cookie[9] = channels;
    let mut params = CodecParameters::new();
    params
        .for_codec(CODEC_TYPE_ALAC)
        .with_sample_rate(44_100)
        .with_extra_data(cookie.to_vec().into_boxed_slice());
    let mut decoder = symphonia::default::get_codecs()
        .make(&params, &DecoderOptions::default())
        .expect("decoder");
    let mut n = 0;
    for packet in 0..packets {
        let samples: Vec<i16> = (0..FRAMES * usize::from(channels))
            .map(|_| {
                n += 1;
                sample(n - 1)
            })
            .collect();
        let pcm: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        let mut out = vec![0u8; 4096];
        let size = encoder.encode(&pcm_format, &pcm, &mut out);
        let audio = decoder
            .decode(&Packet::new_from_slice(0, 0, 0, &out[..size]))
            .expect("decodes");
        let mut decoded = SampleBuffer::<i16>::new(FRAMES as u64, *audio.spec());
        decoded.copy_interleaved_ref(audio);
        assert_eq!(decoded.samples(), samples, "packet {packet}");
    }
}

/// A quiet steady tone overflowed the predictor in `alac-encoder` 0.3.0
/// after about four minutes, panicking debug builds.
#[test]
#[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
fn steady_tone_for_six_minutes() {
    let step = 440.0 * std::f64::consts::TAU / 44_100.0;
    // Both channels carry the same value.
    round_trip(2, 45_000, |n| {
        (((n / 2) as f64 * step).sin() * 2000.0) as i16
    });
}

#[test]
fn full_scale_noise_and_square_waves() {
    let mut seed = 0x2545_f491_u32;
    round_trip(2, 2_000, |_| {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        let [low, high, ..] = seed.to_le_bytes();
        i16::from_le_bytes([low, high])
    });
    round_trip(2, 2_000, |n| {
        if (n / 100) % 2 == 0 {
            i16::MIN
        } else {
            i16::MAX
        }
    });
}

#[test]
#[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
fn mono_steady_tone_for_six_minutes() {
    let step = 440.0 * std::f64::consts::TAU / 44_100.0;
    round_trip(1, 45_000, |n| ((n as f64 * step).sin() * 2000.0) as i16);
}
