# AirPort Express gen 1 draft surrogate

## Status

**Draft; not a qualified firmware surrogate and not AirPlay 2.**

The selectable `RaopReceiverProfile::AirPortExpressGen1Draft` models a bounded
legacy RAOP audio envelope, with ordinary UDP and an explicitly selected
separate-socket TCP mode. `RaopReceiverProfile::Generic` remains the ordinary
receiver behavior. A profile selection does not change hardware qualification
status.

No gen 2 implementation has been started by this work.

## Implemented behavior

The draft uses the existing live RAOP parser, negotiated crypto, UDP receive,
reordering, recovery requests, decoding, volume, and playback-owner lifecycle.
After a successfully negotiated SETUP it:

1. sends a real receiver-to-sender timing query from the negotiated timing
   socket to the requested client timing endpoint;
2. services that socket while RECORD is being negotiated; and
3. keeps the same timing service and socket through playback, without
   creating a receive-reader conflict at RECORD.

The receiver accepts no media before the streaming transition in this profile.
Its timing service repeats on a three-second interval. A disconnect, rejected
connection, or owner teardown cancels the clock service with the playback task.

## Tests and reference observations

- `tests/raop_gen1_surrogate.rs` uses real RTSP and UDP sockets, demonstrates
  the early query during RECORD, demonstrates that the generic profile does
  not send it, and verifies actual decoded stereo sample content.
- `tests/raop_live_receiver.rs` exercises ordinary PCM/pause/resume and both
  generic and draft encrypted-ALAC stereo through the shared client path.
- A separately maintained `node_airtunes2` sender negotiated RSA/ALAC through
  the draft receiver using an explicitly configured matching local key pair.
  It decoded **265,760 stereo frames** with the intended channel frequencies,
  negligible crosstalk, and zero concealed packets. This is independent local
  interoperability, not physical AirPort qualification.
- `examples/raop_decode_receiver --gen1-draft` provides a private loopback-only
  example. It never advertises a LAN service or writes its private key. An
  optional matching public-key fixture is for that explicitly selected local
  client/receiver pairing only.

See [sanitized local observation](../tests/captures/airport-express-gen1/airtunes-105.1/draft-local-manifest.json)
and [reference interoperability](raop-reference-interop.md).

## Measured discovery profile

The selected profile now builds the 16 TXT fields observed from the authorized
physical receiver: `txtvers`, `am=AirPort4,107`, `fv=78100.3`, `vs=105.1`,
`vn=65537`, `ch=2`, `cn=0,1`, `et=0,1`, `da=true`, `ek=1`, `pw=false`,
`sf=0x5`, `sr=44100`, `ss=16`, `sv=false`, and `tp=TCP,UDP`. The physical
record omits `md` and `ft`; the profile omits them too. Generic advertisement
remains unchanged. Service names retain the standard twelve-hex-digit
MAC-prefixed friendly-name form with explicit configured identity.

The sanitized [discovery fixture](../tests/captures/airport-express-gen1/airtunes-105.1/discovery-observation.json)
keeps these protocol and version fields, but not hostnames, hardware/network
addresses, session secrets, or other identifiers. `_raop._tcp` remains the
service family; this does not use the gen 2 AirPlay compatibility service path.
The observed `sf` value is retained without claiming an unverified bit-field
interpretation. `tests/raop_discovery_profile.rs` checks every value and the
identifier exclusions.

This is an implemented fragment, not final hardware qualification. Live local mDNS registration and resolution pass with `RAOP_TEST_MDNS=1`
using a synthetic owned service identity. The service advertises the exact 16
fields above and its actual nonzero RTSP port, then unregisters cleanly. Startup
also requires a bounded successful registration rather than hiding registration
errors, and address auto-population is enabled so discovery resolves real host
addresses. Physical status/state transitions and native-client behavior remain
separate qualification tasks.

## Physical capture path and confirmation

An ordinary sink monitor is not automatically the physical receiver's line-in.
Both the Rust client and independent PulseAudio can negotiate and transmit to
the remote receiver while that monitor records silence; that silence is not a
codec or protocol-support verdict.

Read-only inspection identified an available `analog-input-linein` port, distinct
from the microphone ports. Using that already-selected input, without changing
routing, volume, or global settings, the strict RSA/ALAC client received RECORD
200, completed clean teardown, and produced **seven consecutive expected-frequency
stereo 200 ms windows** in a bounded five-second line-in analysis. Raw audio stays
in private scratch, not the repository.

This clears a measurement-path issue; it does not by itself establish recovery
support or complete device equivalence. Source duration, startup buffer timing,
missing audio, and positive-run continuity must be reported explicitly instead
of being inferred from transport acknowledgement.

## Measured loss and recovery behavior

