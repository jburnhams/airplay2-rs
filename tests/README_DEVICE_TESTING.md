# Physical device testing procedures

## Support status before testing

This is a qualification procedure, not a list of supported devices.

- **Physically verified sender path:** AirPlay 2 to AirPort Express gen 2 in the
  exact envelope listed in the [device ledger](../docs/devices/README.md).
- **Next target:** AirPort Express gen 1 / RAOP. It has no current audible
  support claim and no turnkey device-test target yet.
- HomePod, Sonos, Samsung, AirPort gen 1, Apple TV, and other devices must not be
  inferred as supported from old notes or example names.

The former `RAOP_TEST_DEVICE`-based `raop_device_tests` command is not valid:
that test target and environment contract do not exist. Do not substitute an
example's successful exit for a hardware qualification report.

## Safety and test setup

1. Use a dedicated receiver and start at a safe listening volume. Differential
   and control probes change pairing, playback, and volume state.
2. Put host and device on a network that permits mDNS multicast and the
   negotiated TCP/UDP flows. Record host OS, interface, and network conditions;
   do not assume a fixed `5000–7000` UDP range covers AirPlay.
3. Record model, firmware, `sourceVersion`, friendly-name pseudonym, enabled
   password/pairing settings, and power/network connection.
4. Disable unrelated receivers using the same test name/port. On macOS, disable
   the built-in AirPlay Receiver if it conflicts.
5. Establish a line-in capture path for physical output. The next AirPort
   Express gen 1 target is available on the host line-in, enabling objective
   recordings rather than listener-only results.
6. Prefer a clean pairing state when the scenario requires it, but do not factory
   reset or reconfigure someone else's device as a routine test step.
