# Roadmap: complete AirPlay audio client and server

## Scope and decision

Build one reusable Rust implementation for **AirPlay audio** in both directions:

- sender/client and receiver/server;
- RAOP/AirPlay 1 and AirPlay 2;
- discovery, supported pairing/authentication and encrypted sessions;
- PCM, ALAC, and AAC-family formats within each device's advertised envelope;
- realtime/buffered transports and PTP/NTP timing where applicable;
- metadata, artwork, volume, playback/rate control, flush and track transitions;
- reconnect/recovery, long-running sessions, and multi-room;
- versioned physical-device surrogates and independent interoperability tests.

Video, photos, and screen mirroring are explicitly out of scope. “Full” never
means that every codec or mode is forced onto hardware that does not advertise
it; each device must have a complete supported/unsupported capability result.

This is a proposed sequence after the documentation baseline. It does not claim
that the unfinished phases are implemented.

## Strategy

Retain the current sender, live AP2 receiver, protocol primitives, differential
fuzz oracles, `DeviceProfile`, and `diff_express_gen2`. The principal missing asset is
not more feature-shaped code; it is independently validated behavior with
reproducible evidence.

The next physical target is **AirPort Express gen 1**. It establishes the RAOP
path and becomes the second hardware-backed surrogate after the partial AirPort
Express gen 2 profile. AP2 server qualification, additional AP2 devices, and
broader codec claims follow the evidence framework rather than expanding in
parallel without gates.

## Phase 1 — Make evidence enforceable

**Goal:** prevent self-confirming tests and stale notes from becoming support
claims.

- Classify every fixture as real-device, independent reference, synthetic, or
  self-loopback. The existing `tests/captures/*.hex` files are synthetic.
- Replace silent missing-file success and empty capture loops in
  `tests/receiver/capture_replay_tests.rs` with required assertions or explicit
  opt-in hardware suites.
- Add versioned manifests and sanitized golden semantic fixtures. Record exact
  device/firmware, scenario, implementation direction, crate commit, and
  normalization policy.
- Produce machine-readable physical and independent-interoperability reports;
  link the support matrix to those reports.
- Keep deterministic replay in normal CI and physical-device qualification in
  controlled/manual hardware jobs. Publish failure artifacts without secrets.

**Exit gate:** the reported coverage can be traced to evidence, and required CI
fixtures cannot pass by being absent or executing no operations.

## Phase 2 — Generalize the surrogate framework

**Goal:** one live protocol engine, many versioned device profiles, one scenario
runner shared by real differential tests and replay.

- Evolve `src/receiver/ap2/profile.rs` and `Ap2Config` from hard-coded variants
  to validated data-backed manifests with explicit defaults and unsupported
  states.
- Extract reusable comparison/session logic from `examples/diff_express_gen2.rs`;
  retain a thin command-line runner and make device selection explicit.
- Compare discovery, RTSP semantics, plist/TLV types and state, pairing,
  negotiation, RTP/timing, controls, teardown, errors, and recovery.
- Normalize only declared random/variable values. Add timing and network fault
  models separately from semantic parity.
- Requalify the gen 2 profile and label its coverage precisely; keep `Universal`
  clearly identified as synthetic.

**Exit gate:** AirPort Express gen 2 and gen 1 each have a versioned profile and
scenario corpus with live-reference and offline-replay results for their
applicable protocols. Gen 2 may remain partial until its corpus is complete.

## Phase 3 — Prove AirPort Express gen 1 and complete the RAOP path

**Goal:** audible physical sender support plus independent receiver
interoperability, then a qualified gen 1 surrogate.

For the sender:

1. Record exact gen 1 model/firmware and mDNS/RTSP capabilities.
2. Qualify discovery, OPTIONS, supported authentication, ANNOUNCE/SETUP/RECORD,
   ALAC encryption/packetization, NTP/timing, and teardown.
3. Verify known 440 Hz left / 880 Hz right stereo output using the host line-in;
   retain frequency/channel, purity, clipping/dropout, duration, and startup
   latency measurements alongside the protocol trace.
4. After the baseline pass, test volume, metadata, flush/retransmit, reconnect,
   and soak behavior with the same recorded capture settings.

