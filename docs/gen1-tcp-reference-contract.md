# Gen 1 AirTunes 105.1: RAOP/TCP reference contract

**Scope:** reference-first sender guidance for legacy RAOP. This is not a successful AirPort Express hardware qualification. The initial research used no physical device; a later single, explicitly authorized probe reached a local pre-RECORD UDP-port gate, not a TCP capability verdict. No AirPlay 2 semantic transfer is proposed.

## 1. Evidence labels and exact sources

- **OBSERVED** — the supplied measured gen 1 discovery observation only.
- **REF** — behavior read from the pinned implementation source. It is not automatically a requirement imposed by this AirPort.
- **RECOMMEND** — a bounded implementation/test choice, not a measured receiver fact.
- **UNVERIFIED** — leave unresolved instead of deriving a feature or vendor claim.

| Source | Exact public revision | Evidence used |
|---|---|---|
| PulseAudio 16.1 | [`e5ad31e873eed62bc580a86a61177047f9e8c491`](https://github.com/pulseaudio/pulseaudio/commit/e5ad31e873eed62bc580a86a61177047f9e8c491), tag `v16.1` | [TCP/UDP lifecycle, media, timing](https://github.com/pulseaudio/pulseaudio/blob/e5ad31e873eed62bc580a86a61177047f9e8c491/src/modules/raop/raop-client.c); [RTSP generation/parser](https://github.com/pulseaudio/pulseaudio/blob/e5ad31e873eed62bc580a86a61177047f9e8c491/src/modules/rtp/rtsp_client.c); [AES/RSA](https://github.com/pulseaudio/pulseaudio/blob/e5ad31e873eed62bc580a86a61177047f9e8c491/src/modules/raop/raop-crypto.c); [ALAC](https://github.com/pulseaudio/pulseaudio/blob/e5ad31e873eed62bc580a86a61177047f9e8c491/src/modules/raop/raop-util.c); [discovery selection](https://github.com/pulseaudio/pulseaudio/blob/e5ad31e873eed62bc580a86a61177047f9e8c491/src/modules/raop/module-raop-discover.c) |
| OwnTone | [`dd958d2bff4bdc08dcae55bb6d46728e1b100327`](https://github.com/owntone/owntone-server/tree/dd958d2bff4bdc08dcae55bb6d46728e1b100327) | [UDPO strict request sequencing, legacy negotiation, sync and lifecycle](https://github.com/owntone/owntone-server/blob/dd958d2bff4bdc08dcae55bb6d46728e1b100327/src/outputs/raop.c). This snapshot's `raop.c` has no RTP-over-TCP client transport. |
| node_airtunes2 | [`791e363aed08f7e6ed8024cf2ba3db3ba74d5310`](https://github.com/mcfisto/node_airtunes2/tree/791e363aed08f7e6ed8024cf2ba3db3ba74d5310) | [UDP RTSP behavior](https://github.com/mcfisto/node_airtunes2/blob/791e363aed08f7e6ed8024cf2ba3db3ba74d5310/lib/rtsp.js), [UDP clock/control payloads](https://github.com/mcfisto/node_airtunes2/blob/791e363aed08f7e6ed8024cf2ba3db3ba74d5310/lib/udp_servers.js), [ALAC/CBC implementation](https://github.com/mcfisto/node_airtunes2/blob/791e363aed08f7e6ed8024cf2ba3db3ba74d5310/src/codec.cc). It is not a TCP transport authority. |

The read-only checkouts were `/tmp/river-pilot-1ddba174/e1e044c4-3bdf/pulse-raop.5uSM/source`, `.../owntone-build-reference/source`, and `.../node-raop.XaRh/source`. PulseAudio's public pinned `raop-client.c` and node's pinned `rtsp.js` were fetched over HTTPS and byte-matched the checkouts (SHA-256 `59bbb84a5f2ff7818b4a3f18dc98def4d7f0491f857dc0753cbe523975da0e5d` and `55cfe82f2ba62f017366f71b3013f84b2a8d3014e6b318b27e6c895ede6d2439`). The supplied codebase archive's hash was verified before extraction.

The local [discovery record](../tests/captures/airport-express-gen1/airtunes-105.1/discovery-observation.json) establishes `AirPort4,107`, `vs=105.1`, `fv=78100.3`, `tp=TCP,UDP`, its codec list and `sf=0x5`. It does not capture an RTSP exchange, media transport, negotiation or TCP audio packet. Current loopback surrogate success is explicitly **UDP**, not TCP hardware evidence.

## 2. Central TCP finding: socket lifetime and framing

**REF — PulseAudio chooses a UDP-preferred transport policy.** When discovery TXT includes UDP and TCP, it chooses UDP ([source](https://github.com/pulseaudio/pulseaudio/blob/e5ad31e873eed62bc580a86a61177047f9e8c491/src/modules/raop/module-raop-discover.c#L185-L214)). `tp=TCP,UDP` therefore does not justify forcing TCP or claiming a TCP-compatible measured peer without testing it.

**REF — PulseAudio has two TCP sockets, and only the new one carries audio.** Its original RAOP/RTSP socket carries request/response control and stays alive for `FLUSH`, `SET_PARAMETER` and `TEARDOWN`. After a successful SETUP reply, it initiates a separate outgoing TCP **audio-only socket** to the receiver's negotiated `server_port`, then sends RECORD while connection establishment is asynchronous. It does not create a second listening socket or write audio framed on the RTSP socket. `pa_raop_client_can_stream()` requires both the new TCP socket and `is_recording`. [RTSP callbacks](https://github.com/pulseaudio/pulseaudio/blob/e5ad31e873eed62bc580a86a61177047f9e8c491/src/modules/rtp/rtsp_client.c#L410-L510), [post-SETUP audio connect and RECORD](https://github.com/pulseaudio/pulseaudio/blob/e5ad31e873eed62bc580a86a61177047f9e8c491/src/modules/raop/raop-client.c#L1013-L1164), [stream precondition](https://github.com/pulseaudio/pulseaudio/blob/e5ad31e873eed62bc580a86a61177047f9e8c491/src/modules/raop/raop-client.c#L1576-L1620).

The audio packet is:

```text
byte 0      0x24 ('$')
byte 1      0x00 (RAOP audio channel)
bytes 2..3  unsigned big-endian RTP-packet length, N
bytes 4..   exactly N bytes: RTP header followed by encoded/encrypted audio
```

This comes directly from 16-bit `tcp_audio_header = { 0x24, 0x00 }`, assignment of `htonl(size - 4)` to a 32-bit word at a byte offset of 2, then output of `head = sizeof(tcp_audio_header)` (4). [Constants](https://github.com/pulseaudio/pulseaudio/blob/e5ad31e873eed62bc580a86a61177047f9e8c491/src/modules/raop/raop-client.c#L34-L40), [construction](https://github.com/pulseaudio/pulseaudio/blob/e5ad31e873eed62bc580a86a61177047f9e8c491/src/modules/raop/raop-client.c#L315-L359), [partial/complete writing](https://github.com/pulseaudio/pulseaudio/blob/e5ad31e873eed62bc580a86a61177047f9e8c491/src/modules/raop/raop-client.c#L361-L384). Its header might look like `24 00 00 00` in a zeroed buffer before length assignment; it is **not** a two-byte header or `24 00 LL LL` limited to payload alone.

The four-byte prefix **does** have the conventional [RFC 2326 `$`-interleaved framing](https://www.rfc-editor.org/rfc/rfc2326.html#page-65) form. The non-generic fact is the connection/lifetime and channel role: this legacy path uses channel 0 as an audio stream on a separate connection. PulseAudio never sends RTCP/sync on interleaved channel 1. `interleaved=0-1` in SETUP is not enough to announce that channel 1 is timing, or that RTP lands inside the existing RTSP connection. The same channel number byte is a conventional field; do not dismiss or mis-copy that framing because it is legacy RAOP.

**Exact loopback vectors:** an ordinary 12-byte RTP header plus 1408 codec bytes has `N=1420=0x058c`, so its prefix is `24 00 05 8c`. PulseAudio's normal TCP media block of 1408 stereo 16-bit frames is 5632 codec bytes before ALAC/CBC encoding; a hypothetical 5632-byte encoded payload would have `N=5644=0x160c`, prefix `24 00 16 0c`. Do not equate compressed ALAC length to 1408 bytes of PCM.

**RECOMMEND:** implement as an explicitly selected new TCP transport, not a reinterpretation of the UDP path. Initially replay the PulseAudio-shaped two-socket model against an inert fake peer. Keep UDP as the existing reference/replay baseline. If a future hardware-qualified profile needs same-RTSP interleaving instead, prove that separately; never probe arbitrary `$` channels to a receiver to find out.

## 3. RTSP state contract

Use fresh random per-session IDs and cryptographic material. Select the actual resolved host/port, obtain the RTSP socket's local IP, and produce RTSP URIs and SDP addresses appropriate to the established route/IP family. Never assume port 5000, port-zero addresses, or a receiver URL based on a different peer.

Maintain one outstanding request, a monotonically increasing CSeq and a method-specific expected-state machine. Reject malformed or mismatched CSeq, partial/malformed responses and wrong-state responses. CSeq/status/transport parsing is a robustness requirement; not every cited client implements it robustly. Start a new RTSP session with no previous `Session`, timer, RTP/clock state or transient recovery flag.

### OPTIONS

There is no single proven mandatory header set for this AirPort. A compatible reference sequence starts with OPTIONS, then `ANNOUNCE`, `SETUP`, `RECORD`; OwnTone uses this sequence. It starts `OPTIONS *` with `Apple-Challenge`, includes DACP identification headers on its requests, and handles capability/auth responses ([request builder](https://github.com/owntone/owntone-server/blob/dd958d2bff4bdc08dcae55bb6d46728e1b100327/src/outputs/raop.c#L1044-L1124), [startup sequencing](https://github.com/owntone/owntone-server/blob/dd958d2bff4bdc08dcae55bb6d46728e1b100327/src/outputs/raop.c#L3278-L3294)). node's UDP transport starts with an OPTIONS request carrying identification headers, obtains `Apple-Challenge`, and retries with `Apple-Response` ([source](https://github.com/mcfisto/node_airtunes2/blob/791e363aed08f7e6ed8024cf2ba3db3ba74d5310/lib/rtsp.js#L273-L323)).

**PulseAudio exception:** its separate authentication connection does OPTIONS; its subsequent streaming connection goes directly to `ANNOUNCE` after CONNECT. Do not invent a double-OPTIONS universal handshake from reading only the auth function. Preserve the parent's established plain gen 1 OPTIONS policy for the new route unless explicitly changed.

An OPTIONS response with an Apple challenge is not equivalent to encryption negotiated for the stream. `pw=false` also says nothing by itself about Apple challenge computation. Exact public-key verification and Apple-response request bytes must be tested over the whole signed request material, preserving Base64 padding rather than guessing it.

### ANNOUNCE

Use `Content-Type: application/sdp`, exact CRLF body encoding and the matching Content-Length. The reference SDP has `v=0`, `o=iTunes ...`, `c=IN IP...`, `t=0 0`, `m=audio 0 RTP/AVP 96`, and codec/key attributes. For RSA-encrypted ALAC PulseAudio uses:

```text
a=rtpmap:96 AppleLossless
a=fmtp:96 352 0 16 40 10 14 2 255 0 0 44100
a=rsaaeskey:base64-of-RSA-wrapped-16-byte-AES-key
a=aesiv:base64-of-16-byte-IV
```

Its negotiated-TCP announcement still uses `RTP/AVP` in SDP. **Do not change this to `RTP/AVP/TCP`:** `RTP/AVP/TCP` belongs in SETUP's `Transport`, not this reference SDP ([source](https://github.com/pulseaudio/pulseaudio/blob/e5ad31e873eed62bc580a86a61177047f9e8c491/src/modules/raop/raop-client.c#L873-L956)). node uses `L16/44100/2` plus the RSA attributes in its UDP sender; one must select a codec/encryption profile rather than mix unrelated attributes.

The local [`RaopSessionKeys` creation](../src/protocol/raop/key_exchange.rs#L15-L62) uses RSA-OAEP and prepares matching CBC payload-encryption material. SDP serialization is a separate operation in [`create_raop_announce_sdp`](../src/protocol/sdp/builder.rs#L191-L211). Tests must cover both the SDP body and the transmitted encrypted RTP payload, not infer either from serialized lengths.

**RSA:** PulseAudio creates random key/IV, encrypts the AES key with `RSA_public_encrypt(..., RSA_PKCS1_OAEP_PADDING)` ([raop-crypto.c lifetimes and wrapping](https://github.com/pulseaudio/pulseaudio/blob/e5ad31e873eed62bc580a86a61177047f9e8c491/src/modules/raop/raop-crypto.c#L145-L187)). OwnTone explicitly selects the same OAEP mode. `RSA_PKCS1_PADDING` in PulseAudio's `from_der()` helper applies to decoding a private RSA secret, not wrapping the AES session key. Preserve local `encrypt_oaep()` (SHA-1, empty label), fail rather than fall back to plaintext, and verify with independent public-key vectors. Never extract/copy receiver private keys. For the pinned public RSA modulus, 2048 bits yields a 256-byte wrapped key, conventionally Base64-unpadded in RAOP SDP.

**Codec distinction:** `cn=0,1,2,3` does not select which codec *this sender* will send or prove compression/transport acceptance. PulseAudio's reference TCP encoding is ALAC; byte-level encode tests must distinguish host PCM representation from the ALAC bitstream and any separately transported PCM profile. UDP codecs accepted in the local surrogate do not establish their acceptance under TCP.

### SETUP

Reference request:

```text
Transport: RTP/AVP/TCP;unicast;interleaved=0-1;mode=record
```

Parse the returned transport **by parameter name** (`;` and `=` tokens, case/whitespace tolerant as appropriate), not positional order. Require the agreed TCP profile, a 2xx status and a valid nonzero `server_port`. `control_port` and `timing_port` remain optional output metadata in the local TCP result; neither may be replaced by a remembered default. The UDP path still binds control/timing sockets and puts their actual local ports in a UDP SETUP offer. The source-verified normal TCP offer contains no UDP parameters. A separately chosen UDP-observation extension may bind local, unadvertised diagnostic sockets, as long as it never turns a missing returned endpoint into a guessed outgoing destination. Retain:

| Value | Meaning in the PulseAudio-shaped candidate |
|---|---|
| RTSP server endpoint | Resolved peer's RAOP request socket, unchanged |
| `server_port` | **Peer destination for TCP audio socket** (and for UDP audio in UDP profile) |
| peer `control_port`, if returned | Optional UDP-control destination for a separately declared UDP-control extension; not required by normal Pulse TCP |
| peer `timing_port`, if returned | Optional request destination for declared UDP-clock behavior; not required by normal Pulse TCP |
| `Session` | Include on post-SETUP requests, including `RECORD`, `FLUSH`, parameters and `TEARDOWN` |
| `interleaved=0-1`, if echoed | Negotiation metadata; not permission to invent RTSP channel mapping |
| `Audio-Latency`, if returned | Clock/timing latency input, not evidence of TCP timing transport |
| `Audio-Jack-Status`, if returned | Jack status, not transport readiness or permission to stream |

PulseAudio's TCP path requires `server_port`, then initiates a new outgoing TCP audio connection to it ([SETUP handling](https://github.com/pulseaudio/pulseaudio/blob/e5ad31e873eed62bc580a86a61177047f9e8c491/src/modules/raop/raop-client.c#L1013-L1107)). Only its UDP branch parses returned `control_port`/`timing_port` and rejects their absence. Its TCP branch does not do so. **UNVERIFIED:** whether this gen 1 AirPort returns optional UDP parameters on TCP SETUP, or how its TCP clock/control behavior differs from the pinned client. Preserve omitted ports as omitted; never fabricate `server_port + 1/2`, 6001/6002, or a destination inferred from unrelated packets.

**Source correction:** normal Pulse TCP neither binds its UDP service sockets during ANNOUNCE nor runs UDP control/timing polling. The UDP binds are inside the UDP request-builder branch; `register_pollfd` gives TCP only the audio socket, `handle_oob_packet` ignores all packets unless protocol is UDP, and sync is sent only from the UDP audio branch ([request construction](https://github.com/pulseaudio/pulseaudio/blob/e5ad31e873eed62bc580a86a61177047f9e8c491/src/modules/raop/raop-client.c#L969-L991), [poll and out-of-band dispatch](https://github.com/pulseaudio/pulseaudio/blob/e5ad31e873eed62bc580a86a61177047f9e8c491/src/modules/raop/raop-client.c#L1747-L1850)). A receiver-only UDP listener in the local probe is an explicitly bounded **diagnostic extension**, not a claim that Pulse's TCP implementation requires it or that the AirPort supports it.

### RECORD

After SETUP success, send RECORD before enabling audio:

```text
Range: npt=0-
RTP-Info: seq=first-audio-sequence;rtptime=first-audio-rtp-timestamp
Session: negotiated-session
```

Use actual first packet values, including intentional wrapping. PulseAudio initializes `rtptime` and `seq` before constructing the first packet and passes them to RECORD; check that the buffer's first seq remains the same before advancing [source](https://github.com/pulseaudio/pulseaudio/blob/e5ad31e873eed62bc580a86a61177047f9e8c491/src/modules/raop/raop-client.c#L1013-L1017) and [header generation](https://github.com/pulseaudio/pulseaudio/blob/e5ad31e873eed62bc580a86a61177047f9e8c491/src/modules/rtp/rtsp_client.c#L70-L108).

Connect the audio TCP socket at the implemented lifecycle boundary after SETUP, but do not write media until success from RECORD. PulseAudio has this check in its state flow; it does not prove all peers' tolerance of pre-RECORD audio. A bounded RECORD timeout needs an explicit opt-in probe policy. Do not silently interpret timeout as confirmed playing.

**Historical research-baseline gaps:** audio negotiation rejected `TransportProtocol::Tcp`, so the RTSP socket being TCP was not itself a TCP media transport; generic `process_response` did not validate response CSeq; and the opt-in `allow_record_timeout` behavior was not strict. These observations refer to the initial snapshot. The bounded spike and parent later added TCP parsing and strict default client response sequencing; a client RECORD timeout now returns an error and cannot mark playback active. The generic session's explicit strictness option remains available, preserving the generic legacy behavior. The original `flush()` skip-window behavior and existing disconnect defaults are parent-owned and are not changed by this UDP-port correction.

## 4. Audio, sync, timing, ports and clocks

### Service/port separation for the PulseAudio-shaped candidate

| Service | PulseAudio normal UDP model | PulseAudio normal TCP model | Optional local TCP diagnostic extension |
|---|---|---|---|
| RTSP control | Original RTSP TCP socket | Original RTSP TCP socket; identical original-session role | Original RTSP TCP socket; never made a frame channel |
| Audio | UDP to `server_port` | New TCP to `server_port`; `$`, channel 0, full-RTP length | Same reference framing; one synthetic frame after a real 2xx RECORD |
| Clock | Bound UDP socket to/from `timing_port` | No such socket bound in the normal TCP request path | Bound but unadvertised UDP socket; respond only to exact validated receiver query/source or send only to declared `timing_port` |
| Sync and recovery | UDP to/from `control_port` | No sync/datagram send or UDP packet processing | No destination means no sync or retransmission request; observed UDP recovery remains hardware-unknown |

For Pulse TCP, readiness is the second TCP socket plus recording, not a newly negotiated UDP clock port. Pulse's `pa_rtsp_client` provides no TCP-clock transport for RAOP; its UDP timing/sync machinery is UDP-mode behavior. The local diagnostic binding is **not** Pulse evidence and is not approved for receiver qualification without an actual hardware handoff. Port omission must therefore not trigger a fabricated destination, while the strict RTSP RECORD acknowledgement remains independently mandatory.

Legacy timing is 32 bytes: two-byte RTCP header (0x80, 0xd2/0xd3), two-byte RTCP length 7, three NTP timestamps at offsets 8, 16 and 24 (seconds then fraction, each 32-bit). At offsets 4..8, Pulse's UDP client copies output timing-sequence bytes and clears the field in its reply. This differs from the legacy sender's length field and must not be called a universal 16-bit request-sequence echo. The three NTP fields are origin (copy request transmit), receiver receive time, and transmit/reply time. See its [out-of-band UDP helper](https://github.com/pulseaudio/pulseaudio/blob/e5ad31e873eed62bc580a86a61177047f9e8c491/src/modules/raop/raop-client.c#L161-L276); the normal TCP poll path does not invoke it. Where the existing local UDP legacy length variation is retained, source matching also uses the legacy extended value; its complete semantics on this peer are unproven. For a receiver-originated query, validate the receiver IP, exact 0xd2 type, 32-byte size and RTCP length 7, then send 0xd3 only to the matching source IP **and port** and copy the query's NTP origin. Unrelated datagrams never nominate a new peer. Neither a valid local reply nor an empty observation window proves synchronization or generic device support.

Legacy sync is 28 bytes: type 0xd4 header, extended sequence, NTP (seconds+fraction), RTP playback timestamp and eight trailing bytes. There is a source disagreement in the 16-bit field following `0x80d4`:

- PulseAudio and node use **0x0007** (normal RTCP length 7 for 28 bytes).
- OwnTone marks first sync with extension bit 0x90, continuation 0x80, then writes the low 16-bit sender sequence; the local sync builder follows this latter convention. It coincides with `0x90e0` only for a low sequence of 0x00e0, not unconditionally.

[OwnTone exact construction](https://github.com/owntone/owntone-server/blob/dd958d2bff4bdc08dcae55bb6d46728e1b100327/src/outputs/raop.c#L1308-L1344). **RECOMMEND:** isolate `0x0007` for the new PulseAudio-shaped TCP replay and retain the existing UDP convention in the existing UDP route until measured otherwise. No reviewed evidence is a hardware acceptance comparison. Do not alternate probe packets against hardware to select a convention.

### Sync deadlines and boundaries

1. Use a monotonic pacing deadline; the wall/NTP packet time is the time mapped into the transmitted packet. Keep first/current/next RTP sequence and timestamp explicitly distinct. Handle u16 sequence and u32 RTP timestamp wraps; don't advance based on uncommitted bytes.
2. With 44.1 kHz stereo16, PulseAudio UDP media uses 352 frames per packet; **TCP media uses 1408**. It still uses the **352-frame cadence** for its sync event interval in TCP mode: audio packet size does not implicitly convert sync from UDP to TCP or to 1408-frame cadence.
3. Priming and first sync are tied to the first in-flight audio packet; regular sync follows the chosen cadence. RECORD's timestamp and initial timestamp coordinate this relationship. In the [PulseAudio message ordering](https://github.com/pulseaudio/pulseaudio/blob/e5ad31e873eed62bc580a86a61177047f9e8c491/src/modules/raop/module-raop-sink.c#L605-L762), the first sync event is emitted after the media-buffer write begins and before `pa_raop_client_stream()` writes the actual packet. Don't later overwrite initial timing with a hardcoded epoch after writing audio.
4. Finish partial network IO before committing/returning success. Preserve the exact packet length and marker; channels/lengths in TCP have no relation to a two-byte UDP packet size. On EOF/partial response failure, close only the affected transport state and cancel media, not pretend control continues.
5. Control/timing/sync and audio progress need separate service deadlines; timing must not starve behind blocking audio writes or blocking RTSP body reads.

The [RAOP timing module's RTCP length handling](../src/protocol/rtp/raop_timing.rs) and local phase tests are useful UDP protocol evidence, not TCP clock/transport facts. They can consume a malformed length for backward compatibility; that does not make malformed new packets permissible.

### Key/codec packet construction

The local packet builder encrypts RTP payload audio bytes only, leaves the initial 12-byte RTP header in clear and applies the [AES filter](../src/protocol/raop/encryption.rs). Do not infer its behavior only from a single 352-frame unencrypted-PCM block: its ordinary full-block CBC/short-tail path and the exactly-1408-byte special case must be exercised independently when long/direct PCM is in scope. node implements CBC for full 1408-byte 352-frame plaintext blocks ([source](https://github.com/mcfisto/node_airtunes2/blob/791e363aed08f7e6ed8024cf2ba3db3ba74d5310/src/codec.cc#L100-L148)). Don't encrypt the `$` header or the RTP header. Preserve separate material for key wrapping versus media CBC encryption. Test both order and transmitted ciphertext, not just AES output length. node implements this same block/trailing behavior ([source](https://github.com/mcfisto/node_airtunes2/blob/791e363aed08f7e6ed8024cf2ba3db3ba74d5310/src/codec.cc#L100-L148)).

## 5. FLUSH, volume, TEARDOWN and failure semantics

### FLUSH

FLUSH is an RTSP state operation, not a routine sync packet. Keep it linked to a valid session and just keep-alive/static framing state separate.

- PulseAudio sends a bare FLUSH plus CSeq/Session/identification, currently without `RTP-Info` ([request generation](https://github.com/pulseaudio/pulseaudio/blob/e5ad31e873eed62bc580a86a61177047f9e8c491/src/modules/rtp/rtsp_client.c#L573-L580)). It disables media before that request. Its `flush_until_idle` function drains queued media but leaves sequence/timestamp counters intact.
- OwnTone passes explicit `RTP-Info: seq=<current> / rtptime=<current-position>` for an intentional flush and treats any non-200 response as failure. It separately uses flush-like headers in its retransmit buffer search; don't generalize that helper as mandated user pause/seek behavior ([request](https://github.com/owntone/owntone-server/blob/dd958d2bff4bdc08dcae55bb6d46728e1b100327/src/outputs/raop.c#L1656-L1669), [handler](https://github.com/owntone/owntone-server/blob/dd958d2bff4bdc08dcae55bb6d46728e1b100327/src/outputs/raop.c#L2765-L2811), [retransmit helper](https://github.com/owntone/owntone-server/blob/dd958d2bff4bdc08dcae55bb6d46728e1b100327/src/outputs/raop.c#L4141-L4184)).
- The pinned node source has no extra terminal FLUSH; it issues TEARDOWN directly on stop. Do not copy a terminal `rtptime=0` FLUSH from this source. Do not silently turn stop/flush/pause into each other.

**RECOMMEND:** define the intended scope (pause, seek or end-of-stream) and use matching sequence/timestamp semantics. If `RTP-Info` is included, encode an actual u32 timestamp modulo wrap; a u64 sequence must not silently be truncated from a larger global epoch. Preserve current RTP counters and resend/wrap policy, and reset only intentionally defined receive/playback buffers. Do not introduce a new RECORD before a completed flush unless the selected state contract requires it.

### Volume

Use `SET_PARAMETER` on the active session, `Content-Type: text/parameters`, exact body byte length and body `volume: <numeric-dB>\r\n`. A volume request should not carry nonce auth or body fields belonging to another method.

PulseAudio converts normalized volume to dB, clamps sender-input values to [-30, 0], then `pa_rtsp_setparameter` queues rather than awaiting a response ([source](https://github.com/pulseaudio/pulseaudio/blob/e5ad31e873eed62bc580a86a61177047f9e8c491/src/modules/raop/raop-client.c#L1669-L1707)). node serializes dB as `gain*30-30` over [0,1], with zero forced to -144. OwnTone implements a separate [-30,0] mapping. These are **sender policies, not measured gen 1 mute limits**. Reject NaN/infinity at API boundaries, print locale-independent decimal with `.`, return the receiver's exact non-200 result, and never log synthesis/clamping as transmitted success. `text/parameters` can also carry track metadata on these legacy senders; this does not turn `da=true` or `vn` into an RTSP transport feature promise.

### TEARDOWN and failure

At intentional stop, stop producing new audio, then send TEARDOWN with negotiated Session on the RTSP socket. OwnTone increments CSeq, includes `Session` and tracks an in-flight teardown response before cleanup ([state machine](https://github.com/owntone/owntone-server/blob/dd958d2bff4bdc08dcae55bb6d46728e1b100327/src/outputs/raop.c#L4196-L4233)). You must still release audio and UDP control/timing state after local close, regardless of teardown's successful reply; don't claim a remote release without evidence.

| Failure/input | Required local behavior to test |
|---|---|
| `401 WWW-Authenticate` with supported policy/password available | One authenticated retry; track CSeq and method, then resume pending state. No credential discovery or private-key extraction. |
| `401` no credential/unsupported method, or repeat failure | Fail authentication; do not downgrade to clear/unauthenticated traffic. `pw=false` alone isn't auth immunity. |
| node maps `453` as busy; other references vary | Retain specific status/context and close; don't assert universal numeric meaning or pre-empt existing session. |
| SETUP non-200 or missing/bogus required TCP `server_port`/transport | No RECORD/audio socket creation or media. Surface exact non-200 or parser failure. Omitted UDP control/timing params are optional in this TCP path, not a receiver rejection or a hidden fallback. |
| Wrong/absent/malformed CSeq, unexpected method phase, malformed body | Reject without committing playback or negotiation state. Tolerate body bytes only with exact length. |
| RECORD timeout/disconnect | Default fail/timeout; optionally name a bounded diagnostic policy. Never fabricate `200` or confirmed playback. |
| FLUSH/SET_PARAMETER/TEARDOWN failure | Preserve status and enter explicit terminal/recovery state; never substitute another method as implicit success. |
| Non-selected UDP/TCP advertised | Keep explicit profile and failure if unsupported; no fallback that hides which transport actually ran. |
| Binary session key material | Never plaintext fallback on encryption/RSA failure; no secret logging or private receiver-key access. |
| Framing length 0/overflow/short read/unknown channel | Decoder/mapper test fails closed or bounds buffer; audio sender doesn't emit it. No receiver-side hardware probing. |

Return the precise status/EOF/parser category with operation. “Proven Apple algorithm”, “AES/clock verified” and “legacy TCP verified” are unsupported from source-only reading or a self-authored fake response.

## 6. Discovery keys: what can actually be concluded

Checked references and local parsing did not establish vendor definitions for all these fields. Recovery heuristic code and local advertisements are not authoritative gen 1 receiver observations. The other recovery task owns discovery integration.

| Field | Reliable source observation | Must not infer / remains UNVERIFIED |
|---|---|---|
| `sf=0x5` | Bits 0x01 and 0x04 are present. OwnTone's own advertiser uses `sf=4` (“in use”) for a particular active-session state in one of its profiles and checks bit 0x04 when another client chooses conflict handling. Its exact conflict state also varies with session count. | Authority for bit 0x01, complete meaning of this AirPort's status, occupied/available pairing, encryption/capability readiness or permission to pre-empt. The local status-flags documentation is not hardware observation. |
| `ek=1` | A single TXT value in the surrogate; OwnTone publishes `ek=1` while its discovery parser consumes encryption choice through **et** instead. | Distinguished meaning of a key ID/encryption-key presence for this AirPort, proof of CBC v CTR, RSA pairing or a requirement to use `ek=1`. It is not `et=1`, and `cn=1` does not settle it. |
| `vn=65537` | Decimal 65537 = hex `0x10001`. OwnTone advertises a different `vn=3` and sets it unconditionally in the inspected source. | Major/minor bit allocation, firmware version, capability mask or mapping to `vs=105.1`/`fv=78100.3`. Preserve literal value; don't decode or replace with 3. |
| `da=true` | node publishes `da=true` in its discovery advertisement; its sender uses DAAP metadata operations. | Unambiguous field definition, availability of all DAAP controls, sender authorization, metadata-over-audio-channel or TCP capability. |
| `sv=false` | Present in the surrogate TXT, not decoded or required by the examined PulseAudio transport path. | Guarantee of no verification/authentication, version of sender verification, pairing state or wire codec capability. No reliable source-local authority was found for its complete legacy meaning. |
| `pw=false` | Actual observed advertised TXT value. | No 401 forever, permission to deviate from ANNOUNCE/SETUP auth, absence of Apple challenge, or immunity from a protected next state. |

PulseAudio consumes subset keys (`cn`, `ch`, `ss`, `sr`, `tp`, `et`, `md`, `pw`) and drops the rest into additional-props; its codec choice (`none` or `alac`) and optional `PCM` support derive from that implementation policy, not proof of all advertised `cn` combinations. It does not interpret absent `md`/`ft` as a zero feature bitmask.

## 7. Parent implementation sequencing and isolated tests

1. **Parent decides explicit baseline/profile.** Retain current UDP path; select a PulseAudio-shaped gen1-TCP profile wrapper. Never silently select TCP from discovered `tp` or assume it verified.
2. **Strict RTSP exchange first.** Verify OPTIONS policy, ANNOUNCE body, ALAC/key/IV, SETUP response, Session and initial RECORD values. Don't add media until those negotiations and response pairing are exercised.
3. **Two sockets, then only explicit UDP roles.** Keep the RTSP socket alive, and connect TCP audio to returned `server_port`. Do not add implied RTSP channel-1 timing packets. Preserve the original declared-port timing/recovery tests and UDP clock convention. When TCP SETUP returns no UDP ports, no outgoing timing/sync/recovery message may have an inferred destination; only an explicitly bound listening diagnostic may reply to a proven receiver query. A Pulse-length sync builder may still be tested/reused under a declared destination, but its valid output is not permission to invent a null-port peer endpoint.
4. **Packet bytes and timing boundaries.** Static `$` construction, exact length, codec endianness/encryption, first seq/timestamp, latency offset and sync period. Only then full send/write/close scheduling.
5. **Controls/error teardown last.** FLUSH state semantics, volume status propagation, intentional TEARDOWN; preserve failures; close all local sockets deterministically. Keep transport-independent RAOP tests in parent-owned areas.

Suggested **new parent-owned** isolated fake-peer tests (this document does not add them and modifies no shared files):

- Fragmented/coalesced CRLF responses, malformed length, wrong/non-numeric/out-of-order CSeq, 401/403/453, SETUP 461/500, wrong Session and receiver EOF.
- SETUP with unique non-contiguous server/control/timing ports; return parameters in a different order and with harmless additional parameters. Reject zero/overflow/nonsense `server_port`. Verify request SDP still says `RTP/AVP` and SETUP says `RTP/AVP/TCP`.
- Framing `24 00 05 8c` followed by exactly 1420 RTP bytes; also any known PulseAudio-test payload and big-endian computed length `N`. One TCP write per packet if appropriate, but parser tests must cover arbitrary segmentation. Never assert a two-byte header, measured in 32-bit words, or a constant prefix for every length.
- Audio on a second fake TCP listener; no framed audio on the RTSP socket. Preserve the existing declared-port test's pre-/post-RECORD UDP timing and original-RTP recovery on actual negotiated sockets. With a test-only receiver-originated timing query, validate an exact source-IP-and-port d3 reply. Add null-port tests with a bounded no-query window, no inferred outbound clock/sync/recovery, strict rejected RECORD gating, and an actual second-socket lifetime. These are simulated/ref paths, never hardware evidence.
- Initial RECORD seq/timestamp identical to first encoded RTP packet (plus wrap splits); stop media if RECORD fails; truncated `$` write doesn't advance stream state.
- OAEP/CBC/ALAC fixed known-public key/vector; CR/LF-sensitive SDP body; explicit audio-tail block behavior. No receiver private credentials are needed or accessed.
- Exact FLUSH sequence/timestamp contract you select and no RECEIVER success after failure; no extra unprescribed node terminal flush; volume `-0.000000`, clamped vs rejected values, non-finite values, `-144.0` sender boundary and non-200 status.
- Negative non-interleaved roundtrip: channel 1 or bogus length is a fake-protocol error, never a hardware DATA probe.
- **UDP regression before TCP:** local `raop_timing` response's `u64_be` second/fraction loader currently uses three bytes each (p4..p6 then shifted/masked), dropping p7. PulseAudio uses four-byte network values. Add exact response-byte tests in the parent's appropriate worker and distinguish this UDP bug from TCP framing work.

**Current source-corrected validation:** `cargo test --test raop_tcp` passes **19**, preserving the original 14-test baseline under `tests/raop_tcp.rs`. `cargo test --lib` passes **1,067**. `raop_auth_integration` (2), `raop_unit_tests` (12), `client_integration` (3), `raop_connection_lifecycle` (3), `raop_protocol_compliance` (10), and the named inert gen 1 UDP surrogate draft (1) pass: **31 focused gen 1/client/auth tests**. Earlier mistyped selectors that returned zero tests are not counted. These are all loopback/inert results, not receiver playback or hardware transport qualification.

## 8. Remaining hardware questions / blocker handling

**One previous live TCP probe was authorized for the older version that required returned UDP ports; its observation is preserved below, with a correct description of its failure. Its separate grant and release were completed. No device access belongs to this null-port correction.** Any next receiver call requires a fresh exact `HARDWARE_GRANT tcp-null-ports` from the parent coordinator. It must test whether RECORD genuinely succeeds when only declared destinations receive datagrams. Source-endpoint responses are permitted only if the actual receiver makes a validated query. A timeout, a zero count, or an absent returned param is a fact about this bounded operation, not generic device support or proof of zero loss. Public results remain sanitized.

Ask for `WAITING_FOR_HARDWARE tcp-null-ports` against this thread after the local suite is ready. The narrow question is **whether the actual peer accepts `RTP/AVP/TCP;unicast;interleaved=0-1;mode=record` with its returned `server_port` used only for a new TCP audio connection, then produces a genuine 2xx RECORD when the answer has no declared UDP ports**. Its `24 00 <u16-be-length>` stream is not automatic interleaving on RTSP. Record the actual status, CSeq, optional returned endpoints and source-specific valid UDP queries. Do not convert absence into zero support. A passive capture of an independent authorized reference client's handshake could resolve clock/socket semantics better than fuzzing. Capture only negotiated sockets/ports/status and bounded public observations, not credentials, keys or packet bodies.

Not settled by this report:

- AirPort 105.1's actual TCP SETUP status, exact `Transport` echo, and audio topology.
- Whether channel 1 has any receiver meaning; no reviewed sender can establish that role from the request string alone.
- Hardware acceptance of `0x0007` versus legacy sequence-form sync, particular PCM/ALAC profile, start/flush/latency policy, or connect/idle/RECORD timeout boundaries.
- Whether a receiver that rejected a full conventional RTSP interleave request was responding to framing, payload profile or auth on a different peer; do not conflate these causes.
- Complete authoritative semantics of `sf`, `ek`, `vn`, `da`, `sv`. They must remain discovery observations rather than invented capabilities.

## 9. Local spike addendum (follow-up)

Sections 1-8 retain the research findings with subsequent source and implementation corrections marked explicitly. The isolated loopback spike adds `protocol::rtp::tcp`, an explicit `RTP/AVP/TCP` SETUP parser in the legacy session builder, and `examples/raop_tcp_probe.rs`. It **does not select TCP in the existing UDP client**, has no gen 2/AP2 change, and does not change receiver, discovery, authentication, discovered-peer or shared streamer behavior. Both TCP sockets remain distinct. Without qualified recipient behavior, `qualified_surrogate` remains false.

The bounded UDP retransmission request is exactly eight bytes: `80 d5 00 01`, first sequence at `[4..6]`, count at `[6..8]`. The existing `RaopStreamer` reply has an exact `80 d6 seqLO` prefix followed by original audio RTP. The TCP boundary validates that complete prefix and matching sequence, removes only those four bytes, then frames the recovered original audio. It never gives payload type `0x56` to the ordinary audio decoder. This resolves a local self-test timeout; it is **not evidence of hardware TCP recovery behavior**. The separate malformed-padded receiver issue remains in the parent's lane.

The spike bounds every retained wire byte, including queued prefixes and partial frames. Strict response CSeq is opt-in on the generic session and enabled by shared client constructors; optional expected-peer authentication and UDP transport defaults remain available. The opted-in bounded RECORD timeout returns an error rather than playing without acknowledgement. In the **explicitly declared UDP-port** extension, outgoing timing replies must match the full negotiated IP/port, outstanding legacy sequence field, and captured request reference. That role is not conjured from arbitrary datagrams, and no inferred destination is used when the ports are omitted. Debug/error summaries expose only redacted metadata and counts, not keys, IV, sync datagrams or media byte contents.

Local checks exercise fragmentation/coalescing, bounds, malformed and truncated input, RECORD rejection/timeout on connect and resume, unrelated timing replies, real SDP/key encryption, and UDP-wrapper recovery. The **existing** declared-port loopback named `separate_tcp_media_udp_timing_and_real_key_path_work_on_loopback` retains its pre-/post-RECORD timing and original-RTP recovery behavior. New null-port cases prove the two TCP sockets are real, retain strict CSeq and 2xx RECORD gating, reject media on a genuine error status, answer an exact mock receiver query, report a bounded absence if no query arrives, and observe cleanup. They do not require returned control/timing ports.

The final test report is in §7: 19 TCP tests (24 now), 1,067 library tests, 31 focused gen 1/client/auth tests. Local timing, recovery and ALAC results are only implementation checks, not recipient capability claims; `qualified_surrogate` remains false.

### One bounded AirTunes 105.1 attempt: local UDP-port gate stopped before RECORD

Under the parent's explicit `HARDWARE_GRANT tcp-spike`, the earlier probe was invoked once against its explicit AirTunes endpoint, with a 30-second outer bound. It exited 1 before RECORD because the **then-local** transport validation read no usable returned `control_port` and raised `missing negotiated UDP control port`. The TCP request and response are the extent of positive negotiation evidence. Source order proves the second media connection awaited after this gate was never attempted. **No RECORD request or RTP audio was sent**; the old mandatory UDP service could not be established, so service tasks were aborted and the original RTSP stream closed without a RECORD/TEARDOWN claim. A different UDP port, a timing exchange and ordinary TCP media acceptance were not observed. No credentials, session keys or packet bodies were logged or retained as evidence.

Pinned Pulse v16.1 makes clear this was a **local probe readiness gate, not a hardware capability verdict**: only its UDP branch requires returned `control_port`/`timing_port`; its normal TCP branch uses `server_port` for a new TCP audio connection and does not require those UDP values. TCP media readiness is that second socket plus recording, not a declared UDP clock endpoint. Consequently this measurement cannot answer whether AirTunes 105.1 accepts TCP, connects the separate audio socket, or acknowledges RECORD.

The probe did not retry, guess UDP ports, substitute RTSP interleaving or send additional messages. `HARDWARE_RELEASE tcp-spike` was confirmed after the result. **No further physical call was made for this correction**; a fresh exact grant is necessary.

Current remaining questions are unresolved: does the actual receiver issue 2xx RECORD for this explicit TCP profile? Is its returned `server_port` a separate audio socket when UDP ports are omitted? Does it originate a valid timing query, from which actual full source endpoint, and does it accept the exact response carrying the observed origin? Is there declared or observed UDP sync/recovery traffic, or none in this bounded window? Audio timing/latency, teardown/control, codec profile and complete discovery-field semantics remain unknown. A bounded absence is not a zero-support or zero-loss claim.

Remaining physical questions include the intended legacy TCP negotiation for timing/control, negotiated timing port, first sync timestamp, second-socket ordinary media acceptance, actual UDP RTCP/retransmission behavior, teardown timing, volume/FLUSH behavior, playback and clock/latency boundaries, and complete semantics of `sf=0x5`, `ek=1`, `vn=65537`, `da=true`, and `sv=false`. The visible feature subset remains a reference-client choice, not a decode of otherwise unspecified discovery bits.

## 10. Null-port validation invariants

| Phase/input | Required bounded behavior |
---|---|
| TCP offer omits UDP local control/timing params | Same normal Pulse TCP offer; no substitution from UDP SETUP. |
| TCP answer has no UDP control/timing params | Retain returned `server_port` and `interleaved`; never infer omitted endpoints. |
| Actual receiver clock query | Exact source IP, 32-byte d2 shape and length 7; reply d3 to that full source with copied NTP origin. |
| Wrong source/length/type/length words | No receiver clock reply and no sender clock exchange. Never infer a peer. |
| No incoming clock query | Report bounded absence/count; do not label timing synchronized. |
| No UDP control target | Do not emit presumed sync or a guessed UDP recovery bind; zero seen is bounded observation only. |
| Genuine RECORD success | New server_port media socket independent of retained RTSP; preserve first sequence/timestamp. |
| Error, rejection, timeout or EOF | No audio before genuine 2xx RECORD, no fabricated record success; close both media/control and abort owned services. |

## 11. Bounded null-port receiver result (sanitized)

Under a separate exact `HARDWARE_GRANT tcp-null-ports`, the corrected worker's checked binary was invoked **once** against the previously authorized explicit AirTunes endpoint. The invocation had a 30-second outer timeout plus a 3-second kill-after guard, exited **0** normally, and was not retried. No discovery, other receiver, configuration operation or extra media frame was used. Hardware connectivity and reference-source qualification are distinct; this result does not qualify a complete surrogate.

The measured sanitized status sequence was:

| Method | Status | Response CSeq |
|---|---:|---:|
| OPTIONS | 200 | 1 |
| ANNOUNCE | 200 | 2 |
| SETUP | 200 | 3 |
| RECORD | **200** | 4 |
| TEARDOWN | 200 | 5 |

Strict response CSeq remained enabled. The negotiated TCP transport returned `server_port=6000`, `interleaved=(0,1)`, and **no UDP control or timing port**. The new outgoing TCP audio socket connected to the actual returned server port. The original RTSP socket remained in use for the subsequent RECORD and TEARDOWN exchange. There was no fallback to an RTSP-interleaved media socket, remembered UDP default or inferred co-located port.

The real generated RSA/CBC session material prepared one ALAC RTP packet. Exactly **one** complete frame was written after the genuine RECORD 200: RTP sequence **21317**, timestamp **120000**, total RTP packet length **44 bytes** (including the RTP header), and actual prefix `24 00 00 2c`. RECORD's initial values matched the first packet as exercised by the retained byte tests. No other source duration, audio stream, retransmission or synthesized response was present. This proves this bounded peer accepted the one negotiated connection/write and responded to TEARDOWN; **it does not prove audio playback, receive decoding, latency, sustained transport or loss recovery**.

During the bounded post-frame receiver-timing observation there were **zero timing-socket datagrams**, zero valid receiver d2 queries, zero d3 replies, zero sender-originated clock exchanges and zero outgoing sync packets. With no returned UDP destination, no such outgoing UDP messages were sent. Valid control-driven retransmissions and original-RTP recoveries were also zero; this is not evidence that such traffic is unsupported, required or clock-synchronized. The existing declared-port and source-matched query tests remain local reference behavior only.

`udp_tasks_stopped=true`: owned timing/control tasks were stopped and joined; the media stream was dropped and the original RTSP stream was cleaned up. No premature EOF was observed before the listed TEARDOWN status, but this is not a claim of a captured remote close. `HARDWARE_RELEASE tcp-null-ports` was sent after the result. **A separate RELEASE does not certify audio playback.** `qualified_surrogate` remains false.

The local invocation was checked first by `cargo test --test raop_tcp` (19/19 passed at the time; the file has since grown to 24 tests), `cargo build --quiet --example raop_tcp_probe`, and the formatting/diff guard. No device host identity, SDP/body content, session keys, IV or audio/payload bytes are persisted here. Only these bounded statuses, counts, transport/framing metadata and lifecycle limits are retained. Any additional device behavior requires another focused decision and fresh authorization; none is inferred from this call.

## 12. Bounded stereo TCP tone spike — local only

The source is opt-in: `examples/raop_tcp_probe.rs <numeric-ip:port> --tone-seconds=N`, integer `N=1..5`. The default calls the original `probe(address, None)` one-frame path, and argument rejection precedes socket creation. `RTP/AVP/TCP`, a separately connected audio socket, strict response CSeq, actual generated RSA-wrapped-AES negotiation, and genuine 2xx RECORD before media are preserved. Omitted UDP control/timing destinations stay omitted; `interleaved` is not permission to use RTSP framing, and there is no UDP fallback.

### Generation and codec evidence

The source uses the normalized sine-generation shape of `examples/raop_fuzz.rs` (quarter of signed-16 maximum) at 44.1 kHz, with 440 Hz left / 880 Hz right, as required by the existing `tools/verify_raop_audio.py` analyzer. Every ALAC block has exactly 352 stereo samples. Duration determines a bounded whole-block packet count, not a truncated final PCM frame: one second means **125 blocks / 44,000 samples**, rather than a falsely exact 44,100. Every packet increments RTP sequence by one and timestamp by 352. These requested 352-sample blocks exercise the existing sender's negotiated `fmtp`/RTP cadence; they are not Pulse 16.1's 1408-sample TCP output block size and are not a claim of Pulse wire-packet-size parity.

[Pulse's 16.1 ALAC path](https://github.com/pulseaudio/pulseaudio/blob/e5ad31e873eed62bc580a86a61177047f9e8c491/src/modules/raop/raop-util.c) supplies the representation reference for this local spike. For these frames, the encoder emits a 32-bit stereo escape tag (`3 << 5 | 2`), reserved fields, then interleaved signed-16 PCM in ALAC channel byte order. `src/protocol/rtp/tcp.rs::pulse_alac_stereo_escape` validates nonempty input, exact whole-frame lengths, count, tag, reserved bits and channel order. It is not an MP4 parser or a general ALAC implementation; it is narrowly scoped to these generated stereo packets.

### Observed local verification

The **24-test API suite** comprises the original **19**, plus bounded input/duration, direct ALAC decode, existing 200 ms analysis, capture planning, and tone negotiation/transmission. The direct decode/analyzer test and the negotiated encrypted loopback test each compare all **125/125 actual generated blocks** for one second against their exact source PCM; both are inside that suite. They unwrap the negotiated AES key using an ephemeral inert RSA receiver key, perform actual CBC decryption where applicable, and test wrong-key rejection before decoding. Silent and short samples fail the length/window checks; a generated 800 ms observation passes the existing frequency/strength checks.

The sender cadence uses `frame_index × 352 / 44,100`, independent of the UDP clock service. One measured one-second run completed 125 frames in **approximately 992 ms**, with its final deadline approximately 992 ms after source start. This is source scheduling, not synchronized receiver clock: an explicit loopback mock initiates one valid receiver query/reply, and the probe observes it separately without requiring a returned UDP timing port. Tests cover unchanged default framing/sequence, cleanup, and RECORD rejection with no audio or successful teardown. Generated samples exist only in test-local temporary storage or memory.

### Physical capture helper, not a playback result

`tools/capture_raop_tcp_tone.py --plan --address=<numeric-ip:port> --seconds=1 --output=<new-private-path>` prints fixed bounded argv and performs no network, recording, or analysis. Execution additionally requires literal `--hardware-grant tcp-stereo-tone`, to be supplied only after the coordinator's exact **`HARDWARE_GRANT tcp-stereo-tone`**. The helper supports physical durations 1–3 seconds and captures two additional seconds in whole 200 ms windows using fixed `pw-record` line-in target 57 at 44.1 kHz signed-16 stereo. It checks full sample length, invokes the existing 440/880 Hz/strength analyzer, rejects silent/truncated promotion, bounds/kills both subprocesses and closes its file. Raw media remains solely at the explicit private output; the helper itself still does not prove audible playback.

Until a new authorized test succeeds, proof is local-only: **no audible playback on the device, physical acceptance of these tone frames, clock sync, retransmission on the tone stream, timing recovery, or long-duration behavior is claimed. `qualified_surrogate=false`.** No hardware, discovery, routing/default audio, or reset operation is performed by the local tests or `--plan`.

### Harness refinements — still local only

`tools/test_capture_raop_tcp_tone.py` has **8 offline harness tests** covering recorder statuses, raw completeness, real signal analysis, invalid input, grant gating, private-path reservation and owned-group lifecycle. No network, `pw-record`, or platform-audio operation is used. Recorder/source processes are inert mocks except for a bounded local Python process-group cleanup fixture: that deliberately TERM-ignoring wrapper and its grandchild are terminated and the wrapper is reaped without signaling unrelated groups.

A physical recorder status **1 is permitted only after source exit 0 and exact full raw PCM length**, followed by the unchanged stereo frequency/strength and sustain checks. Its real status is retained as `capture_exit`; neither status 0 nor status 1 alone proves success. Missing, short or oversized files, all other statuses, zero/failed analysis, source error and existing output stay failures. Both actual children use `start_new_session=True`; cleanup verifies their specific group/session before group-scoped TERM, a bounded grace period, then group-scoped KILL if necessary and final `communicate()`. There is no `pkill`, name match, or unbounded wrapper-only kill.

For two source seconds, the checked command captures four seconds at 44.1 kHz signed16 stereo, **176,400 frames / 705,600 bytes**, in exactly 20 whole 200 ms analyzer windows. The raw file is a new explicitly supplied path outside the repository. Physical execution still requires the exact fresh `HARDWARE_GRANT tcp-stereo-tone`; this follow-up and plan mode authorize none. A successful mocked or physical capture cannot promote `qualified_surrogate=false` or `full_fidelity_audio_qualified=false`, nor by itself certify audible playback.

### One authorized two-second tone / four-second line-in observation

The single subsequently authorized invocation completed with `source_exit=0`, recorder `capture_exit=1`, and controller exit 0. The actual recorder status is not rewritten as zero: its document-established normal sample-count status 1 was accepted only with exact sample completeness and passing analysis. The private raw file had exactly **705,600 bytes / 176,400 stereo frames / 20 complete 200 ms windows**. The unmodified analyzer returned **11 positive windows, longest contiguous run 11, total 20**. That is an actual fixed-line frequency/strength observation, unlike the preceding offline mocks. The raw capture and its private pathname remain outside repository evidence.

The strict-CSeq, real ANNOUNCE-generated RSA/AES, separate TCP media socket and genuine RECORD-gated source were unchanged; there were no retries, discovery, receiver substitution, UDP/interleaved fallback, microphone/monitor substitution, audio-routing changes or administration. The driver does not preserve the source's report stdout, so this invocation did **not** produce a new retained list of RTSP statuses, CSeq values, per-frame data or UDP timing counts: the previous one-frame observations are not substituted for this run. Both child processes waited/reaped under owned-group cleanup, and normal source cleanup completed without a controller failure. The lane was explicitly released as `HARDWARE_RELEASE tcp-stereo-tone`.

This is **not audible external-airout playback verification**. Positive centroid/total-strength and exact-byte checks do not prove exact waveform, equal encoding gain/phase, receiver buffer/decode state, clock sync, or recovery. Remain `capture_is_playback_verification=false`, `full_fidelity_audio_qualified=false`, and `qualified_surrogate=false`. Any further interpretation or test needs a new scoped authorization; none is inferred from these positive window counts.