The separately calibrated [recovery investigation](gen1-recovery-calibration.md)
establishes real gen 1 requests and response-sensitive retry behavior over
1-, 4-, and 16-frame gaps. All **197** observed requests were eight-byte
canonical packets (first sequence at offset 4, count at offset 6, count one).
There were **21 requests and 21 full-original responses** across the three
full-original runs; no intentional sequence was requested again. Observe-only
cases kept retrying. Suffix-response results varied and are preserved explicitly,
not treated as a universal negative support conclusion.

All nine physical cases received RECORD 200, exchanged timing packets, executed
their intended loss, and retained the expected background stereo. This verifies
the startup and protocol conditions, **not** recovered-waveform equivalence.
The unchanged 0.95 exact-source correlation gate was not passed by any physical
case; [the report](gen1-recovery-calibration.md#physical-recovered-waveform-comparison)
keeps those failed verdicts and all request timings. Incidental losses and the
non-uniform suffix/retry observations are retained rather than rewritten.

Local receiver calibration independently restitutes exact source PCM and
RSA/ALAC for the designated full-original responses, without concealing the
injected gaps. Optional timestamp-bearing 16-byte request parsing is bounded
local support, not a physical-device observation. Correct RFC-style standalone
timing socket ownership prevents keepalive handling from suppressing unsolicited
receiver recovery traffic. Earlier zero-timing and unacknowledged-RECORD cases
are rejected attempts, not negative support evidence.

The current receiver tracks outstanding retransmission sequences independently
of concealment. Receipt clears only the matching sequence; concealment does not
invent receipt. The local profile waits 15 ms, retries at 100 ms intervals,
retains requests for 1.2 s (about 12 retries, as measured on the device), and bounds state to 64 sequences. Pause and flush
clear it. Generic grouped requests retain their prior behavior. Local 1-, 4-,
and 16-frame full-original cases each restore **132,352 stereo frames** without
concealment. The validated [replay comparison](gen1-recovery-replay.md)
preserves the two remaining request-field differences, distinct ordering and
suffix/incidental-loss behavior. This is measured recovery behavior, not a claim
of arbitrary timing equivalence or of physical recovered-speaker audio.

The TCP media topology and framing contract is documented separately in
[gen 1 TCP references](gen1-tcp-reference-contract.md). Its separate audio
socket is not RTSP interleaving: RTSP control remains open and a new outgoing
TCP audio connection uses the negotiated port. Complete RTP is framed with
`$`, channel zero, and a big-endian length that includes the RTP header.
Default production-client transport remains UDP; TCP selection is an explicit
opt-in path and is never inferred from discovery alone.

A real physical TCP exchange received strict-CSeq **200** responses for
OPTIONS, ANNOUNCE, SETUP, RECORD and TEARDOWN. The separate audio socket
connected and exactly one **44-byte RTP frame**, with `$` length `0x002c`, was
written only after RECORD. Missing UDP ports were not replaced with remembered
defaults, and the bounded absence of timing queries was not treated as proof
of support or of clock synchronization. That proves the negotiated
socket/write and lifecycle, **not audible TCP playback**, sustained timing,
recovery or codec-clock fidelity. The initial 14 local source tests now extend
to 24 with generated-tone and negotiated-encryption checks; sampled playback
still needs its own measured hardware step.

The local gen 1 TCP receiver is covered by `tests/raop_tcp_receiver.rs`: **7
passing cases** validate real negotiated RSA/AES/ALAC decoding, exact decoded
stereo content, UDP timing before and after RECORD, bounded framing,
pre-RECORD rejection, missing/wrong keys, malformed input, partial EOF,
preemption, and owned cleanup. Parent integration also passes the ordinary
receiver and recovery suites. The separate
[local TCP receiver notes](gen1-tcp-surrogate.md) state its remaining envelope.
This socket is explicitly selected by this profile; generic TCP SETUP still
returns **461**. The bounded TCP receiver currently negotiates ALAC
stereo, encrypted or not, maintains UDP timing before and after RECORD, and accepts
negotiated TCP media when UDP sync is omitted, as in the pinned ordinary
PulseAudio TCP path. That is reference-derived timing independence, not proof
of clock synchronization. RECORD acknowledgement, decryption when keys were
negotiated, and valid framing are still mandatory. There is no UDP audio fallback, and no
claim here of TCP PCM support, a third-party Pulse/iTunes TCP pairing, or
physical receiver qualification. No hardware or acoustic equivalence is
inferred from local decoded packets.

## Physical driver findings

The physical gen 1 plays both the Rust fuzz driver's PCM/RSA-ALAC streams and, with strict RECORD acknowledgement required, the production public client. Incoming receiver timing is serviced by a dedicated receive-driven UDP worker, rather than the old 100 ms control poll. Two repeat production sessions per codec each produced 15 contiguous 200 ms stereo windows.

These are protocol-path and driver observations, **not** evidence that the
surrogate's profile is firmware-identical.

## Configured peer verification

The client has an explicit opt-in verification path. Supplying
`RaopRtspSession::with_expected_server_mac` requires a matching unprefixed
Apple-Response at OPTIONS. A configured `rsa_public_key` is used for both peer
verification and AES-key wrapping; it is not silently replaced by the hardware
default. A missing signature or one from a different key fails before ANNOUNCE.
No alternate authentication fallback is attempted.

This does not make discovery or identity acquisition automatic. Without that
explicit peer identity, legacy behavior is preserved and is not presented as
authenticated. `AirPlayDevice::raop_peer_mac()` exposes normalized discovery
identity, and `RaopRtspSession::with_discovered_peer` can explicitly opt a
selected discovered peer into strict verification. A missing or nonconforming
identifier returns an error; it doesn't guess another identity or silently skip
verification. Discovery text by itself is not proof of trust.

The integration test in `tests/raop_auth_integration.rs` covers the accepted
configured peer, a signature from the wrong key, a missing required response,
discovery-derived identity selection, and that legacy compatibility boundary.

## Live physical/draft differential

The [sanitized differential artifact](../tests/captures/airport-express-gen1/airtunes-105.1/draft-differential.json)
preserves nine measured scenario observations and their two different audio modalities:
physical line-in versus locally decoded PCM samples.

| Scenario (input duration) | Observed result |
| --- | --- |
| ALAC and PCM startup | Both negotiated to RECORD 200, with intended physical and local stereo tones |
| Duplicate packet, one second | Negotiated behavior matched, but the physical whole-capture audio had asymmetric 50 Hz contamination and did not pass the strict tone check |
| Duplicate packet, three seconds | Negotiated behavior matched and both stereo measurements passed |
| Swapped packet pair | Negotiated behavior and intended stereo matched |
| Forced single-packet gap, both response formats | No receiver recovery request was recorded on either endpoint in the bounded case; this does **not** demonstrate retransmission acceptance or format support |
| Native PAUSE | 501 on both physical and draft receivers |
| FLUSH followed by RECORD | 200 followed by 455 on both physical and draft receivers |

Eight of nine normalized control comparisons matched. The anomaly above is kept
as a distinct weaker/contaminated audio observation, not erased by the later
clean three-second test. This does not make the profile a complete or qualified
replacement for the gen 1 firmware. The comparator has offline regressions that
reject erased status, phase, packet-order and recovery-request differences.

## Offline semantic replay

The [executable replay runner](gen1-replay.md) implements the bounded scenarios
against fresh loopback receivers with fresh ephemeral keys. A parent-side run
matched all **nine local semantic transcripts**, with measured decoded stereo,
exact negative control statuses, and preserved duplicate observations. This is
not physical acoustic or complete firmware qualification. The TCP reference
contract is separately documented in [gen1-tcp-reference-contract.md](gen1-tcp-reference-contract.md).

Inspect the bounded, secret-free scenario plan without contacting any receiver:

```sh
python3 tools/raop_surrogate_diff.py --replay-plan \
  tests/captures/airport-express-gen1/airtunes-105.1/draft-differential.json
```

The plan preserves each scenario's requested source duration, expected statuses,
audio observations and actual failures. This is a semantic scenario replay plan,
not a byte-for-byte replay of captured encrypted traffic. Live execution still
uses fresh crypto material and real RTP/UDP negotiation, with separate physical
line-in or locally decoded audio validation. The one-second duplicate audio
exception is retained; it is not normalized into a successful observation.

`--self-test` validates that the replay reader rejects invalid durations,
profiles and unknown cases, and that the control comparator does not hide real
status, order, or recovery differences.

A live comparison (`--physical-target`) also needs `--capture-target`, the
PipeWire source wired to the device's line output. A run of eight scenarios
against the device (sync/timing before RECORD in ALAC and PCM, duplicate, reordered,
full and suffix recovery, pause and flush then resume) matched the local draft
receiver's normalized control transcript in every case.

## Remaining qualification work

- Complete mDNS registration and stateful status transitions in both directions,
  including TCP availability and discovery of the user-local surrogate.
  Stable TXT fields now have physical evidence; their runtime behavior remains
  under validation.
- Exact receiver timing cadence, timing tolerances, and startup/header differences.
- Imperfect network behavior, retransmission acceptance, pause/resume and
  reconnect behavior across the full physical matrix.
- All supported and rejected SDP/RTSP variations.
- Physical versus surrogate differential reports for every selected scenario.
- Deterministic CI replay of the full selected semantic corpus.
- Production public-client stability and additional device/state coverage.
  Strict PCM/RSA-ALAC playback has been measured twice per codec; continue
  control, timeout, and unsupported-operation fuzz cases.
- Bit-perfect or faithful acoustic rendering. The current audible measurements
  are frequency/channel checks over ambient line-in observations, not a
  low-noise audio-fidelity claim.

A qualified surrogate needs the named scenarios matched against hardware,
with retained normalized evidence and explicit results for failures and
timeouts. Until then, `draft` must remain visible in configuration and reports.