5. Add only evidence-backed compatibility handling in `connection/manager.rs`,
   `streaming/`, and `protocol/raop/`/`protocol/rtp/`.

For the receiver/server:

- Audit and finish `receiver/rtsp_handler.rs`, `session_manager.rs`,
  `audio_pipeline.rs`, RTP receive/timing, ALAC decoding, RSA key handling, and
  audio output backends.
- Qualify with independent senders (Apple/iTunes where applicable and at least
  one separately maintained implementation), not only the crate's own sender.
- Exercise session preemption/rejection, repeated sessions, malformed input,
  loss/retransmission, pause/flush/track transitions, and clean disconnects.
- Freeze successful and negative behavior in the gen 1 scenario corpus.

**Exit gate:** no gen 1 code path relies solely on self-loopback. Physical sender
audio and independent-sender-to-Rust-receiver audio are recorded separately,
and the surrogate passes the declared replay corpus.

## Phase 4 — Qualify and complete the AP2 server

**Goal:** a receiver that works with Apple and independent senders across its
advertised envelope.

- Close issues discovered in `ap2/session_loop.rs`, request routing, pairing,
  SETUP negotiation, RTP receive/decrypt/decode, timing, feedback, and session
  state.
- Test discovery, transient/persistent/password modes as deliberately supported,
  realtime and buffered audio, PTP/NTP, metadata/artwork, volume, rate/pause,
  flush/track changes, preemption, reconnect, and sleep/wake.
- Require decoded-audio quality and timing measurements in addition to protocol
  assertions.
- Run each advertised `Universal` capability or remove/narrow the advertisement;
  distinguish synthetic capabilities from physical-profile behavior.

**Exit gate:** every advertised AP2 receiver capability has independent sender
results and negative-path coverage, or is explicitly removed from the supported
set. Apple-sender qualification is required before claiming a general receiver.

## Phase 5 — Expand AP2 sender and multi-room hardware evidence

**Goal:** extend the proven sender one device and one envelope at a time.

- Start from the working AirPort Express gen 2 realtime PCM/ALAC path; qualify
  buffered TCP and other codec/format claims independently instead of inferring
  them from emulator tests.
- Qualify additional physical AP2 targets (for example HomePod or third-party
  receivers) using the same identity/capture/audio/replay procedure.
- Exercise timing and retransmission under loss/jitter, session recovery,
  back-to-back tracks, long playback, and format renegotiation.
- Qualify synchronized multi-room on physical devices, including dynamic group
  changes and mixed timing/transport combinations actually supported.

**Exit gate:** each support-matrix cell has physical audible evidence and a
corresponding surrogate regression envelope; no blanket “AirPlay 2 supported”
claim is needed.

## Phase 6 — Product hardening and release

**Goal:** a maintainable, secure, documented audio library rather than a large
collection of protocol experiments.

- Reduce oversized stateful modules, remove dead/duplicate paths, and define
  stable client/server APIs, feature flags, capability negotiation, and error
  semantics.
- Correct package metadata and align examples with supported use cases.
- Triage open RUSTSEC issues by version and reachability; enforce dependency,
  formatting, lint, documentation, and cross-platform test gates.
- Continue independent differential fuzzing and add required soak/recovery
  coverage. Publish measured startup latency, dropout, and clock behavior only
  with reproducible conditions.
- Generate release-specific support matrices and mark any regressions by device
  and firmware.

**Exit gate:** all advertised audio roles and capabilities have evidence-backed
support entries; everything else is an explicit unsupported result. Only then
use the unqualified phrase “full AirPlay audio client and server.”

## Reporting rules

- A handshake, encrypted channel, RTP transmission, or `200 OK` is not audible
  support.
- A Rust-sender-to-Rust-receiver test is loopback coverage, not interoperability.
- A profile matching selected responses is a partial surrogate, not an identical
  device.
- A real firmware update requires requalification and must not silently rewrite
  previous evidence.
- Unsupported/rejected capabilities are useful results when they match the
  reference and are documented.

The detailed surrogate workflow is in
[Building real-device-backed surrogates](device-surrogates.md), and the current
claims are in the [device ledger](devices/README.md).
