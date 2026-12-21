# Capture provenance and formats

## Current corpus status

**The two existing `.hex` files are synthetic, not real captures.** They were
hand-built with this crate's own RTSP/TLV encoders:

- `info_request.hex`
- `pairing_exchange.hex`

The synthetic `.hex` files do not prove compatibility with a device or independent sender. A **partial, sanitized gen 1 semantic profile** now also exists; raw whole-session captures and a qualified gen 1 surrogate are not yet available.

## Partial gen 1 semantic profile

`airport-express-gen1/airtunes-105.1/manifest.json` contains twelve normalized
scenarios from the observed AirPort Express gen 1 / AirTunes 105.1 matrix. Ten
record passing measured stereo tones; the two initial-latency variants that did
not produce required tones remain failures. Session identifiers, addresses,
encryption/authentication material, raw packets, and audio files are excluded.
Negotiated status codes, explicit RECORD timeouts, timing/recovery counts,
ellapsed/wait times, error classes, and audio measurements are retained. Optional
legacy counters and flags remain `null` rather than being converted into
observed zeros or successes. The source report hash is preserved; no private
report or raw audio is necessary for its schema check.

This is a **partial physical-device observation summary**, not an independently
replayed audio oracle, a qualified surrogate, or evidence of independent
sender→Rust-receiver interoperability. `requires_hardware_for_media_verification`
is deliberately true. Full protocol replay, physical recovery controls,
reference iPhone RTSP/media comparison, and fidelity measurements are unfinished.

Regenerate only from an explicitly selected local report, never by scanning disks
or contacting a device:

```sh
python3 tools/normalize_raop_profile.py --self-test
python3 tools/normalize_raop_profile.py \
  --input target/raop-fuzz/<run-id>/results.json \
  --output tests/captures/airport-express-gen1/airtunes-105.1/manifest.json
cargo test -p airplay2 --test raop_semantic_profile
```

The validation checks schema/bounds, ten successful/two failed outcomes,
explicit optional-count representations, timing consistency, source hash when
available, and secret removal. It never silently upgrades `qualification: partial`
to `qualified`.

`tests/receiver/capture_replay_tests.rs` currently has important limitations:
its naming refers to real traffic despite the synthetic fixtures, missing files
cause silent success, and the pairing replay loop performs no assertions. These
must be corrected before the suite can serve as required reference replay.

## Fixture classes

Every new artifact and test must identify its source class:

| Class | Meaning | What a passing test proves |
| --- | --- | --- |
| `real-device` | Captured from identified physical model/firmware | Reference behavior exists for that exact scenario; surrogate parity requires comparison |
| `independent-reference` | Captured from a separately maintained implementation/version | Interoperability behavior for that implementation/scenario |
| `synthetic` | Hand-built or generated malformed/boundary case | Parser/state robustness for the constructed input |
| `self-loopback` | Generated using this crate | Regression coverage only; cannot independently validate the crate |

Keep raw private captures distinct from sanitized committed fixtures. A fixture
converted from a real capture retains its original provenance and sanitization
revision; generating expected output with the code under test instead would
change it to self-loopback evidence.

## Current hex exchange format

The loader in `src/testing/packet_capture.rs` accepts text with one packet per
line:

```text
timestamp_us direction protocol hex_data
```

- `timestamp_us`: microseconds from the beginning of the capture.
- `direction`: `IN` (sender → receiver) or `OUT` (receiver → sender).
- `protocol`: `TCP` or `UDP`.
- `hex_data`: packet/application payload as hexadecimal.

Example of explicitly synthetic, truncated RTSP bytes:

```text
# Synthetic parser fixture; not a device capture
0 IN TCP 4f5054494f4e53202a20525453502f312e300d0a
1500 OUT TCP 525453502f312e3020323030204f4b0d0a
```

An RTSP/TCP exchange is not necessarily one complete request per line, and UDP
payloads are not automatically RTP sessions with decryptable context. New
whole-session suites should document stream framing and session state rather
than assuming the line-oriented format is sufficient.

## Required reference scenario set

The applicable scenarios depend on the target and direction, but a useful AP2
corpus includes:

- [ ] discovery and mDNS TXT identity;
- [ ] `OPTIONS` and `GET /info` request/response behavior;
- [ ] pairing/authentication state transitions, with secrets excluded;
- [ ] SETUP phase 1 and stream SETUP negotiation;
- [ ] realtime and/or buffered audio transport actually advertised;
- [ ] PTP/NTP and RTP timing/control behavior;
- [ ] volume, metadata/artwork, rate/flush and track transitions;
- [ ] unsupported methods/formats and malformed/out-of-state requests;
- [ ] stream-only/full teardown, reconnect, and preemption;
- [ ] timing/loss/jitter/retransmission with fixed conditions.

For the next AirPort Express gen 1 target, use the corresponding RAOP discovery,
OPTIONS/ANNOUNCE/SETUP/RECORD, encryption/ALAC, timing/retransmission, control,
and recovery scenarios instead of forcing AP2 endpoints into its profile.

## Proposed manifest and bundle format

The following is the intended evidence-phase design, not an implemented file
format or loader API:

```text
<device-slug>/<firmware-or-version>/
  manifest.json
  discovery/
  pairing/
  session/
  media/
  controls/
  errors/
  recovery/
```

`manifest.json` should include:

- schema and normalization policy versions;
- source class and sanitization review revision;
- device model, firmware, `sourceVersion`, or independent implementation/version;
- sender/receiver direction and required capabilities;
- crate commit used for qualification;
- per-scenario inputs, state assumptions, expected normalized outputs, audio
  assertions, and tolerance/fault settings;
- links/hashes for private raw evidence where policy permits, without requiring
  that private evidence for ordinary replay.

Do not design a manifest by filling fields with guesses. “Unknown” is preferable
to inferred firmware, pairing, codec, or timing behavior.

## Sanitization and secret handling

Before committing a capture-derived fixture, parse every binary/container layer
and remove:

- PINs, pairing identities/private keys, SRP material, session/audio keys and
  reusable authentication values;
- MAC addresses and serial numbers, personal device/room names, Wi-Fi/network
  identifiers and routable/private addresses as applicable;
- access tokens and personal media metadata.

Regenerate semantic fixtures with test identities, addresses, timestamps, and
keys rather than editing only visible strings. Preserve the data's type, shape,
sequence and relevant integer semantics. Review `git diff` and decoded fixture
content. Keep raw PCAPs and pairings in controlled local storage; never commit
them merely because the network address was changed.

The full normalization, differential-testing, and qualification procedure is in
[Building real-device-backed surrogates](../../docs/device-surrogates.md).
