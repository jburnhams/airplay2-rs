# airplay2-rs

An attempt at a pure Rust AirPlay 1 and 2 audio sender. **Not usable yet.**

## Status (2026-12-01)

- **First real-hardware audio verified** on an Apple AirPort Express gen 2
  (`AirPort10,115`, `AirTunes/366.0`), measured on analog line-in:
  - AirPlay 2 transient pairing (SRP), encrypted RTSP, PTP master clock sync,
    real-time UDP audio (`type=96`, ChaCha20-Poly1305)
  - Both PCM (big-endian L16) and ALAC 44.1 kHz / 16-bit stereo with clean
    L/R separation (440 Hz L / 880 Hz R, 1.00 spectral purity), volume control,
    and mute/unmute
- Other real hardware (HomePod, Sonos, AirPort Express gen 1 / AirPlay 1 RAOP)
  is not yet verified.
- Much of the code and many of the tests were machine-generated and are being
  audited. Expect large parts to be rewritten or removed.

The plan is to rebuild a small core that is tested against independent
implementations (shairport-sync, OwnTone, pyatv) and real hardware before anything
is called working. Device notes live in [`docs/devices/`](docs/devices/).
[`fuzz/`](fuzz/README.md) fuzzes the plist, TLV8, AirPlay 1 encryption and ALAC
code against C implementations (libplist, pair_ap, Shairport Sync, Apple ALAC).

## License

Licensed under either of Apache License, Version 2.0 or MIT license at your option.
