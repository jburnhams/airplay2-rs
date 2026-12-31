# airplay2-rs

A Rust implementation of AirPlay 1 (RAOP) and AirPlay 2 **audio sending and
receiving**. The goal is a complete, interoperable audio client and server with
versioned, testable device surrogates. Video, photos, and screen mirroring are
out of scope.

The project is experimental. Code coverage, a successful handshake, or a passing
self-loopback test is not a device-support claim.

## Current status

Updated 2026-12-21 at commit `32e0ef0`.

### Sender

| Path | Evidence | Supported envelope |
| --- | --- | --- |
| AirPlay 2 to AirPort Express gen 2 | **Audible physical-hardware verification** | `AirPort10,115`, `AirTunes/366.0`; transient SRP pairing; encrypted RTSP; PTP; realtime UDP `type=96`; 44.1 kHz, 16-bit stereo PCM and ALAC; volume and mute/unmute |
| Other AirPlay 2 devices, codecs, and transport modes | **Development/differential coverage only** | Buffered TCP, AAC/AAC-ELD, 24-bit and 48 kHz paths have implementation and/or emulator coverage, but no general physical-device support claim |
| RAOP / AirPlay 1 | **Development coverage only** | Protocol, crypto, streaming, mock, and integration code exists; audible PCM and RSA-ALAC playback is verified on one physical device (AirPort Express gen 1, line-in recording; see [the gen 1 note](docs/devices/airport-express-gen1.md)), with no broader hardware claim |
| Multi-room | **Emulator coverage** | Dynamic receiver membership and synchronized playback have loopback tests; physical multi-room playback is not yet verified |

The AirPort Express gen 2 result was measured on its analog output with separate
440 Hz and 880 Hz stereo tones. It does not imply support for other devices,
firmware versions, codecs, or transport modes. The hardware fixes and original
result are recorded in commit
[`b4dd4e2`](https://github.com/jburnhams/airplay2-rs/commit/b4dd4e20e6ac1dab5e619d1750c20057e7ce1ce7).

### Receiver / server

| Path | Evidence | Current boundary |
| --- | --- | --- |
| AirPlay 2 `Universal` profile | **Rust sender ↔ Rust receiver loopback** | Live TCP sessions, encrypted control, realtime and buffered audio, codecs, metadata, controls, and multi-room scenarios are under test. This is a synthetic superset, not a physical-device model |
| AirPlay 2 `AirPortExpressGen2` profile | **Partial reference observations + loopback** | Reproduces selected discovery, response, plist, state, and error behaviors observed on `AirPort10,115`. It is not yet an identical or fully qualified surrogate |
| RAOP / AirPlay 1 receiver | **Experimental** | Protocol and session code exists, but independent-sender qualification and several output/decoding paths remain incomplete |

No Rust receiver profile is yet qualified against Apple Music/iTunes or an
iOS/macOS sender. The next physical qualification target is AirPort Express gen
1, both to prove the RAOP sender path and to establish a second reference
device.

See the [device evidence ledger](docs/devices/README.md) for exact claims and
historical limitations.

[How this library is checked](docs/how-it-is-checked.md) explains the oracles,
the line-in measurement and the surrogates behind those claims.

## Evidence labels

Documentation and future machine-readable reports use these distinctions:

- **Physical hardware**: the stated scenario passed on the named device and
  firmware; audible scenarios also require output verification.
- **Independent interoperability**: the crate interoperated with a separate
  implementation, not only itself.
- **Differential**: the same scenario ran against a reference and the surrogate
  and their normalized behavior matched.
- **Loopback**: the crate's own components passed together. Useful regression
  coverage; not independent support proof.
- **Unverified**: code or historical observations exist, but the scenario has not
  met the applicable gate.

## Development

Run deterministic library and surrogate tests without Python or physical
hardware:

```sh
cargo test -p airplay2 --lib
cargo test -p airplay2 --test receiver_emulation_tests
```

Run the separate Python-receiver integration workspace after installing its
dependencies:

```sh
python3 -m venv "$HOME/.virtualenvs/airplay2-rs"
. "$HOME/.virtualenvs/airplay2-rs/bin/activate"
python -m pip install -r airplay2-receiver/requirements.txt
AIRPLAY_TEST_INTERFACE=lo cargo test --workspace -- --test-threads=1
```

Use `AIRPLAY_TEST_INTERFACE=lo0` on macOS. These integration tests are not all
ignored; the Python receiver must start successfully. See
[integration test guidance](tests/README.md) for system dependencies and CI
commands.

Compare the current AirPort Express gen 2 emulator with a physical reference
(the tool sends pairing and state-changing probes):

```sh
cargo run --example diff_express_gen2 -- <device-ip>:7000
cargo run --example diff_express_gen2 -- <device-ip>:7000 --fuzz 40 --seed 42
```

This comparator is specific to the current gen 2 profile. Read the
[device-surrogate procedure](docs/device-surrogates.md) before treating its
output as a support result.

## Repository map

- `site/`: the project site published to GitHub Pages by `.github/workflows/pages.yml`
  (`npm ci && npm test && npm run build` in `site/`). Its feature matrix page is read from
  `tests/feature_matrix/features.yaml` at build time.
- `src/client/`, `src/connection/`, `src/streaming/`: high-level sender and
  streaming pipelines.
- `src/receiver/`: RAOP receiver and shared receiver infrastructure.
- `src/receiver/ap2/`: live AirPlay 2 receiver and device profiles.
- `src/protocol/`: pairing, plist/TLV, RTSP, RTP, RAOP, PTP, and crypto.
- `integration_tests/`: separate-workspace tests against the Python receiver.
- `tests/receiver_emulation_tests.rs`: sender-to-emulated-receiver end-to-end
  coverage.
- `examples/diff_express_gen2.rs`: physical-reference versus emulator comparator.
- `fuzz/`: parser and differential fuzzing against independent C
  implementations.

## Roadmap and testing guides

- [Roadmap to full AirPlay audio client/server](docs/roadmap.md)
- [Building real-device-backed surrogates](docs/device-surrogates.md)
- [Physical device testing](tests/README_DEVICE_TESTING.md)
- [Capture provenance and formats](tests/captures/README.md)
- [Independent receiver interoperability](tests/receiver/INTEROP_TESTS.md)
- [Historical device logs](docs/devices/README.md)

Much of the original code and test suite was machine-generated and remains
under audit. Contributions should preserve the distinction between implemented,
self-tested, independently interoperable, and physically verified behavior.

## License

Licensed under either of Apache License, Version 2.0 or MIT license at your
option.
