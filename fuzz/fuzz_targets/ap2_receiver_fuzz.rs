//! Fuzz target for the `AirPlay` 2 receiver session primitives:
//! - Bounded HTTP/RTSP request framing (`parse_next_request`)
//! - SDP `AudioSpecificConfig` extraction
//! - ChaCha20-Poly1305 RTP audio decryption
//! - Wrapping `u16` sequence reordering + gap deadline draining
//! - PCM (L16/L24), ALAC (16/24-bit), AAC-LC, and AAC-ELD audio decoding
//! - `DeviceProfile` (`Universal` & `AirPortExpressGen2`) `/info` plist round-trip
#![no_main]

use airplay2::receiver::ap2::session_loop::fuzz_session_primitives;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    fuzz_session_primitives(data);
});
