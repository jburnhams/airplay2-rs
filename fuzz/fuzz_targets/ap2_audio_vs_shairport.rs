//! Differential: our AirPlay 2 RTP audio encryption (`RtpCodec` ChaCha20-Poly1305)
//! and `0x80 0xD6` retransmit framing vs Shairport Sync's `rtp.c` decryption.
//!
//! Feeds arbitrary keys, starting `(sequence, timestamp, nonce_counter)` positions
//! (including wraparound boundaries), and audio payloads through our AirPlay 2
//! sender path (`RtpCodec::encode_arbitrary_payload`), then decrypts the resulting
//! RTP packet (and its `0x80 0xD6` retransmit-wrapped form) using Shairport Sync's
//! ChaCha20-Poly1305 logic.
#![no_main]

use airplay2::protocol::rtp::RtpCodec;
use airplay2_fuzz::shairport_ap2_decrypt;
use arbitrary::Arbitrary;
use libfuzzer_sys::fuzz_target;

#[derive(Debug, Arbitrary)]
struct Input {
    key: [u8; 32],
    ssrc: u32,
    start_seq: u16,
    start_ts: u32,
    start_nonce: u64,
    frames_per_packet: u16,
    payloads: Vec<Vec<u8>>,
}

fuzz_target!(|input: Input| {
    let mut codec = RtpCodec::new(input.ssrc);
    codec.set_chacha_encryption(input.key);
    codec.set_frames_per_packet(u32::from(input.frames_per_packet.max(1)));
    codec.set_position(input.start_seq, input.start_ts, input.start_nonce);

    let mut packet = Vec::new();
    for (idx, raw_payload) in input.payloads.iter().take(8).enumerate() {
        // Cap payload to realistic RTP audio MTU (~2 KiB)
        let payload = &raw_payload[..raw_payload.len().min(2048)];
        let expected_seq = input.start_seq.wrapping_add(idx as u16);
        let expected_ts = input
            .start_ts
            .wrapping_add((idx as u32).wrapping_mul(u32::from(input.frames_per_packet.max(1))));

        packet.clear();
        codec
            .encode_arbitrary_payload(payload, &mut packet)
            .expect("RtpCodec::encode_arbitrary_payload failed");

        // Verify RTP header fields
        assert!(packet.len() >= 36);
        let wire_seq = u16::from_be_bytes([packet[2], packet[3]]);
        let wire_ts = u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]);
        let wire_ssrc = u32::from_be_bytes([packet[8], packet[9], packet[10], packet[11]]);
        assert_eq!(wire_seq, expected_seq, "RTP sequence mismatch");
        assert_eq!(wire_ts, expected_ts, "RTP timestamp mismatch");
        assert_eq!(wire_ssrc, input.ssrc, "RTP SSRC mismatch");

        // Decrypt with Shairport Sync's AirPlay 2 ChaCha20-Poly1305 oracle
        let decrypted = shairport_ap2_decrypt(&input.key, &packet)
            .expect("Shairport Sync rejected our AirPlay 2 RTP packet");
        assert_eq!(
            decrypted.as_slice(),
            payload,
            "Shairport Sync decrypted different AirPlay 2 payload"
        );

        // Also check 0x80 0xD6 RetransmitResponse wrapping (strip 4-byte RTCP header)
        let len_words = (packet.len() / 4) as u16;
        let mut rexmit = Vec::with_capacity(4 + packet.len());
        rexmit.push(0x80);
        rexmit.push(0xD6);
        rexmit.extend_from_slice(&len_words.to_be_bytes());
        rexmit.extend_from_slice(&packet);

        let rexmit_decrypted = shairport_ap2_decrypt(&input.key, &rexmit[4..])
            .expect("Shairport Sync rejected our 0xD6 retransmit packet");
        assert_eq!(rexmit_decrypted.as_slice(), payload);
    }
});
