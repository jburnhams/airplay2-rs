# Gen 1 separate-TCP receiver: local proof and limits

## Status

This is a **bounded local legacy RSA/AES/ALAC receiver spike**, not a complete
AirPort Express or AirPlay surrogate. Validation is exclusively on `127.0.0.1`
with ephemeral ports and freshly generated keys. It requires no discovery,
device administration, physical audio, routing changes, or gen 2/AP2 path.

Only `RaopReceiverProfile::AirPortExpressGen1Draft`, together with the explicit
SETUP offer `RTP/AVP/TCP;unicast;interleaved=0-1;mode=record`, selects this
route. Generic UDP behavior and public construction APIs are unchanged by the
TCP additions. A generic-profile TCP offer receives
`461 Unsupported Transport`; there is no transport-based automatic UDP
fallback. Discovery capability and transport readiness are separate; the
parent owns discovery evidence including `tp=TCP,UDP`.

## Actual socket and media path

RTSP remains on its original connection. During SETUP the receiver allocates a
**new, separate `server_port` listener**, to which the source subsequently opens
its outgoing TCP **audio** connection. UDP control and UDP timing ports are
pre-bound as independent services belonging to the same playback owner.

The audio connection accepts only `$`, channel zero, followed by a 16-bit
big-endian length of the complete RTP packet, including its RTP header. The
existing `RaopTcpDecoder` handles fragmentation, coalescing, profile bounds,
and its fixed whole-queue budget. Ordinary complete RTP never assumes that a
UDP retransmission wrapper was framed as audio.

The negotiated media supply must be real RSA-wrapped AES key/IV material and
16-bit stereo ALAC at 44.1 kHz, with 352 sample frames per packet. Missing key
material is rejected during the handshake rather than inferred or accepted
unauthenticated.
The existing SDP parser, AES decryptor, RTP parser, native ALAC decoder,
`RealtimeReorderBuffer`, and `ReceiverEvent::AudioData` event are used.

Eight generated wrapped/encrypted RTP/ALAC packets, including a reverse-order
cold burst, split input, and coalesced writes, produced all eight exact expected
stereo PCM payloads (352 stereo sample frames per packet). The test uses the
public `RaopRtspSession` and `RaopStreamer` with CPAL ALAC encoding; it is not a
fixed RTSP transcript or a decoder-only mock.

## Activation, timing, control, and recovery

- A successful receiver-side RECORD watches its own session state before
  allowing packets into decode. Pre-RECORD bytes are consumed/bounded and then
  discarded, not queued for later publication. The test observes no PCM before
  RECORD. The strict local RTSP source also refuses a RECORD acknowledgement
  without its required CSeq and remains in `RaopSessionState::SettingUp`; the
  ordinary receiver response itself is not a way to know whether an external
  client's response parser rejected that acknowledgement.
- Native UDP timing works before and after RECORD, with exact sequence and
  valid 32-byte responses tested. Four native timing requests sent to the UDP
  **control** service receive responses from its separate UDP **timing**
  service. The response is generated using the existing native timing builder,
  not byte substitutions.
- A complete native UDP `SyncPacket` is retained when supplied; no RTP/NTP
  timestamp field is invented. Sync updates the optional timing reference but
  is not an authorization prerequisite for the TCP decoder. The pinned
  `PulseAudio` TCP implementation does not provide a UDP sync; valid negotiated
  decryption and a real RECORD can therefore admit audio without one. Wrong
  negotiated keys and media before RECORD still fail. This is loopback timing
  behavior, not proof of clock synchronization or measured hardware-clock drift.
- Cold-start ordering has a hard bound of 32 successfully validated RTP
  packets, with periodic release through the existing native reorder path.
  Later packets use the same bounded ordered recovery mechanism. A larger cold
  burst closes instead of growing an unlimited queue. The tail of a native
  reorder buffer may remain queued until later audio or native gap processing;
  EOF does not fabricate missing audio.
