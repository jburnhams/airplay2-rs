use super::SdpParseError;
use super::parser::SdpParser;
use super::raop::*;
use crate::receiver::session::AudioCodec;

const SAMPLE_SDP: &str = r"v=0
o=iTunes 3413821438 0 IN IP4 192.168.1.100
s=iTunes
c=IN IP4 192.168.1.1
t=0 0
m=audio 0 RTP/AVP 96
a=rtpmap:96 AppleLossless
a=fmtp:96 352 0 16 40 10 14 2 255 0 0 44100
a=rsaaeskey:QUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQQ==
a=aesiv:MDEyMzQ1Njc4OWFiY2RlZg==
a=min-latency:11025
";

const SIMPLE_SDP: &str = r"v=0
o=- 0 0 IN IP4 127.0.0.1
s=AirTunes
t=0 0
m=audio 0 RTP/AVP 96
a=rtpmap:96 AppleLossless
a=fmtp:96 352 0 16 40 10 14 2 255 0 0 44100
";

#[test]
fn test_detect_codec_alac() {
    let sdp = SdpParser::parse(SIMPLE_SDP).unwrap();
    let audio = sdp.audio_media().unwrap();

    let codec = detect_codec(audio).unwrap();
    assert_eq!(codec, AudioCodec::Alac);
}

#[test]
fn test_parse_alac_parameters() {
    let fmtp = "96 352 0 16 40 10 14 2 255 0 0 44100";
    let params = AlacParameters::parse(fmtp).unwrap();

    assert_eq!(params.frames_per_packet, 352);
    assert_eq!(params.bit_depth, 16);
    assert_eq!(params.channels, 2);
    assert_eq!(params.sample_rate, 44100);
}

#[test]
fn test_parse_alac_parameters_no_payload_type() {
    let fmtp = "352 0 16 40 10 14 2 255 0 0 44100";
    let params = AlacParameters::parse(fmtp).unwrap();

    assert_eq!(params.frames_per_packet, 352);
    assert_eq!(params.bit_depth, 16);
    assert_eq!(params.channels, 2);
    assert_eq!(params.sample_rate, 44100);
}

#[test]
fn test_parse_alac_parameters_invalid_values() {
    let fmtp = "96 352 0 16 40 10 14 2 255 0 0 invalid";
    let result = AlacParameters::parse(fmtp);
    assert!(result.is_err());
}

#[test]
fn test_parse_encryption_params() {
    let sdp = SdpParser::parse(SAMPLE_SDP).unwrap();
    let audio = sdp.audio_media().unwrap();

    let enc = parse_encryption(audio).unwrap();
    assert!(enc.is_some());

    let enc = enc.unwrap();
    assert_ne!(enc.encrypted_aes_key, [] as [u8; 0]);
    assert_eq!(enc.aes_iv.len(), 16);
}

#[test]
fn test_no_encryption() {
    let sdp = SdpParser::parse(SIMPLE_SDP).unwrap();
    let audio = sdp.audio_media().unwrap();

    let enc = parse_encryption(audio).unwrap();
    assert!(enc.is_none());
}

#[test]
fn test_extract_stream_params_unencrypted() {
    let sdp = SdpParser::parse(SIMPLE_SDP).unwrap();

    let params = extract_stream_parameters(&sdp, None).unwrap();

    assert_eq!(params.codec, AudioCodec::Alac);
    assert_eq!(params.sample_rate, 44100);
    assert_eq!(params.bits_per_sample, 16);
    assert_eq!(params.channels, 2);
    assert_eq!(params.frames_per_packet, 352);
    assert!(params.aes_key.is_none());
}

#[test]
fn test_pcm_codec() {
    let sdp_str = r"v=0
o=- 0 0 IN IP4 127.0.0.1
s=Test
t=0 0
m=audio 0 RTP/AVP 96
a=rtpmap:96 L16/44100/2
";
    let sdp = SdpParser::parse(sdp_str).unwrap();
    let audio = sdp.audio_media().unwrap();

    let codec = detect_codec(audio).unwrap();
    assert_eq!(codec, AudioCodec::Pcm);
}

#[test]
fn test_min_latency_extraction() {
    let text = SAMPLE_SDP
        .lines()
        .filter(|line| !line.starts_with("a=rsaaeskey") && !line.starts_with("a=aesiv"))
        .collect::<Vec<_>>()
        .join("\n");
    let sdp = SdpParser::parse(&text).unwrap();
    let params = extract_stream_parameters(&sdp, None).unwrap();
    assert_eq!(params.min_latency, Some(11025));
}

#[test]
fn encrypted_announce_requires_a_local_private_key() {
    let sdp = SdpParser::parse(SAMPLE_SDP).unwrap();
    let error = extract_stream_parameters(&sdp, None).unwrap_err();
    assert!(matches!(
        error,
        SdpParseError::MissingField("rsa_private_key")
    ));
}

#[test]
fn encrypted_announce_uses_the_surrogate_public_key() {
    let private = crate::protocol::crypto::RaopRsaPrivateKey::generate().unwrap();
    let public = crate::protocol::crypto::AppleRsaPublicKey::from(private.public_key());
    let keys = crate::protocol::raop::RaopSessionKeys::generate_for_public_key(&public).unwrap();
    let text = SAMPLE_SDP
        .replace(
            "QUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQQ==",
            &keys.rsaaeskey(),
        )
        .replace("MDEyMzQ1Njc4OWFiY2RlZg==", &keys.aesiv());
    let sdp = SdpParser::parse(&text).unwrap();
    let params = extract_stream_parameters(&sdp, Some(&private)).unwrap();
    assert_eq!(params.aes_key, Some(*keys.aes_key()));
    assert_eq!(params.aes_iv, Some(*keys.aes_iv()));
    assert_ne!(params.aes_key, Some([0; 16]));
}

#[test]
fn l16_rate_and_channels_come_from_rtpmap() {
    for (rtpmap, expected) in [
        ("L16/44100/2", (44100, 2)),
        ("L16/48000/2", (48000, 2)),
        ("L16/44100/1", (44100, 1)),
        ("L16/22050", (22050, 1)),
        ("L16", (44100, 2)),
    ] {
        let sdp = crate::protocol::sdp::SdpParser::parse(&format!(
            "v=0\r\no=- 1 0 IN IP4 127.0.0.1\r\ns=x\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=audio 0 \
             RTP/AVP 96\r\na=rtpmap:96 {rtpmap}\r\n"
        ))
        .expect("SDP");
        let params = extract_stream_parameters(&sdp, None).expect("parameters");
        assert_eq!((params.sample_rate, params.channels), expected, "{rtpmap}");
    }
}
