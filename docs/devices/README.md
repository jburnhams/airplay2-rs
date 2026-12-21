# Device evidence ledger

This directory separates observed device behavior from support claims. The
current positive hardware result postdates the January–March 2026 logs below.

## Current qualification matrix

| Device / implementation | Identity observed | Current evidence | Not established |
| --- | --- | --- | --- |
| AirPort Express gen 2 | `AirPort10,115`, `AirTunes/366.0`, firmware `78100.3` | Physical sender audio: AP2 transient SRP, encrypted RTSP, PTP, realtime UDP `type=96`, 44.1 kHz/16-bit stereo PCM and ALAC, volume and mute. Partial AP2 receiver profile plus differential comparator | General buffered/AAC/high-resolution support; Apple-sender compatibility of the Rust receiver; complete behavioral identity of the emulator |
| AirPort Express gen 1 | `AirPort4,107`, `AirTunes/105.1`, firmware `78100.3` | [Identity, OPTIONS, and line-in baseline recorded](airport-express-gen1.md); physical PCM and RSA-ALAC playback measured on line-in (2026-12-21, strict RECORD) | timing/control/recovery on hardware, owned bilateral audio, and a qualified surrogate |
| HomePod gen 1 | `AudioAccessory1,1`; historical log observed firmware `925.5.1` (tvOS 18.3) | Historical RTSP/PTP observations | Audible output and current-firmware interoperability; older successful-handshake text is not support evidence |
| Sonos One | Historical log only | Pairing attempt observations | Authentication and audible playback |
| Samsung HW-Q990C | Historical log only | Pairing attempt observations | Authentication and audible playback |
| UxPlay (`Mac16,1` in historical log) | Historical log only | Request/pairing observations | Sender playback and receiver interoperability |
| Bundled Python `airplay2-receiver` | Separate receiver implementation, with local test changes | Loopback integration oracle for the Rust sender | Physical-device equivalence or coverage of every advertised Python feature |
| Shairport Sync, OwnTone, pyatv | Independent implementations used or proposed as oracles | Target-specific evidence must be recorded per scenario | A passing test against one implementation does not qualify Apple hardware |

A matrix entry applies only to the row, direction, firmware, authentication,
codec, transport, and timing mode stated. No entry does **not** mean
“unsupported”; it means the evidence is not present.

## Historical logs

| File | Useful observations | Required caution |
| --- | --- | --- |
| [AirPort Express gen 1 qualification](airport-express-gen1.md) | Current `AirPort4,107` identity, RTSP behavior, line-in baseline, implementation findings, and qualification gates | Working record; unchecked steps and failures are not support claims |
| [HomePod gen 1 investigation](homepod-gen1-log.md) | SETUP, PTP, RECORD, volume behavior for `AudioAccessory1,1` and AirPort Express | Written during investigations in which no real-device sound was heard. Conclusions and proposed fixes are hypotheses unless reverified |
| [January pairing attempts](pairing-attempts-2026-01.md) | Sonos One, Samsung HW-Q990C, AirPort Express, and UxPlay pairing responses | Authentication failed. A fixed-PIN explanation in the log is not proof that another pairing method will work |

No sound was heard from any device during the January–March 2026 investigation
(confirmed by Jonathan on 2026-11-25). The first documented physical audio
result is the December 2026 AirPort Express gen 2 run described in the root
README. Commit messages from the older investigation must not override that
distinction.

## Adding or updating a device

Create a device/firmware-specific note before changing the matrix. Record:

1. **Identity**: manufacturer, model, generation, firmware/software version,
   `sourceVersion`, advertised features, device ID only in pseudonymous form.
2. **Test identity**: date, crate commit, sender or receiver implementation and
   version, host OS, network/interface, and relevant device settings.
3. **Exact scenario**: AP1/AP2, authentication/pairing method, codec, sample
   rate, bit depth, channels, realtime/buffered transport, PTP/NTP, control
   operations, and test duration.
4. **Evidence**: request/response or event trace, decoded-audio measurements,
   listener/measurement result for physical output, and a sanitized artifact
   reference. A `200 OK` or RTP packet count alone is not audio proof.
5. **Failures and boundary cases**: rejected formats, unexpected state codes,
   timeouts, reconnect/sleep behavior, and untested combinations.
6. **Surrogate state**: none, draft, partially matched, or qualified for a named
   scenario corpus. Link the normalization rules and replay fixture version.

Never commit PINs, private pairings, SRP secrets, session/audio keys, Wi-Fi
credentials, serial numbers, or unredacted personal/network identifiers. Keep
raw sensitive captures in controlled local storage and commit only reviewed,
sanitized semantic fixtures and reports. See
[the surrogate guide](../device-surrogates.md#privacy-and-secrets).

## Minimum scenario ladder

Run the smallest useful scenario first and stop to diagnose failures before
expanding the matrix:

1. Discovery and capability parsing.
2. Unauthenticated `OPTIONS` and `GET /info` (or RAOP equivalent).
3. Supported pairing/authentication and encrypted control.
4. Session/stream negotiation and clock establishment.
5. Short known stereo tone with decoded or acoustic output verification.
6. Alternate codecs/formats advertised by that exact device.
7. Volume/mute, metadata/artwork where supported, pause/rate/flush, and track
   transitions.
8. Clean teardown, repeated sessions, reconnect, and sleep/wake.
9. Latency, loss, jitter, and retransmission behavior.
10. Long-duration playback and multi-room only after single-device behavior is
    stable.

For receiver qualification, at least one sender must be independent of this
crate. For sender qualification, use a physical receiver or a separately
maintained implementation and verify the resulting audio rather than just the
network exchange.

The detailed capture and promotion procedure is in
[Building real-device-backed surrogates](../device-surrogates.md); commands and
safety notes are in [Physical device testing](../../tests/README_DEVICE_TESTING.md).
