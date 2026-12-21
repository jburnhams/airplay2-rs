# Gen 1 RAOP recovery calibration

## Outcome

Local sender/receiver tests established calibrated 1-, 4-, and 16-frame gaps at sequence 16. Full-original recovery restores the exact local PCM source. A suffix-preserving response is not accidentally accepted as a full RTP packet. These are **loopback results**, not physical-device qualification.

The corrected physical phase established valid encrypted-ALAC playback startup: all nine matrix cases received RTSP `RECORD` 200, exchanged timing packets, sent the intended loss, and captured the independent 440/880 Hz stereo background tone. The AirPort Express emitted real recovery requests with the canonical 8-byte shape. Full-original and suffix-preserving responses produced different bounded request-retry behavior.

No physical case met the unchanged 0.95 exact-source recovered-waveform correlation threshold. Physical recovery audio is therefore **unverified in all nine cases**. Request cessation, RTSP 200, nonzero RTP activity, and background-tone detection are not recovery-audio proof.

Full numeric metrics and every request observation are in `tests/captures/airport-express-gen1/airtunes-105.1/recovery-calibration.json`. Raw audio, packet data, and session keys remain only in private scratch storage outside the repository.

## Local protocol and decoded-audio results

- The old 256-byte control buffer could truncate a recovery header plus an original RTP payload. It is now 8192 bytes, without changing normal audio behavior.
- A sender-side defect produced a padded 12-byte request. The corrected request is 8 bytes: `80 d5 00 01`, first sequence at offset 4, count at offset 6. Count is never inferred from datagram size.
- Receiver parsing separately supports a bounded optional 16-byte request: the common eight bytes followed by a 64-bit NTP timestamp, with RTP/RTCP length four. Legacy 8-byte length-field values `0..=2` remain accepted. The old padded 12-byte form is rejected. Optional-16 support is local parser evidence only; it was not physically observed.
- Full responses have a four-byte `0x8056`-style recovery header before the complete original encrypted RTP packet. The original packet, not a reconstructed payload, continues through existing crypto processing. Suffix-preserving packets are not parsed as complete RTP or silently promoted to full originals.
- Unsolicited receiver recovery traffic is no longer suppressed by keepalive handling during negotiation.

The local signal is 440 Hz left and 880 Hz right. Each test waits for a request and sends exactly its designated response form with a bounded 250-ms control deadline:

| Intentional gap | Observe-only decoded / concealed | Full-original decoded / concealed | Suffix-form decoded / concealed |
|---:|---:|---:|---:|
| 1 | 21 / 1 | 21 / 0 | 21 / 1 |
| 4 | 24 / 4 | 24 / 0 | 24 / 4 |
| 16 | 28 / 8 | 36 / 0 | 28 / 8 |

Full-original PCM matched the complete original source exactly. RSA-wrapped AES-ALAC full-original recovery for 16 dropped packets decoded 36 frames with zero concealment and exact source comparison. Its suffix negative case decoded 28 frames, concealed eight, and recovered none of the dropped frames.

## Physical qualification and bounds

The parent granted only the authorized gen 1 RAOP source and corrected analog line-in path. Final capture used explicit raw PipeWire source `57`, not `57.monitor`, a sink monitor, a default input, or a microphone. No global routing, default, volume, receiver configuration, reset, or administration change was made.

An earlier sink-monitor preflight captured its requested 44100 frames, but `pw-record` exited 1; that preflight is not an audio or recovery result. An initial corrected-source recovery attempt also omitted initial timing: it had no RECORD response, zero timing packets, zero audio frames, and did not execute the intended gap. It remains a rejected qualification attempt, not a support assertion.

A separate five-second startup case then measured 627 source frames, `RECORD` 200, and 7/7 timing requests/responses with the stereo background tone passing. The matrix forced initial sync and initial timing, required serviced timing before media, and kept the timing worker alive during media.

Matrix settings were three seconds/376 source frames per case, intentional gap start 16, encrypted ALAC, a two-second RTSP timeout, a 1500-ms recovery deadline, and a 26.5-second internal per-case bound. Capture started after RECORD acknowledgement. `after_gap_ms` is sender-side elapsed time from gap injection; it does not identify capture lag or receiver-internal latency.

## Physical recovery-request behavior

Every one of the 197 observed requests was 8 bytes, length field 1, count 1, with first sequence and count at offsets 4 and 6. Actual dropped-frame counts were exactly 1, 4, or 16 as requested. Counts below come from the original observation arrays, not an assumed retry formula.

