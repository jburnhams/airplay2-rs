# AirPort Express gen 1 qualification

## Identity and scope

| Field | Observed value |
| --- | --- |
| Model | `AirPort4,107` |
| Server / `sourceVersion` | `AirTunes/105.1` / `105.1` |
| Firmware | `78100.3` |
| RAOP endpoint | TCP port 5000; address literal deliberately omitted |
| Audio envelope | 44.1 kHz, 16-bit, stereo; PCM and ALAC (`cn=0,1`) |
| Encryption | Unencrypted and RSA (`et=0,1`); `ek=1` |
| Password | Off by default (`pw=false`); tested when set, see below |
| Transport | `TCP,UDP` |
| Status | `sf=0x5` |
| Metadata discovery flag | `da=true`; no `md` key was present |
| Reference date | 2026-12-20 |

The mDNS service also exposed a link-local IPv4 address, but a direct connection
to it timed out from the test host. Name resolution supplied a routable IPv4
address, which was used for the successful RTSP probe. Tests must prefer the
routable address and must not change global host routing for this device.

No MAC address, serial number, pairing material, session keys, or network address
literal is included in this note. The friendly test name is retained separately
in the test operator's local run configuration.

## Observed unauthenticated behavior

The following probe was sent over the routable connection:

```text
OPTIONS * RTSP/1.0
CSeq: 1
User-Agent: iTunes/12.0 (Macintosh)
```

The physical receiver returned:

```text
RTSP/1.0 200 OK
Public: ANNOUNCE, SETUP, RECORD, PAUSE, FLUSH, TEARDOWN, OPTIONS, GET_PARAMETER, SET_PARAMETER, POST, GET
Server: AirTunes/105.1
CSeq: 1
```

This is a protocol observation only, not a playback result.

## Authorized administrative restart

The direct legacy restart operation was verified on this device: an authenticated
`acRB` property with an empty byte value, streaming mode, and request flags `0`.
It was sent alone, not through the apply helper that also adds `acFN`. The direct
operation's response timed out while ports 5000 and 5009 became unreachable;
they became reachable again about nine seconds later. That observed interruption
is evidence of a service restart, not evidence that audio playback passed.

The earlier apply-style operation was also accepted by ACP, but produced no
observed service outage. That acknowledgement must not be reported as a verified
reboot. The unrelated `acRF` factory-reset marker was not sent and network
configuration was not intentionally changed. Admin credentials are not recorded
here or in the surrogate corpus.

A passing sender qualification must still measure a fresh post-restart media
stream rather than infer it from this restart procedure.

## Host line-in calibration

The host exposes an `ALC1220 Analog` stereo capture source through PipeWire.
A three-second signed 16-bit little-endian, 44.1 kHz stereo baseline produced
529,200 bytes (264,600 interleaved samples, or 132,300 stereo frames).

Ambient baseline measurements were:

| Metric | Value |
| --- | --- |
| Peak absolute sample | 2,015 |
| RMS | 465.027 |
| Nonzero samples | 264,262 / 264,600 |

The input is therefore not digitally silent without playback. Qualification
must compare the known 440 Hz left / 880 Hz right tones against this ambient
baseline and measure dominant frequencies, channel orientation, clipping,
dropouts, and duration rather than treating nonzero input as audio success.

The current `pw-record --sample-count` invocation wrote the exact expected file
but returned exit status 1. Automated capture tooling must validate file
length/format and record the tool status instead of assuming either zero exit
means valid data or nonzero exit means no recording.

## Implementation findings tied to qualification

The initial code audit and live session attempt found:

1. `RaopSessionImpl` advertised client control/timing ports `0`, opened UDP
   sockets only after `RECORD`, had no timing socket, and did not provide a
   paced contiguous source-to-RTP pipeline.