7. Keep private PCAPs, pairing data, and logs outside git. Review sanitized
   artifacts using the [surrogate privacy rules](../docs/device-surrogates.md#privacy-and-secrets).

## Line-in audio qualification

The gen 1 device output can be connected to the host line-in. Use a fixed,
recorded capture-device configuration, safe analog levels, and a lossless PCM
recording without noise suppression, echo cancellation, auto-gain, or
normalization. Note sample rate, bit depth, channel map, host API/device name,
and cable/attenuation setup; calibrate levels before a qualification run.

For each known-tone run, retain or analyze the recording for:

- dominant frequencies in each channel and left/right orientation;
- spectral purity or SNR where conditions permit, channel crosstalk, RMS/peak,
  and clipping;
- missing/interrupted audio, silence gaps, dropout count, and total duration;
- onset relative to the sender's recorded stream/RECORD/time-anchor event for
  startup latency;
- repeated-track boundaries, mute/volume transitions, and post-teardown output.

An objective analysis script may become a later implementation task; this first
step defines its required evidence. Do not label a recording as measured until
the analysis exists and its settings/results are retained. Use the same capture
setup when comparing physical and surrogate playback, and keep long/raw audio
out of git when a short reviewed sample plus a machine-readable analysis report
is sufficient.

## Evidence record for every run

Copy the run template into a device/firmware note and fill in:

```text
Date:
Crate commit / dirty state:
Device / model / generation:
Firmware / sourceVersion:
Direction (Rust sender / Rust receiver):
Other endpoint and version:
Protocol / pairing / auth:
Codec / rate / depth / channels:
Transport (realtime/buffered) and timing (PTP/NTP):
Host OS / interface / network:
Scenario and fixed seed:
Protocol result:
Decoded/line-in audio analysis and listening/measurement result:
Capture device, PCM settings, and analysis version:
Sanitized report/capture reference:
Failures, timeouts, and untested combinations:
Tester:
```

Do not use real MAC addresses, serial numbers, personal room names, addresses,
or credentials in committed reports. Save raw command output and test
configuration so a success or failure can be reproduced.

## Current AirPort Express gen 2 tools

### Physical reference versus emulator

```sh
cargo run --example diff_express_gen2 -- <device-ip>:7000
cargo run --example diff_express_gen2 -- <device-ip>:7000 --fuzz 40 --seed 42
```

The comparator exercises unauthenticated probes, paired encrypted PTP/buffered
and NTP/realtime sessions, controls and errors, with optional seeded stateful
operations. Always provide an explicit address: the example otherwise defaults
to a development IP.

This is not a generic capture runner and does not verify audible output. Save
its total divergence count and full diff with the run record. Investigate each
difference before adding a normalization rule; a zero result qualifies only the
probes actually run.

### AP2 audible stereo/control smoke test

For a dedicated, already supported gen 2 target:

```sh
RUST_LOG=airplay2=info cargo run --example verify_stereo -- \
  --device '<exact-mdns-name>' --codec pcm
```

The example emits ten seconds of 440 Hz left / 880 Hz right audio and changes
volume/mute. Verify discovery names, channel orientation, volume transitions,
clicks/dropouts, and teardown manually or with recording equipment.

**Important:** this development example falls back to hard-coded private device
details if discovery misses the requested name. A fallback connection is not a
discovery test and may target the wrong device. Stop rather than treating the
fallback as successful discovery; for reproducible qualification, the harness
needs an explicit-address/no-fallback mode. The same caution applies to other
`play_*` examples that choose the first discovered device or use development
addresses.

Run the ALAC variant only on the intended supported target:

```sh
RUST_LOG=airplay2=info cargo run --example verify_stereo -- \
  --device '<exact-mdns-name>' --codec alac
```

Neither variant proves buffered TCP, AAC, 24-bit/48 kHz, other firmware, or other
hardware.

## AirPort Express gen 1 qualification ladder

Gen 1 is the next reference device. No existing `play_*` example should be
presented as its automated test driver without first checking that the selected
client actually negotiates RAOP. Record each step independently:

- [ ] Identify exact model/firmware and capture `_raop._tcp` / relevant AirPlay
      discovery records with secrets removed.
- [ ] Verify discovery and RTSP OPTIONS; document authentication and
      Apple-Challenge requirements from this device rather than assuming them.
- [ ] Capture ANNOUNCE/SDP, SETUP transport/timing ports, and RECORD behavior.
- [ ] Establish the supported encryption/codec envelope, starting with 44.1
      kHz/16-bit stereo ALAC unless the device evidence requires otherwise.
- [ ] Verify known stereo output via the host line-in and retain frequency,
      channel orientation, purity, dropout, duration, and startup measurements.
- [ ] Verify volume/mute, timing/recovery, metadata where supported, retransmit,
      flush/track transition, repeated sessions, and teardown.
- [ ] Qualify the Rust receiver separately with an independent RAOP sender.
- [ ] Sanitize the successful and negative scenarios into a versioned gen 1
      surrogate corpus; record known differences and untested behavior.

Do not carry over unverified generalizations from the old guide, such as a slow
OPTIONS response needing a five-second timeout or disabling challenge checking
for a whole implementation family. Capture the actual behavior and fix only the
established mismatch.

## Receiver direction

A Rust sender talking to a Rust receiver is loopback development coverage. To
qualify a receiver:

1. Start the precise RAOP or AP2 receiver/profile with a real audio sink or
   analysis sink and discovery enabled.
2. Connect a separately maintained sender or Apple sender; record its version.
3. Verify the same scenario and audio assertions used for physical receivers.
4. Exercise a second connection/preemption, malformed/out-of-state operations,
   packet loss, disconnect/reconnect, and repeated clean sessions.
5. Record each sender/profile/firmware result separately.

See [independent receiver interoperability](receiver/INTEROP_TESTS.md). At
present there is no completed Apple-sender qualification for the Rust receiver.

## Promotion rules

- Protocol success without decoded/acoustic output is **not** audible support.
- One successful device run updates one device/firmware/scenario row only.
- A physically proven sender does not prove the Rust receiver direction.
- A surrogate is qualified only for scenarios with live differential evidence
  and deterministic sanitized replay.
- Failed tests remain in the evidence ledger with diagnostics; do not remove or
  weaken an assertion just to obtain a support claim.

The complete architecture is described in
[Building real-device-backed surrogates](../docs/device-surrogates.md).