| Gap / response mode | Timing req / resp | Recovery requests | Responses sent | Observed after-gap range (ms) |
|---|---:|---:|---:|---:|
| 1 / observe-only | 13 / 13 | 5 | 0 | 13..430 |
| 1 / full-original | 13 / 13 | 1 | 1 | 16 |
| 1 / suffix-preserving | 14 / 14 | 36 | 36 | 16..1338; one additional pre-gap request |
| 4 / observe-only | 11 / 11 | 20 | 0 | 39..463 |
| 4 / full-original | 13 / 13 | 4 | 4 | 38..46 |
| 4 / suffix-preserving | 10 / 10 | 20 | 20 | 40..464 |
| 16 / observe-only | 10 / 10 | 79 | 0 | 135..583 |
| 16 / full-original | 11 / 11 | 16 | 16 | 144..160 |
| 16 / suffix-preserving | 11 / 11 | 16 | 16 | 136..159 |

- **Full-original:** each intentional sequence was requested once and answered once across all three runs (21 requests/responses total), with no repeated request for an intentional sequence. The 16-frame result retains the receiver's observed request arrival order. This retry cessation is a protocol observation, not proof that decoded audio was correct.
- **Observe-only:** intentional sequences were repeatedly requested with no responses. The 16-frame run recorded 79 requests, not an assumed `5 * 16`; sequence 31 appeared in four rounds while sequences 16..30 appeared in five.
- **Suffix-preserving:** intentional sequence 16 appeared at 16, 127, 223, 327, and 426 ms in the one-frame run. Each sequence 16..19 appeared five times in the four-frame run. The 16-frame run sent one response per intentional request without another round. This variation prevents a universal suffix/retry conclusion.
- The one-frame suffix run also observed losses outside the injected fault: sequences 10, 21, 28, 44, 60, and 77. Thirty-one of its 36 requests were incidental; all original timestamps and response counts are retained and marked `intentional_gap: false`. No additional fault was injected for them.

No optional 16-byte NTP request, old malformed 12-byte request, or other malformed recovery request was observed. These zero observations do **not** establish device support or non-support for those forms.

## Physical recovered-waveform comparison

The marker test correlates each captured channel with the exact generated source channel, allowing unknown capture gain but requiring correlation at least 0.95. The background 440/880 Hz tone passed independently in every case. Values below are left/right correlations rounded only for display; the JSON retains full precision.

| Gap / response mode | Left correlation | Right correlation | Marker observed | Recovery audio verified |
|---|---:|---:|---|---|
| 1 / observe-only | 0.197907 | 0.212171 | no | no |
| 1 / full-original | 0.798835 | 0.823811 | no | no |
| 1 / suffix-preserving | 0.228444 | 0.221426 | no | no |
| 4 / observe-only | 0.157219 | 0.155260 | no | no |
| 4 / full-original | 0.862738 | 0.889877 | no | no |
| 4 / suffix-preserving | 0.224988 | 0.232908 | no | no |
| 16 / observe-only | 0.180402 | 0.223136 | no | no |
| 16 / full-original | 0.927235 | 0.929328 | no | no |
| 16 / suffix-preserving | 0.181224 | 0.180221 | no | no |

Full-original cases showed substantially higher source correlation than the corresponding suffix cases and stopped intentional retries, but even 16-frame full-original stayed below threshold on both channels. No threshold was lowered and no response was promoted to a recovery pass.

## Validation, unresolved points, and release

- `cargo test --example raop_fuzz`: 6 passed.
- `cargo test --test raop_recovery_calibration`: 7 passed.
- `cargo test --lib control_receiver`: 7 passed.
- `cargo test --lib retransmit`: 7 passed.
- `cargo fmt -- --check`: passed; the stable toolchain emitted existing nightly-only configuration warnings.
- Strict scoped Clippy remains blocked by inherited warnings in unowned files: `ReceiverServer::start` has `clippy::too_many_lines` (104/100), and the discovery advertiser documentation triggers `clippy::doc_markdown` for `AirTunes`. No unowned file was changed to suppress them.

Unresolved questions are why full-original retries ceased while exact captured-source correlation stayed below 0.95, and whether behavior differs at longer capture lags. One bounded run also does not separate response-specific behavior from incidental transport loss.

The independent parent-owned `receiver::raop_playback::tests::recovers_lost_control_packet_in_sequence_order` fixture still expects the obsolete 12-byte request layout. It was intentionally not edited in this worker's six-file scope.

All capture/source helpers completed or were stopped and no established target session remained. `HARDWARE_RELEASE recovery-calibration` was sent after the completed matrix; no later physical device work was performed. The private raw artifacts were not played elsewhere or copied into the repository.