2. SDP origin used `0.0.0.0` instead of the actual RTSP local address.
3. The hard-coded Apple RAOP RSA modulus was invalid. OAEP-SHA1 is intentionally
   retained, matching the independent receiver reference. The authentic Apple
   public key is 2048-bit; the previous code assumed 1024-bit RSA and panicked
   while parsing the corrected key.
4. The authentic public modulus and a known-answer SubjectPublicKeyInfo SHA-256
   fingerprint (`e14bc3d4793ca6f8be156fc07c4d41ef22faa082fb88308f3d8426daa5a39ede`)
   were introduced with a regression test. This is an implementation correction,
   not yet evidence of device audio.
5. The receiver formerly dropped the negotiated SDP parameters and never started
   the RTP decode path. It now persists them and starts real media processing.
   The default build enables the native decoder feature so compressed ALAC does
   not fall through to the uncompressed-escape-only implementation.

## Reproducibility evidence so far

- Physical playback from built-in AirPlay on an iPhone/iPad produced strong
  stereo line-in audio after approximately 13 seconds, but was heavily clipped.
  This proves the reference device and capture path, not the Rust sender.
- **Physical Rust playback now works for unencrypted PCM and RSA-encrypted
  ALAC through the production `raop_connect` example.** Both paths measured
  strong 440 Hz left / 880 Hz right channel power. The device still did not
  acknowledge RECORD within the then-500 ms bounded override interval (the device in fact answers after about 0.5 s; see the qualification checklist);
  this override is separate from strict acknowledgement behavior. Captures
  reach signed-16-bit peaks and are not fidelity qualification measurements.
- The critical sender timing role is to respond to the receiver's `0xD2`
  timing requests. The production session now distinguishes those requests
  from `0xD3` responses, echoes the request transmit time in a timestamped
  response, and stops interpreting requests as invalid remote clock offsets.
  Three inbound queries are observed during a three-second physical stream.
- Gen 1 accepts ANNOUNCE, SETUP, and an initial volume change with `200 OK`, and
  allocates UDP ports 6000/6001/6002. Bounded `RECORD` acknowledgement remains
  an acknowledged-device compatibility quirk, not a false `200 OK` or a test
  bypass omitted from the hardware configuration.
- A twelve-case supported hardware matrix (three seconds of tone per case,
  receiver-readiness precondition, real UDP and full line-in measurement) gave
  ten stereo-tone passes. Accepted variants included baseline ALAC and PCM,
  four request-target forms, early session identity, no initial interleaved
  field, omission of pre-RECORD sync, an additional initial timing request,
  and sync without the extension bit. Zero and 11,025-sample initial latency
  both failed to produce the required tones; the production 66,150-sample lead
  is deliberate. The additional sender timing request increased measured
  frequency impurities and is being removed from ordinary startup rather than
  adopted as a correctness gate. Raw case results remain in `target/raop-fuzz`.
- The owned Rust sender↔receiver integration tests pass for unencrypted PCM
  **and** RSA-encrypted ALAC, measuring decoded stereo frequencies after real
  RTSP, UDP, encryption, and decoding. A separate owned PAUSE/resume test
  verifies suppressed output and subsequent stereo continuation. The source
  API also streams 35 complete frames plus a three-byte final fragment through
  a blocking, bounded-prefetch reader, returns true EOF and source errors, and
  answers a real receiver timing request during a 250 ms blocked source read.
  Direct negotiated media-port discovery is exposed rather than inferred ports.
  These are loopback development checks, intentionally separate from hardware proof.
- Receiver playback also performs bounded sequence reordering, duplicate and
  stale suppression, time-limited gap concealment, and cached control-channel
  recovery. A real missing sequence is requested, recovered, and decoded in
  order; the source-side worker likewise returns cached RTP while idle. Its
  full-original-packet retransmission wrapper is reference-confirmed but still
  requires physical-device impairment comparison. Playback tasks have one
  current owner and are aborted/joined on preemption, disconnect, or shutdown;
  stale connection cleanup cannot terminate replacement playback.
