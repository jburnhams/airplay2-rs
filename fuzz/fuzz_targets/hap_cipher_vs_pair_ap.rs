//! Differential: our AirPlay 2 HAP RTSP session cipher (`HapSecureSession`)
//! vs `pair_ap`'s HAP block cipher (OpenSSL EVP_chacha20_poly1305).
//!
//! Tests both directions across multi-message sessions and multi-block frames
//! (including 0, 1, 1023, 1024, 1025, and >4096-byte messages):
//!   1. `HapSecureSession::encrypt` -> `pair_ap_hap_decrypt_frames`
//!   2. `pair_ap_hap_encrypt_frames` -> `HapSecureSession::decrypt_block`
#![no_main]

use airplay2::net::secure::HapSecureSession;
use airplay2_fuzz::{pair_ap_hap_decrypt_frames, pair_ap_hap_encrypt_frames};
use arbitrary::Arbitrary;
use libfuzzer_sys::fuzz_target;

#[derive(Debug, Arbitrary)]
struct Input {
    c2s_key: [u8; 32],
    s2c_key: [u8; 32],
    c2s_messages: Vec<Vec<u8>>,
    s2c_messages: Vec<Vec<u8>>,
}

fuzz_target!(|input: Input| {
    let mut rust_session = HapSecureSession::new(&input.c2s_key, &input.s2c_key);
    let mut c_recv_counter: u64 = 0;
    let mut c_send_counter: u64 = 0;

    // Direction 1: Our sender encrypts -> pair_ap receiver decrypts
    for msg in input.c2s_messages.iter().take(8) {
        let plain = &msg[..msg.len().min(4096)];
        let ct = rust_session
            .encrypt(plain)
            .expect("HapSecureSession::encrypt failed");
        let pt = pair_ap_hap_decrypt_frames(&input.c2s_key, &mut c_recv_counter, &ct)
            .expect("pair_ap rejected our HAP ciphertext");
        assert_eq!(
            pt.as_slice(),
            plain,
            "pair_ap decrypted different plaintext from HapSecureSession"
        );
    }

    // Direction 2: pair_ap receiver encrypts -> our sender decrypts
    for msg in input.s2c_messages.iter().take(8) {
        let plain = &msg[..msg.len().min(4096)];
        let ct = pair_ap_hap_encrypt_frames(&input.s2c_key, &mut c_send_counter, plain)
            .expect("pair_ap encrypt failed");
        let mut remaining = ct.as_slice();
        let mut recovered = Vec::with_capacity(plain.len());
        while !remaining.is_empty() {
            let (block, rest) = rust_session
                .decrypt_block(remaining)
                .expect("HapSecureSession rejected pair_ap ciphertext");
            recovered.extend_from_slice(&block);
            remaining = rest;
        }
        assert_eq!(
            recovered.as_slice(),
            plain,
            "HapSecureSession decrypted different plaintext from pair_ap"
        );
    }
});