- An unresolved TCP RTP sequence gap is aged across regular packet arrivals,
  not reset every time a younger packet arrives. The test skips a real packet,
  sends subsequent real packets at 8 ms intervals, and checks a native `D5`
  recovery request for the skipped sequence. A validated UDP `0xD6` wrapper
  carrying that original encrypted RTP packet is removed at the UDP control
  boundary; the recovered ALAC payload decodes to exact expected stereo PCM.
  This wrapper and its recovery path are **not** ordinary TCP stream audio.

The playback task owns the listener, accepted stream, UDP helpers, decryptor,
reorder state, and decoder. Valid TEARDOWN, RTSP disconnect, server stop,
SETUP preemption before accept, framing failure, and incomplete TCP EOF cancel
that owned lifecycle. Tests check actual TCP EOF/reset, rebind UDP ports, and
observe refusal of subsequent audio-listener connections. There is no
independent competing audio task or hidden UDP-audio mirror.

## Bounds and exclusions

- Bad audio channel, short/truncated RTP, a 70,000-byte queued stream, malformed
  recovery, and EOF with a partial packet cannot publish fabricated audio.
  Fatal media framing errors close the owned media circuit without relaxing
  the fixed framing budget.
- Wrong negotiated AES material produces no decoded audio. It is rejected by
  the real decryptor/decoder, not installed as a substitute key.
- Partial RTSP does not receive a response before the header terminator, while
  a following coalesced request is still decoded independently. A declared
  body of 16 MiB plus one byte exceeds the existing server-codec bound and is
  rejected without receiving that promised body. EOF or response errors may not
  be silently counted as successful partial-request retention.
- Recovery is strictly at the negotiated UDP control protocol boundary. TCP
  packet framing failures cannot be repaired by silently reconnecting or
  falling back to UDP audio. Infinite wait/reconnect behavior, physical sink
  timing, and qualification against actual AirPort/PulseAudio/iTunes senders
  are outside this spike.
- No physical receiver, phone/relay, discovery client, remote sender, or audio
  routing was contacted. No hardware qualification or missing-device evidence
  is inferred from the passing loopback tests.

## Frozen local verification

From the exact delivered frozen validation root:

```text
CARGO_TARGET_DIR="${TMPDIR:-/tmp}/gen1-tcp-finish-target \
  cargo test --manifest-path Cargo.toml -p airplay2 \
  --test raop_tcp_receiver --test raop_gen1_surrogate \
  --test raop_live_receiver --lib --features decoders -- --test-threads=1
cargo fmt --manifest-path Cargo.toml --all -- --check
CARGO_TARGET_DIR="${TMPDIR:-/tmp}/gen1-tcp-finish-target \
  cargo clippy --manifest-path Cargo.toml --workspace --all-targets \
  --all-features -- -D warnings
```

All eight cases in `raop_tcp_receiver` exercise locally: real RSA/ALAC round
trip, generic TCP `461 Unsupported Transport`, missing-key TCP SETUP
`400 Bad Request`, bounded partial and coalesced RTSP, framing/EOF cleanup,
wrong key and malformed RECORD acknowledgement, preemption, and gap survival
with full-original recovery. The final validation log and count are provided
next to the frozen source bundle. No commit, fixture update, or integration
capture is included.

## Parent integration: selective relative paths

```text
src/receiver/raop_tcp.rs
src/receiver/raop_playback.rs
src/receiver/server.rs
src/receiver/session.rs
src/receiver/rtsp_handler.rs
src/receiver/mod.rs
tests/raop_tcp_receiver.rs
docs/gen1-tcp-surrogate.md
```

**Do not overwrite the whole parent `raop_playback.rs`, discovery, or auth
files.** Copy the additive TCP constructor/reader/helpers only where needed;
retain the parent's current UDP `unresolved_gap_since`/singleton-request
implementation. The frozen UDP section already incorporates the corresponding
parent logic validated during this spike. Select the scoped server/session
SETUP, profile gating, and RECORD wire-up differences against the parent's
current APIs. `receiver_manager.rs`, `control_receiver.rs`, discovery, and
client/session modules were not edited by this receiver work.

The source bundle and separate relative-path SHA256 manifest identify the
exact tested files. Parent should independently verify those hashes and rerun
against that immutable source, rather than using the externally overwritten
shared checkout as evidence.