- The physical Apple-Response was successfully decoded as a raw PKCS#1 v1.5
  signature over the 16-byte challenge, receiver IP address and MAC address,
  padded to 32 bytes. That public signature vector has a deterministic test;
  no session key or private capture is committed.

## Reference observations

A separately built OwnTone 29.4 sender was also exercised against this device
with the known stereo WAV and preserved sender SDP. It negotiated RSA-ALAC,
received the 6000/6001/6002 UDP ports, then received `500` at RECORD and `200`
at TEARDOWN. Its expected frequency-dominant stereo windows did not pass the
physical capture check. That independently reproduced exchange is retained as
a **partial** observation in `tests/captures/airport-express-gen1` (session
material, addresses, and audio are excluded), not as a completed surrogate.

The operator later reported working built-in AirPlay playback on the iPhone/iPad
through this device again. That establishes a useful currently working reference and
means the hardware must not simply be declared broken. It does not by itself
verify the Rust sender or the earlier relay's mutations. A current comparison
must preserve SDP and reflect the observed discovery profile. No factory reset
was performed.

## Qualification status

- [x] Physical identity and discovery envelope recorded.
- [x] Routable RTSP OPTIONS `200 OK` and method/header identity recorded.
- [x] Host analog stereo line-in and baseline timing/sample format established.
- [x] Strictly acknowledged RECORD/TEARDOWN with unencrypted PCM on 2026-12-21:
  `RECORD 200` arrived about 0.5 s after the request (the earlier 500 ms bound was
  just too short), teardown completed, and the line-in capture at reduced gain
  showed 440 Hz left / 880 Hz right, unclipped. RSA-encrypted ALAC measured the same way (strict RECORD 200, correct
  channels, unclipped, peak 7548).
- [x] Physical PCM stereo output measured against the baseline.
- [x] Physical ALAC stereo output measured against the baseline.
- [x] Twelve-case supported protocol matrix executed on real hardware; ten
  measured passes and two failing initial-latency cases retained as evidence.
- [x] Owned Rust sender↔receiver decoded PCM for unencrypted PCM and RSA-ALAC.
- [x] Owned PAUSE/resume output and playback-task teardown behavior.
- [x] Owned bounded-source clock/EOF/error and ordered packet-recovery tests.
- [x] Retained initial/current receiver volume, metadata, artwork and progress;
  non-finite volume updates are rejected and decoded audio is explicitly
  pre-volume. Advertised codecs/encryption reflect configured receiver support.
- [x] Physical pause and resume from this sender: FLUSH pauses, and media resumes
  without a second RECORD (the device answers PAUSE with 501 and a repeat RECORD with
  455). Checked on line-in with `RAOP_PAUSE=1` in `examples/raop_connect.rs`.
  Audio still buffered in the device is dropped by the FLUSH.
- [x] Physical retransmission: the device asks with `80 d5 00 01 seq count` and
  takes the resend only on the control port. With 120 packets dropped on purpose,
  each was requested once, resent, and the line-in recording had no gaps.
- [x] Physical volume, metadata and artwork are accepted (200). Volume below
  -30 dB mutes, so this sender clamps to -30 dB unless muting.
- [x] Physical reconnect: back to back, and straight after a killed sender. A
  second sender during playback is refused with 453.
- [x] Owned rejected-session safeguards, idle-session expiry, explicit
  malformed-RTSP failure and session release, and bounded client TCP I/O.
- [/] Bounded receiver reorder/gap handling and bidirectional recovery tests.
- [ ] Isolated invalid/impairment hardware matrix (the earlier rapid matrix was
  rejected as independent evidence because sessions needed recovery waits).
- [ ] Full independent/reference comparison and completed surrogate corpus.
- [x] Sanitized deterministic partial gen 1 semantic profile and offline schema
  replay. The twelve-case observation summary and its private-report hash are
  retained; full protocol replay and media qualification are explicitly absent.

