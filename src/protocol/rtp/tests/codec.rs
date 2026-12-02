use crate::protocol::rtp::{AudioPacketBuilder, RtpCodec, RtpCodecError, RtpPacket};

#[test]
fn test_codec_sequence_increment() {
    let mut codec = RtpCodec::new(0x1234_5678);

    let frame_size = RtpCodec::FRAMES_PER_PACKET as usize * 4;
    let audio = vec![0u8; frame_size];
    let mut packet = Vec::new();

    codec.encode_audio(&audio, &mut packet).unwrap();
    assert_eq!(codec.sequence(), 1);

    packet.clear();
    codec.encode_audio(&audio, &mut packet).unwrap();
    assert_eq!(codec.sequence(), 2);
}

#[test]
fn test_codec_timestamp_increment() {
    let mut codec = RtpCodec::new(0x1234_5678);

    let frame_size = RtpCodec::FRAMES_PER_PACKET as usize * 4;
    let audio = vec![0u8; frame_size];
    let mut packet = Vec::new();

    codec.encode_audio(&audio, &mut packet).unwrap();
    assert_eq!(codec.timestamp(), 352);

    packet.clear();
    codec.encode_audio(&audio, &mut packet).unwrap();
    assert_eq!(codec.timestamp(), 704);
}

#[test]
fn test_codec_invalid_audio_size() {
    let mut codec = RtpCodec::new(0);
    let audio = vec![0u8; 100]; // Wrong size
    let mut packet = Vec::new();

    let result = codec.encode_audio(&audio, &mut packet);
    assert!(matches!(result, Err(RtpCodecError::InvalidAudioSize(100))));
}

#[test]
fn test_codec_encode_multiple_frames() {
    let mut codec = RtpCodec::new(0);

    let frame_size = RtpCodec::FRAMES_PER_PACKET as usize * 4;
    let audio = vec![0u8; frame_size * 3]; // 3 frames

    let packets = codec.encode_audio_frames(&audio).unwrap();

    assert_eq!(packets.len(), 3);
    assert_eq!(codec.sequence(), 3);
}

#[test]
fn test_codec_with_encryption() {
    let mut codec = RtpCodec::new(0);
    let key = [0x42u8; 16];
    let iv = [0x00u8; 16];
    codec.set_encryption(key, iv);

    let frame_size = RtpCodec::FRAMES_PER_PACKET as usize * 4;
    let audio = vec![0xAA; frame_size];
    let mut packet = Vec::new();

    codec.encode_audio(&audio, &mut packet).unwrap();

    // Encrypted payload should differ from original
    let decoded = RtpPacket::decode(&packet).unwrap();
    assert_ne!(decoded.payload, audio);
}

#[test]
fn test_codec_encrypt_decrypt_roundtrip() {
    let key = [0x42u8; 16];
    let iv = [0x00u8; 16];

    let mut encoder = RtpCodec::new(0x1234_5678);
    encoder.set_encryption(key, iv);

    let _decoder = RtpCodec::new(0x1234_5678);
    // Note: decoder needs same keys for decryption

    let frame_size = RtpCodec::FRAMES_PER_PACKET as usize * 4;
    let original = vec![0xAA; frame_size];
    let mut packet = Vec::new();

    encoder.encode_audio(&original, &mut packet).unwrap();

    // Create decoder with same keys
    let mut rtp_decoder = RtpCodec::new(0);
    rtp_decoder.set_encryption(key, iv);

    let decoded = rtp_decoder.decode_audio(&packet).unwrap();
    assert_eq!(decoded.payload, original);
}

#[test]
fn test_packet_builder() {
    let builder = AudioPacketBuilder::new(0x1234);
    let packets = builder.add_audio(&vec![0u8; 352 * 4]).unwrap().build();

    assert_eq!(packets.len(), 1);
}

