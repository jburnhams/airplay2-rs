# Gen 1 semantic replay

`tools/raop_semantic_replay.py` executes the nine **named observations** in
`tests/captures/airport-express-gen1/airtunes-105.1/draft-differential.json` against the
current Airport Express gen 1 draft receiver profile. It has no physical-target option.
Every scenario starts a new IPv4-loopback receiver, creates fresh ephemeral receiver/RSA
and session/AES credentials, and runs the **unmodified** `examples/raop_fuzz.rs` over real
RTSP, RTP, recovery, sync, timing, and control sockets. The private local receiver decodes
the ciphertext stream to local stereo samples.

This is executable semantic replay with a deterministic named scenario, fixed source
properties, and fresh protocol credentials. It is not replay of stored packets, keys,
recorded audio, volatile ports, or timestamps. Fresh key/session selection and measured
elapsed time are intentionally nondeterministic and do not affect scenario identity or
comparison. It is not proof of physical acoustic fidelity or complete protocol
qualification: **`qualified_surrogate` is always `false`.**

## Dependencies

- Python 3 (standard library only).
- A checked-out project containing `Cargo.toml`.
- The reserved `tools/raop_surrogate_diff.py` and its bounded fixture. The runner reuses
  its observation allow-list and comparator but does not modify or execute it as a shell
  command.
- Rust plus the locally buildable `raop_fuzz`, `raop_decode_receiver`, and the companion
  test binary `tests/raop_semantic_replay.rs`.

The runner builds only these fixed local projects. It never accepts an artifact command,
runs fixture text, downloads data, uses mDNS, uses an iPhone relay, or connects to a
physical receiver. It does not need Internet access, a machine/private fixture key,
physical line-in audio, or global audio configuration changes.

## Offline checks and help

```sh
python3 tools/raop_semantic_replay.py --help
python3 tools/raop_semantic_replay.py --self-test
cargo test --test raop_semantic_replay
```

The self-test checks all nine case identities, exact negative controls, preservation of
the distinct 1-second and 3-second duplicate observations, strict value bounds, raw-error
redaction, and atomic no-replace output behavior. It neither begins a media session nor
contacts a receiver. The Rust tests make real loopback OPTIONS exchanges using new fresh
keys. They check that a correctly signed response is accepted only with explicit expected
MAC verification, and that **both missing and wrong-key Apple-Responses fail without
fallback**.

## Execute the full local replay

```sh
python3 tools/raop_semantic_replay.py \
  --output target/raop-semantic-replay/run-1.json
```

Use a new output pathname for each run. No existing output is replaced. To select cases,
repeat `--case`; every matching original observation remains present, including both
duplicate observations:

```sh
python3 tools/raop_semantic_replay.py \
  --case duplicate_frame_with_clock \
  --output target/raop-semantic-replay/duplicates.json
```

The default `--strict-apple-response` performs a separate, actual strict OPTIONS preflight
against the same freshly started local receiver, with its freshly generated public key,
before each media case. Sender negotiation then continues through the stable fuzzer
interface. **The preflight is not misreported as verification by the media driver:** its
OPTIONS processing does not currently expose expected-MAC verification. Selecting
`--no-strict-apple-response` explicitly disables the additional preflight; it does not
turn on permissive verification or provide a hardware-key fallback. By default a bad
strict-control result prevents the media case from proceeding.

`--output existing-report.json --print-report` validates the bounded report's case IDs,
control fields, audio summary, and qualification boolean, then prints it. This reads a
report only; it never executes a scenario or treats a report field as a command.

Each receiver, sender, strict probe, readiness operation, and build has a bounded lifetime.
All scratch material, receiver-private keys, audio chunks, fuzzer artifacts, and raw
stdout/stderr are in a newly created private temporary directory and are discarded. A
failed or interrupted case cannot publish a fabricated success. The Rust integration
test's default test run includes the negative Apple-Response controls; its positive
`strict_options_probe_from_runner` helper is normally `#[ignore]` because the Python runner
must supply its loopback target and fresh public key explicitly.

## Report and meaning

The compact JSON contains, per ordinary source observation:

- case ID, original ordinal, allow-listed case name, and requested integer source duration;
- expected/actual draft negotiation, RECORD, error, recovery, duplicate/reorder, pause,
  flush, and resume/resumed-RECORD statuses;
