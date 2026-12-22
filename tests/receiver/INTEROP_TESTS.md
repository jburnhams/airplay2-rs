# Independent receiver interoperability

## Current status

The Rust receiver has substantial unit and loopback coverage, but **no completed
Apple-sender or independent-sender qualification is recorded**. “Pending” means
not tested against the documented procedure; it does not mean unsupported or
working.

Self-loopback coverage can be run with:

```sh
cargo test -p airplay2 --test receiver_emulation_tests
```

This connects the crate's sender to its live AP2 receiver and must not be entered
in the independent matrix below.

| Sender | Applicable receiver path | Version/OS | Current result |
| --- | --- | --- | --- |
| Apple Music / iTunes | AP2 and/or RAOP, as selected | To record | Not qualified |
| iOS/iPadOS AirPlay audio | AP2 | To record | Not qualified |
| macOS system AirPlay audio | AP2 | To record | Not qualified |
| OwnTone | RAOP and AP2 paths supported by the selected build | To record | Not run |
| pyatv | Paths supported by its selected AirPlay implementation | To record | Not run |
| Roon or another independent sender | Declare RAOP/AP2 explicitly | To record | Optional, not run |

Shairport Sync is useful as an independent **receiver/code oracle** for sender
and differential tests; do not list it as a sender without identifying the
actual separate sending component.

## Harness boundary

`examples/receiver.rs` constructs `receiver::AirPlayReceiver`, not
`receiver::ap2::AirPlay2Receiver`; running it is not an AP2 interoperability
test. Neither that example nor the Rust sender-to-receiver tests are a completed
one-command independent-sender qualification harness.

Before recording AP2 results, start an `AirPlay2Receiver` with an explicitly
selected `DeviceProfile`, discovery enabled, and an audio event/output sink.
For RAOP results, use the RAOP receiver and record its actual supported decode,
authentication, encryption, and output configuration. The first harness task is
to make this setup reproducible and produce a machine-readable run report.

## Required run metadata

Record for each run:

- crate commit, feature set, selected receiver/profile and configuration;
- sender application/project and version, host device and OS;
- receiver firmware/identity when testing another physical receiver;
- discovery method, protocol generation, pairing/auth mode, and password mode;
- codec, sample rate, bit depth, channels, realtime/buffered transport, and
  PTP/NTP timing as applicable;
- audio sink and analysis/listening method;
- scenario steps, duration, packet-loss/network conditions, and fixed seeds;
- sanitized logs/reports and exact pass/fail/unsupported outcomes.

Never commit pairings, private keys, PINs, session/audio keys, serial numbers,
personal names, or unredacted network captures. See the
[capture rules](../captures/README.md).

## Qualification procedure

### 1. Discovery and identity

- Start only the intended receiver/profile and audio sink.
- Confirm the independent sender discovers the correct pseudonymous name and
  receiver type.
- Save the relevant mDNS service/TXT and `GET /info`/RTSP capabilities in a
  sanitized semantic report.
- Verify that every advertised capability is intentional. Do not enable flags
  merely to make a sender attempt an unimplemented path.

### 2. Pairing and session negotiation

- Exercise each deliberately supported transient, persistent, and password
  pairing mode separately.
- Record rejection behavior for unsupported modes.
- Verify encrypted RTSP, SETUP phases, event/timing/data/control channel setup,
  and the resulting negotiated envelope.
- Test reconnect with and without stored pairing as applicable.

A successful handshake is progress, not yet playback support.

### 3. Audio and control

Use a known stereo source (for example 440 Hz left and 880 Hz right), then verify:

- both channels and their orientation;
- sample format/rate and expected decoded duration;
- audible output or captured decoded PCM quality, startup latency, gaps and
  dropouts;
- volume and mute behavior;
- metadata, artwork and progress only when advertised/supported;
- pause/rate/flush, seek/track transition and resume behavior;
- realtime and buffered modes separately, not as interchangeable passes.

Retain timing/quality measurements with test conditions; do not use subjective
phrases such as “clean” without an observation or metric.

### 4. States, faults, and cleanup

- Stream-only versus full teardown and repeated back-to-back sessions.
- Connection preemption/rejection by a second sender according to profile policy.
- Sender disappearance, timeout, reconnect and receiver restart.
- Unsupported method/format and malformed/out-of-state requests.
- Delay, jitter, loss, retransmission and clock recovery under recorded network
  conditions.
- Sleep/wake and longer-duration playback after the basic path is stable.
- Clean resource release: no orphan pairing, sockets, decoders, or audio output.

### 5. Freeze a replay artifact

For each successful or intentionally rejected scenario:

1. Save a sanitized semantic input/state/expected-output bundle with provenance.
2. Add deterministic assertions that fail if the required fixture is absent or
   performs no operation.
3. Preserve normalizable variable fields separately from semantic differences.
4. Link the evidence from the [device ledger](../../docs/devices/README.md).

The ordinary loopback suite may reuse the scenario, but only the independent run
can establish independent interoperability.

## Reporting results

Use one result per exact row/scenario:

- **Pass — independent audio**: protocol and decoded/acoustic audio assertions
  passed against the named sender/version and receiver configuration.
- **Protocol only**: named handshake/control steps passed; not a playback claim.
- **Fail**: include request/state, observed/expected result, logs and diagnostics.
- **Unsupported by design**: sender/receiver intentionally rejected an
  unadvertised capability and the rejection behavior was verified.
- **Not run**: no result; never silently omit a failed historical attempt.

The target architecture and device-surrogate promotion gates are in the
[roadmap](../../docs/roadmap.md).