Physical gen 1 PCM and RSA-ALAC playback is proven under the documented
strict-RECORD condition (2026-12-21); the earlier bounded-override runs were just a too-short 500 ms wait. Complete device-surrogate qualification
remains open until the recovery, replay, and control requirements above pass.

## Idle sessions and source pacing (2026-12-31)

Measured on line-in:

- The device ends a session which gets no audio for about 30 to 35 s, paused or
  not. RTSP requests do not prevent it; one packet of silence every 5 s does, and
  the sender now sends that. After a 90 s pause or idle gap audio carries on.
- Idle gaps of 0.2 to 15 s in `stream_audio` give a single silence and no
  further breaks.
- `stream_audio_source` slept a packet's length after each packet, so it ran
  slower than real time and played in bursts of about 1.5 s. It now sends to a
  timetable.

## Password (2026-12-31)

Set as `auNP` over the admin protocol (a string without a trailing NUL), applied
by a restart, then removed. The device advertises `pw=true` and challenges with
`Digest realm="raop" nonce="..."`, with no comma between the two. It accepts the
user `iTunes` with lowercase hex and refuses uppercase. After the sender was
fixed for both, the right password played PCM and RSA-ALAC on line-in, and a
wrong or missing one was refused with no sound.

## RTSP fuzzing

`tools/raop_rtsp_fuzz.py` sends 303 seeded cases (unusual and damaged requests
in each session state) to the device and the draft receiver and lists where the
replies differ. What the device does, now copied by the draft profile:

- `SET_PARAMETER` and `GET_PARAMETER` before SETUP: 455. Without a
  `Content-Type`: 400. Unsupported parameter type: 456. Unknown parameter: 451.
- Unusable ANNOUNCE (codec, rate, channels, content type, key, SDP): 406. A
  second ANNOUNCE before SETUP is accepted.
- ANNOUNCE or SETUP after SETUP: 455. Unusable Transport: 456.
- FLUSH without a numeric `rtptime`: 400.
- PLAY: 501. GET: 400.
- RECORD is answered only once the sender's clock is running; without sync and
  timing packets a RECORD with no RTP-Info got no reply.

The draft profile also frames RTSP as the device does (`gen1_wire.rs`):

- Replies carry `Server: AirTunes/105.1` with the device's header order, `Session:
  1`, `Audio-Jack-Status`, `Audio-Latency: 15409` and, on FLUSH, `RTP-Info:
  rtptime=0`. `CSeq` is echoed as sent and left out if the request had none.
- The request line needs a method and a URI; the protocol version is ignored.
  Unknown methods get 501. Lines may end in LF, and a header without a colon is
  skipped.
- The connection closes on a one-word request line, headers over 4096 bytes, a
  negative `Content-Length`, or an `Apple-Challenge` that is not 16 bytes of
  base64. A lone-CR request, a NUL in the headers or a huge body gets no reply.
- A valid `Apple-Challenge` is answered on every method.

Clock and resends, also copied:

- After SETUP the device is silent. RECORD starts its timing queries, but only
  if the sender has already sent a timing request (which gets no reply). It asks
  twice, then every 510 ms, and answers RECORD once a query is answered; without
  one, RECORD never gets a reply. Later queries come about every 2.5 s.
- A missing packet is asked for every 100 ms, about 12 times.

The device also answers TCP SETUP with 200 after an unencrypted ANNOUNCE, and
accepts a control port above 65535; the draft receiver does both.

Not copied: the 20 to 30 seconds it can stop answering after an unanswered
request.

### Output latency

Measured on the line-in as time from the first packet sent to the tone, with the
sender's sync lead varied: 1.5 s lead gave 1.733 s, 2 s gave 2.238 s, so the
device adds about 0.235 s (nominally 11025 frames), not the 15409 it reports in
`Audio-Latency`. A 0.5 s lead gave 0.933 s, so short leads are not honoured
exactly.
