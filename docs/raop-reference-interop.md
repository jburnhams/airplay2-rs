# Third-party RAOP interoperability

## Physical baseline: PulseAudio 16.1

A privately launched [PulseAudio 16.1](https://github.com/pulseaudio/pulseaudio/blob/e5ad31e873eed62bc580a86a61177047f9e8c491/src/modules/raop/raop-client.c) instance successfully played the generated stereo tone test through the actual gen 1 AirPort named the gen 1 device.

The isolated daemon used private Unix control sockets, an explicit RAOP sink limited to that device, `protocol=UDP`, `encryption=RSA`, `codec=ALAC`, and immediate streaming of the generated waveform. It did not modify or replace the existing desktop audio service, advertise a receiver alias, or require a device reset. The public implementation and its RAOP module were compiled in a temporary directory, with only local Meson/Ninja tools. An ordinary PulseAudio installation was never written into the host system directories.

The relevant observed source/state behavior is concrete:

- OPTIONS, ANNOUNCE, SETUP, RECORD, SET_PARAMETER, and FLUSH progressed successfully.
- The AirPort sent timing requests while RECORD was being negotiated. The PulseAudio OOB UDP callback replied to them before RECORD completed, and continued periodic replies afterward.
- The source sends its initial timing packet before RECORD, including real-time NTP fields.
- Its normal UDP control/timing ports are 6001/6002. The public RAOP client's connection line uses the RAOP server address; the stream URI is built from the local address.
- Its `ALAC` packet path is material, whereas its `PCM` path in this version emits silence. `write_ALAC_data` swaps each stereo PCM sample into network order and can emit an uncompressed ALAC escape representation. This is a specific implementation behavior to compare, not an assumption about how AirPlay 2 should work.

The raw 44.1 kHz, stereo, 16-bit capture contains 1,764,000 bytes, exactly ten seconds. **Each channel passed 22 contiguous 200 ms frequency checks**: 440 Hz on the left and 880 Hz on the right. Strong expected tone energy was over 5× the other channel and over 20× the 50 Hz ambient contribution in each accepted window. This established an independently implemented, physical playback baseline, distinguishing a passing physical receiver and line input from the then-failing Rust client. `tools/verify_raop_audio.py` now checks actual frame counts, full capture lengths, and these interval measurements without embedding the audio itself.

No related surrogate qualification is claimed from that sender alone. The next work is to match and isolate the passing protocol/lifecycle behavior in my sender with actual physical audio evidence.

## Working independent reference

The `node_airtunes2` sender at [commit `791e363`](https://github.com/mcfisto/node_airtunes2/tree/791e363aed08f7e6ed8024cf2ba3db3ba74d5310), packaged as `airtunes2` 2.0.0, played through this repository's Rust RAOP receiver over loopback. Its documentation targets AirPort Express using the legacy AirTunes v2 over UDP protocol, not AirPlay 2. Its BSD license and original-author credits are retained in the temporary reference source; it is not vendored here.

The temporary Node/V8 compatibility changes affect only the native binding API. The Apple ALAC, AES, RTSP, and UDP code remains unchanged for the protocol comparison. Raw generated WAV input is stereo PCM, 44.1 kHz, 16-bit little-endian, with 440 Hz left and 880 Hz right tones. Audio verification is through real RTSP/setup/record, UDP media, RSA negotiation where enabled, ALAC decoding, and examination of decoded sample content, not an HTTP or RTSP success alone.

| Case | Result |
| --- | --- |
| Unencrypted ALAC, third-party client | 263,296 stereo frames; strong intended channel frequencies, zero concealed packets |
| Fixed legacy RSA-wrapped key against a different test receiver key pair | `400` at ANNOUNCE; RSA-OAEP decryption failed, before media |
| AES key explicitly wrapped to the matching fixture public key | Encrypted ALAC accepted; 263,648 stereo frames, zero concealed packets, correct channel frequencies |

The explicit public-key substitution is **only a configured test key-pair fixture**, not a claim that the physical AirPort's key or legacy fixed-key behavior has been qualified. The generated receiver's private key stays in process memory. The example can write only the corresponding public key, in a caller's private temporary directory, for this matching-pair test. The failed fixed-key observation is kept as a negative compatibility case rather than weakening key validation or inventing an unrelated fallback.

The sanitized observations are in [the profile](../tests/captures/owned-receiver/node-airtunes2-local.json), exercised by `cargo test -p airplay2 --test raop_semantic_profile`. They are not a full packet replay corpus and explicitly do not qualify the physical gen 1 surrogate.

## Reference differences relevant to the sender investigation

The reference's documented/source-level behavior provides concrete differences to isolate, not already-proven fixes:

- Its normal starting client UDP ports are control 6002 and timing 6003. The current Rust client binds ephemeral control/timing ports and connects them to the server timing/control ports.
- Its timing UDP socket is unconnected. It accepts a receiver clock request from an allowed device, echoes that request's transmit timestamp, and returns `80 d3 00 07` with receive/transmit timestamps.
- It uses Apple ALAC encoding and pads the stream to 352-frame packets. A controlled 1,408-byte PCM input produced 411 bytes of ALAC in its native encoder smoke test.
- It builds RTSP URIs using the local source address, matching the client source SDP connection.
- It uses the presence of `Apple-Response` to select encrypted ALAC. The Rust receiver now returns a real signed response when it has a configured private key and identity, and the third-party client accepted the resulting encrypted path with a matching wrapped key.
- Its request generation uses codec, session, and timing behavior that should be compared with an actual physical passing trace before changing production defaults. No source comparison alone is physical proof.

## Bounded private receiver example

`cargo run --example raop_decode_receiver` creates a bounded, loopback-only, non-advertised receiver. An optional second CLI argument writes only a public key for a deliberately configured matching-key test. The receiver reports port, playback, termination, sample counts, and channel-frequency checks. It does not advertise an AirPort service on the LAN and does not publish audio or private key material. `ReceiverConfig::bind_addr` and `advertise` provide the network scope; default behavior remains public binding with advertisement. An ephemeral listener's advertised port also reflects its real bound port rather than the requested zero.

The current gen 1 Rust fuzzer also plays with RSA-encrypted ALAC. After `sync_and_timing_before_record` started servicing incoming timing requests while awaiting RECORD, `RECORD` returned 200. A local result recorded **375 audio frames** and **six timing requests and responses**. The line-in capture identified the expected 440 Hz left and 880 Hz right channels. This establishes that timing is a startup-order problem, not evidence that this AirPort cannot decode the normal ALAC encoder. It does not establish a complete surrogate. A separate current `sync_and_timing_before_record_pcm` run also returned RECORD 200 and measured the expected stereo with six timing requests and responses across 375 frames. Initial sync is not required in the control case: `initial_timing_without_initial_sync` passed. Removing the initial timing request breaks both codecs despite the pre-RECORD responder. These are measured, bounded physical driver results, not a claim that the production public client matches them.

The production public client now sends its initial timing request and uses a dedicated receive-driven timing worker, rather than waiting for a 100 ms control poll. Its unit regressions require a reply within 50 ms after the old polling opportunity and verify that both media tasks and all three UDP sockets are released at shutdown. With `RAOP_RECORD_ACK_REQUIRED=1` in the bounded example (so the short diagnostic RECORD override is disabled), production received genuine RECORD 200 responses on the physical gen 1 and played both unencrypted PCM and RSA-encrypted ALAC. Two repeat sessions per codec each produced **15 contiguous 200 ms stereo windows**, with 440 Hz on the left and 880 Hz on the right. This is measured ordinary-client playback, not a manufactured RTSP response.

The selected [gen 1 surrogate profile](gen1-surrogate.md) is still draft. It initiates receiver timing after SETUP, services it while RECORD is outstanding, and has independent third-party RSA/ALAC stereo evidence through a configured matching key pair. Current physical control observations include PAUSE returning 501, followed separately by FLUSH returning 200 and then RECORD returning 455. The draft returns the observed PAUSE 501; a working pause/resume sequence and recovery equivalence are not established and no such responses are manufactured.

PulseAudio's independent physical baseline is now established, and the direct Rust `sync_and_timing_before_record` ALAC/PCM cases passed with measured sound. The active remaining engineering phase is to finish the production caller path, explicitly labelled impairment/control fuzz cases, and the eventual gen 1 surrogate with equivalent verdicts. Tests or RTSP acknowledgement alone never substitute for physical media or replay evidence.