#[test]
fn test_buffered_type_103_chacha_header_and_ssrc() {
    use crate::audio::{AudioCodec, SampleFormat, SampleRate};
    use crate::protocol::rtp::PayloadType;
    use crate::streaming::PcmStreamer;

    assert_eq!(
        PcmStreamer::buffered_format_ssrc(AudioCodec::Alac, SampleRate::Hz44100, SampleFormat::I16),
        0x1200_0000
    );
    assert_eq!(
        PcmStreamer::buffered_format_ssrc(AudioCodec::Alac, SampleRate::Hz44100, SampleFormat::I24),
        0x1300_0000
    );
    assert_eq!(
        PcmStreamer::buffered_format_ssrc(AudioCodec::Alac, SampleRate::Hz48000, SampleFormat::I16),
        0x1400_0000
    );
    assert_eq!(
        PcmStreamer::buffered_format_ssrc(AudioCodec::Alac, SampleRate::Hz48000, SampleFormat::I24),
        0x1500_0000
    );
    assert_eq!(
        PcmStreamer::buffered_format_ssrc(AudioCodec::Pcm, SampleRate::Hz44100, SampleFormat::I24),
        0x0D00_0000
    );
    assert_eq!(
        PcmStreamer::buffered_format_ssrc(AudioCodec::Pcm, SampleRate::Hz48000, SampleFormat::I24),
        0x1100_0000
    );
    assert_eq!(
        PcmStreamer::buffered_format_ssrc(AudioCodec::Aac, SampleRate::Hz44100, SampleFormat::I16),
        0x1600_0000
    );
    assert_eq!(
        PcmStreamer::buffered_format_ssrc(AudioCodec::Aac, SampleRate::Hz48000, SampleFormat::I16),
        0x1700_0000
    );
    assert_eq!(
        PcmStreamer::buffered_format_ssrc(
            AudioCodec::AacEld,
            SampleRate::Hz44100,
            SampleFormat::I16
        ),
        0x1800_0000
    );
    assert_eq!(
        PcmStreamer::buffered_format_ssrc(
            AudioCodec::AacEld,
            SampleRate::Hz48000,
            SampleFormat::I16
        ),
        0x1900_0000
    );

    let key = [0x42u8; 32];
    let mut codec = RtpCodec::new(0);
    codec.set_chacha_encryption(key);
    codec.set_buffered_mode(true);
    codec.set_ssrc(0x1200_0000);

    let payload = [0x11u8; 32];
    let mut pkt0 = Vec::new();
    codec.encode_arbitrary_payload(&payload, &mut pkt0).unwrap();
    // First buffered packet: version=2 (0x80), marker | PT=103 (0xE7), seq=0, SSRC=0x12000000
    assert_eq!(pkt0[0], 0x80);
    assert_eq!(pkt0[1], 0xE7);
    assert_eq!(&pkt0[2..4], &0u16.to_be_bytes());
    assert_eq!(&pkt0[8..12], &0x1200_0000u32.to_be_bytes());
    assert_eq!(pkt0.len(), 12 + payload.len() + 16 + 8);

    let mut pkt1 = Vec::new();
    codec.encode_arbitrary_payload(&payload, &mut pkt1).unwrap();
    // Subsequent buffered packets: marker cleared, PT=103 (0x67), seq=1
    assert_eq!(pkt1[0], 0x80);
    assert_eq!(pkt1[1], 0x67);
    assert_eq!(&pkt1[2..4], &1u16.to_be_bytes());
    assert_eq!(&pkt1[8..12], &0x1200_0000u32.to_be_bytes());

    // Round-trip decrypt both buffered type=103 packets via RtpCodec::decode_audio
    let mut decoder = RtpCodec::new(0);
    decoder.set_chacha_encryption(key);
    let dec0 = decoder.decode_audio(&pkt0).unwrap();
    assert_eq!(dec0.header.payload_type, PayloadType::AudioBuffered);
    assert!(dec0.header.marker);
    assert_eq!(dec0.header.sequence, 0);
    assert_eq!(dec0.header.ssrc, 0x1200_0000);
    assert_eq!(dec0.payload, payload);

    let dec1 = decoder.decode_audio(&pkt1).unwrap();
    assert_eq!(dec1.header.payload_type, PayloadType::AudioBuffered);
    assert!(!dec1.header.marker);
    assert_eq!(dec1.header.sequence, 1);
    assert_eq!(dec1.header.ssrc, 0x1200_0000);
    assert_eq!(dec1.payload, payload);
}
