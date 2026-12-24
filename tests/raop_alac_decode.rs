#![cfg(feature = "decoders")]

use airplay2::audio::alac_encoder::{AlacEncoder, FormatDescription};
use airplay2::receiver::ap2::Ap2AudioDecoder;

#[test]
fn raop_alac_frame_decodes_through_shared_native_decoder() {
    let mut encoder = AlacEncoder::new(&FormatDescription::alac(44_100.0, 352, 2));
    let mut pcm = Vec::with_capacity(352 * 4);
    let mut expected = Vec::with_capacity(352 * 2);
    for frame in 0..352i16 {
        let left = frame * 31 % 1_000;
        let right = -(frame * 17 % 1_000);
        pcm.extend_from_slice(&left.to_le_bytes());
        pcm.extend_from_slice(&right.to_le_bytes());
        expected.push(left);
        expected.push(right);
    }
    let mut encoded = vec![0u8; 4096];
    let input_format = FormatDescription::pcm::<i16>(44_100.0, 2);
    let bytes = encoder.encode(&input_format, &pcm, &mut encoded);
    encoded.truncate(bytes);
    assert!(bytes > 0);

    let mut decoder = Ap2AudioDecoder::new(2, 44_100, 16, 352, None);
    let decoded = decoder
        .decode(&encoded)
        .expect("stored RAOP ALAC frame must decode");
    assert_eq!(decoded, expected);
}
