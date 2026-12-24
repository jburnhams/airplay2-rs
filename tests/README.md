# Integration tests

The repository has two test layers with different dependency and evidence
requirements. Keep them separate when reporting a result.

## 1. Rust library and receiver tests

These do not require the Python receiver or physical hardware:

```sh
cargo test -p airplay2 --lib
cargo test -p airplay2 --tests
cargo test -p airplay2 --test receiver_emulation_tests
```

`receiver_emulation_tests` starts live in-process AirPlay 2 receivers and connects
the Rust sender to them. This is valuable loopback regression coverage; it is
not independent interoperability or physical-device proof.

CI also checks all features, formatting, Clippy, documentation, and multiple
operating systems. See `.github/workflows/ci.yml` and
`.github/workflows/receiver-tests.yml`.

## 2. Python receiver integration workspace

`integration_tests/` is a separate workspace package. Its tests start the
bundled Python `airplay2-receiver` in a temporary directory, connect the Rust
sender, save audio/RTP data, and inspect the result. These tests run by default;
they are **not** uniformly marked `#[ignore]`.

### System dependencies

Ubuntu/Debian, matching the CI setup:

```sh
sudo apt-get update
sudo apt-get install -y \
  libavformat-dev libavcodec-dev libavdevice-dev libavutil-dev \
  libswscale-dev libswresample-dev libavfilter-dev \
  portaudio19-dev alsa-utils
```

For the all-features Rust CI checks, also install `libasound2-dev`.

macOS:

```sh
brew install portaudio ffmpeg
```

### Python dependencies

Use a virtual environment outside the checkout:

```sh
python3 -m venv "$HOME/.virtualenvs/airplay2-rs"
. "$HOME/.virtualenvs/airplay2-rs/bin/activate"
python -m pip install -r airplay2-receiver/requirements.txt
```

Cargo invokes `python3` by default, so activate this environment in the shell
that runs the tests. A startup error such as
`ModuleNotFoundError: No module named 'netifaces'` is an environment/setup
failure, not an AirPlay audio result.

### Run

Linux:

```sh
AIRPLAY_TEST_INTERFACE=lo cargo test -p integration_tests --release -- \
  --test-threads=1 --nocapture
```

macOS:

```sh
AIRPLAY_TEST_INTERFACE=lo0 cargo test -p integration_tests --release -- \
  --test-threads=1 --nocapture
```

Run every package (library plus integration workspace):

```sh
AIRPLAY_TEST_INTERFACE=lo cargo test --workspace -- --test-threads=1
```

Run one existing integration target or named test:

```sh
AIRPLAY_TEST_INTERFACE=lo cargo test -p integration_tests \
  --test aac_streaming --release -- --test-threads=1 --nocapture

AIRPLAY_TEST_INTERFACE=lo cargo test -p integration_tests \
  test_pcm_streaming_end_to_end --release -- --test-threads=1 --nocapture
```

There is no need to pass `--ignored` for the normal Python integration suite.
`--test-threads=1` avoids dynamic-port/receiver-discovery interference and keeps
resource use predictable. Each receiver still requests a dynamic port and runs
in its own temporary directory.

## Environment variables

The test harness sets these on each Python subprocess:

- `AIRPLAY_FILE_SINK=1`: write received audio rather than require an audio
  device.
- `AIRPLAY_SAVE_RTP=1`: save RTP data for diagnostics.
- `AIRPLAY_TEST_INTERFACE`: select the interface used for discovery; defaults
  to `lo0` on macOS and `lo` on Linux when not set.

Do not commit generated pairings, audio, packet data, or logs containing device
or network secrets.

## Diagnostics

The receiver runs from a temporary copy of `airplay2-receiver/`, so generated
raw audio does not normally land in the source directory. When a test uses the
shared diagnostics support, reports are stored under:

```text
target/integration-tests/<test-name>/<timestamp>/
```

These can include `test.log`, received audio, spectra, and RTP captures. Pass
`--nocapture` to see startup and receiver logs. When reporting a failure, retain
the complete command, host OS, active Python (`which python3`), dependency
versions, and the diagnostic directory before it is cleaned up.

Useful audio inspection commands for retained raw 44.1 kHz stereo PCM:

```sh
ffmpeg -f s16le -ar 44100 -ac 2 -i received_audio_44100_2ch.raw output.wav
ffmpeg -i output.wav -filter_complex showwavespic=s=1024x240 waveform.png
```

Confirm the actual sample format/rate from the test before applying this
example; 24-bit, 48 kHz, and AAC paths have different analysis requirements.

## CI

`.github/workflows/integration.yml` installs Python and native dependencies,
verifies imports, builds release code, starts the Python receiver once as a
smoke test, and runs:

```sh
cd integration_tests
cargo test --release -- --test-threads=1 --nocapture
```

The workflow supplies `AIRPLAY_TEST_INTERFACE=lo` or `lo0` and uploads selected
artifacts on failure. A green run demonstrates integration with this specific
Python implementation and its local modifications; it does not qualify Apple
hardware or the Rust receiver.

## Adding tests

1. Reuse `common::python_receiver::PythonReceiver` and its audio/diagnostic
   helpers rather than starting ad hoc subprocesses.
2. Assert startup, protocol behavior, received/decoded audio, and cleanup.
   Never turn missing fixtures or a failed receiver start into success.
3. Keep tests serial-safe and deterministic; use unique test names and random
   source seeds recorded in diagnostics where needed.
4. Do not label self-generated data as a real capture. Follow
   [capture provenance rules](captures/README.md).
5. Run the new target and the complete integration package, then add it to CI if
   it has no additional hardware dependency.

Physical-device and independent-sender tests belong in the procedures described
by [device testing](README_DEVICE_TESTING.md) and
[receiver interoperability](receiver/INTEROP_TESTS.md), not in the ordinary
Python loopback result.

## Feature matrix

`feature_matrix/features.yaml` lists every sender feature against every
receiver profile and the real gen 1 AirPort Express, and
`feature_matrix.rs` runs it: our sender against our receiver over loopback,
checking the decoded audio sample by sample (tone and phase for AAC).

    cargo test --all-features --test feature_matrix -- --nocapture

- `AIRPLAY_MATRIX_MDNS=1` adds the discovery cases (needs a network with mDNS).
- `AIRPLAY_MATRIX_GEN1=<ip>:5000` runs the hardware cases. They check that the
  device accepts each command.
- `AIRPLAY_MATRIX_LINE_IN=<source>` as well, with the device's output wired
  to that PipeWire input (`pactl list short sources`), records it and checks
  playback, volume, pause, seek, second track and reconnect by ear.
- `MATRIX_CASE=<case>` and `RUST_LOG=…` narrow a failure down.

Add a feature to the `features` list and the file will not pass until every
device says what should happen for it.