- fuzzer-observed timing counts, frames, and elapsed wall-clock time; the stable
  driver does not surface a pre-RECORD clock status, so it is explicitly marked
  unreported rather than inferred;
- actual local decode format, decoded stereo-frame count, concealment count, finite
  440/880 Hz tone energies, cross-tone energy, and a local stereo-verified verdict;
- Boolean comparisons for draft control/errors/audio, the **observed** local comparison
  against the recorded physical control, and whether that result agrees with the source's
  `normalized_control_comparison_matches` label.

The public report excludes addresses/ports, raw diagnostics, private and session keys,
raw audio, and packet captures. Unknown diagnostic errors are redacted; they are not
accepted as expected errors. The timings report is machine-readable audio evidence, not
a literal transcript of on-wire bytes. Negative outcomes remain negative: a PAUSE 501 and
a FLUSH 200 followed by resumed RECORD 455 cannot collapse into HTTP/RTSP success. Empty
recovery-request lists mean the local receiver requested no recovery for that particular
run, **not that recovery is supported or accepted**. The 1-second duplicate's weaker
comparison remains distinct from the matching 3-second observation.

Physical line-in listening, random/repeated physical timing, acoustic channel placement,
and wider firmware/protocol qualification need a separate hardware grant. No such work
is included in the command above.

## Separate `recovery-calibration` comparison

A later, separately bounded comparison uses the retained three-second physical
RECOVERY matrix and the current parent recovery parser/fuzzer without modifying
this original fixture or replay. It records exact measured request/retry shapes
and marker-gated audio separately from fresh-key local protocol behavior.
See [the recovery-calibration replay guide](gen1-recovery-replay.md), the dedicated
`tools/raop_recovery_replay.py`, and
`tests/captures/airport-express-gen1/airtunes-105.1/recovery-semantic-comparison.json`.
It does not contact hardware, change the original 1-second/3-second duplicate
distinction, lower the physical marker gate, or make this a full surrogate.

## Measured initial all-case run

Against the supplied snapshot, a real run of all nine observations completed with
`status=all_semantic_transcripts_matched`. Source durations were unchanged. All nine
strict local preflights accepted the correctly signed response. The observed local
control/control-match statuses also agreed with all nine source labels, including the
weaker 1-second duplicate. The first run produced these bounded results:

| Observation | Source seconds | Stereo frames | Timing req/responses | Error or control result |
|---|---:|---:|---:|---|
| `sync_and_timing_before_record` | 1 | 44,352 | 1/1 | none |
| `sync_and_timing_before_record_pcm` | 1 | 44,352 | 1/1 | none |
| `duplicate_frame_with_clock` | 1 | 44,352 | 1/1 | none; physical comparison did not match |
| `reordered_frame_with_clock` | 1 | 44,352 | 1/1 | none |
| `recovery_full_original_with_clock` | 1 | 44,000 | 1/1 | forced-gap error; no receiver requests |
| `recovery_suffix_original_with_clock` | 1 | 44,000 | 1/1 | forced-gap error; no receiver requests |
| `pause_resume_with_clock` | 1 | 10,912 | 1/1 | PAUSE 501, before audio |
| `flush_resume_with_clock` | 1 | 10,912 | 1/1 | FLUSH 200, resumed RECORD 455, before audio |
| `duplicate_frame_with_clock` | 3 | 132,352 | 2/2 | none; physical comparison matched |

All decoding summarized as 44,100 Hz, two-channel locally verified stereo with no
concealed samples in this run. That says nothing about what a physical device would emit.
Run artifacts remain in the caller-selected fresh output directory; the measured raw
report is supplied separately to the parent, not added as unreviewed repository evidence.

## Validation status

In the supplied parent-snapshot worktree, the focused tests for `raop_gen1_surrogate`,
`raop_semantic_profile`, and `raop_semantic_replay`, `cargo test --all-targets`, the Python
self-test, and `cargo fmt --all -- --check` passed. The runner's positive strict probe is
executed through the default runner command as described above; ordinary test discovery
intentionally skips that one environment-dependent helper.

Full `cargo clippy --all-targets --all-features -- -D warnings` was attempted and is **not
green** because of two existing parent-snapshot findings: `clippy::too_many_lines` in
`src/receiver/server.rs:89` and `clippy::doc_markdown` in
`src/discovery/advertiser.rs:272`. Those files are outside this runner's ownership and were
not modified. No runner file was changed to suppress either finding.
