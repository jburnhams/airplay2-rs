# Gen 1 `recovery-calibration` replay comparison

This is a separately bounded semantic comparison, not a replacement for the
[nine-case gen 1 draft replay](gen1-replay.md). It does not modify, merge into,
or reinterpret `draft-differential.json`; its 1-second and 3-second duplicate
observations remain distinct. `qualified_surrogate` remains **false** in both
the physical input and replay report.

## Inputs and evidence boundary

`tests/captures/airport-express-gen1/airtunes-105.1/recovery-semantic-comparison.json`
contains sanitized measurements from the nine retained timed physical cases:
gap lengths 1, 4, and 16 crossed with observe, full-original, and suffix-original.
Each selected case lasted three seconds, returned RECORD 200, completed its
expected timing exchanges, and retained a passing physical baseline-tone check.
Failed batches that timed out before the startup fix are not included.

The retained physical request records preserve first-sequence/count pairs,
message length, optional control header length, time after gap, and responses
sent. The comparisons do not compress distinct request groups into an inferred
count. In particular:

- physical gap-1 request bursts occur at first/count `[16, 1], [31, 1], [46, 1]`;
- gap-4 observe has **20 individual** single-sequence requests, not five
  four-packet requests;
- gap-4 full-original sends **4** responses, while gap-16 full-original sends
  **16**, and neither later request covering the gap is observed;
- gap-16 observe retains its actual **79 requests**, including only four requests
  covering the last missing sequence rather than an invented complete fifth group;
- gap-16 suffix preserves the actual request pattern and lack of further retries,
  rather than applying the weaker suffix pattern of gap-1 or gap-4.

Every meaningful physical request is an 8-byte `0x55` request; the first sequence
is at offset 4 and count at offset 6. The old 12-byte form is explicitly
**negative**: it is not reclassified as a short request. The optional 16-byte
timestamp-bearing request is tested only independently over loopback and is
never inferred on this physical device. Missing requests, wrong answers, and
suffix-preserving responses are negative inputs, not fabricated protocol success.

Physical baseline pass and marker verification are **separate outcomes**. The
unchanged physical criterion is marker observation with correlation >= **0.95**
on both channels. Full-original correlations remain below that threshold:

| Gap | Observe L/R | Full original L/R | Suffix original L/R |
|---:|---:|---:|---:|
| 1 | .197907 / .212171 | .798835 / .823811 | .228444 / .221426 |
| 4 | .157219 / .155260 | .862738 / .889877 | .224988 / .232908 |
| 16 | .180402 / .223136 | .927235 / .929328 | .181224 / .180221 |

These are physical marker failures under the existing gate, not proof of acoustic
equivalence or recovery support. Correlation windows and baseline tone-pass fields
are not RAW PCM exactness evidence. Earlier pre-startup timeouts cannot negate or
prove recovery behavior.

## Local execution

`tools/raop_recovery_replay.py` supplies actual fresh-key local RTSP/RTP/UDP
execution through the current parent-provided recovery receiver and fuzz driver.
The copied parent receiver/parser, receiver manager, fuzzer, and calibration
fixture are byte-for-byte preserved. The local fuzzer tape is generated afresh;
no captured packets, device keys, audio, session keys, volatile addresses/ports,
private paths, or arbitrary commands enter the fixture or replay report.

```sh
python3 tools/raop_recovery_replay.py --help
python3 tools/raop_recovery_replay.py --self-test
python3 tools/raop_recovery_replay.py \
  --output /tmp/recovery-calibration-report.json
python3 tools/raop_recovery_replay.py \
  --check-report /tmp/recovery-calibration-report.json
```

There is no physical-target or capture option. Each case has an explicit named
allow-list and three-second input, a separate fresh RSA key pair for the local
receiver, a matching `--rsa-public-key` argument to the fuzzer, a strict signed
OPTIONS preflight against that same fresh receiver/public key, and fresh AES
session material from ANNOUNCE. The strict OPTIONS control is separate from the
media driver's ordinary OPTIONS exchange and is not presented as verification
by that driver.

Only fixed `cargo build` / `cargo test --no-run` tasks and the fixed local
fuzzer/receiver/probe executables run. No endpoint CLI, recording sink, audio
player, arbitrary subprocess, Internet download, or mDNS discovery is provided.
Helper lifetimes are bounded. Private temporary files are deleted at the end
of the run, and sanitized reports are published atomically without replacing
an existing destination.

The report separates:

1. **Physical requests/retries and control observations**, retained per case,
   including exact request ordering/timing and response counts.
2. **Local protocol observations**, including actual RECORD status, answered
   timing request/response count, request fields/coverage/retries, response
   count, malformed request count, and the fuzzer's recovery outcome.
3. **Local baseline decode**, reporting decoded 44.1 kHz stereo-frame counts,
   concealment, and baseline tone energies. Local marker audio was not measured
   through line-in and `audio_success` remains false/unqualified.
4. **Physical baseline and marker results**, retained independently of local
   protocol results. No threshold is lowered and no marker mismatch is hidden
   by a local stereo decode success.

`--check-report` performs no network or media execution. It compares each
embedded physical case exactly to the independently sanitized retained input,
recomputes local and physical request summaries, checks finite strict marker
correlations and audio gates, and rejects altered or unsupported qualification
claims. Zero local requests are preserved as zero; they do not become inferred
receiver support or acceptance. `request_fields` retains unique first/count
order, and per-request times retain duplicate groups and pre-gap null times,
not just the unique first/count pairs. A changed contiguous count can remain
self-consistent in this semantic schema; it does not claim replacement of or
cryptographic binding to original raw captures. No count is inferred from the
datagram length, and a response-count mismatch is rejected.

## Measured local result

The final sanitized report is outside the repository at
`/tmp/raop-recovery-delivery.BUXCOv/report.json`. It was produced by the
current runner and checked by `--check-report`. All **nine** local cases reached
**RECORD 200**, exchanged **18 answered clock pairs in total**, had no record
timeouts, and had zero malformed recovery requests. Their local baseline stereo
decodes were **132,000**, **130,944**, and **126,720 frames** for gaps 1, 4, and
16 respectively. Each case returned `no_request_within_deadline`.

**All nine local cases observed zero recovery requests**, versus physical request
counts 5/1/36, 20/4/20, and 79/16/16 for observe/full-original/suffix-original
at gaps 1, 4, and 16 respectively. The report therefore preserves **nine
request-behavior differences**, not nine successful recoveries. It does not
establish how the local tape/skip operation interacted with the first streamer
packet. The physical gap-1 full-original case already provokes requests, so a
local sender-side gap-probe ordering issue is a possible cause to investigate
later. Zero local requests are not evidence of receiver recovery or of correct
sender fault injection.

Local full-original-vs-suffix acceptance and rejected answers are proved through
the independent real-UDP parser control below, **not falsely inferred from these
zero-request media runs**. Physical retry differences remain hardware-only:
full original answers **1/4/16 requests for gaps 1/4/16 with no subsequent
retries**, observer totals are **104 requests / 0 answers**, and suffix totals
are **72 requests / 72 answers**. All full-original and observer physical
correlations remain below the both-channel **>= .95** threshold.

Physical timing evidence can contain `after_gap_ms: null` when a real request
arrives before the first packet after the configured gap. That null is preserved
rather than describing an absent request or inventing an offset. The physical
gap-16 suffix case has no subsequent retry, unlike gap-1 and gap-4.

## Independent loopback/offline controls

- `tests/raop_recovery_replay.rs` directly tests the production
  `ControlReceiver` over real loopback UDP sockets with short bounded timeouts.
  It verifies exact 8-byte offsets/counts, explicit zero count, rejected old
  12-byte form, optional16-only-local parsing, bad modes/versions, missing
  request, full-original acceptance, and rejected suffix/wrong-sequence forms.
- The shared `tests/raop_recovery_calibration.rs` parent fixture remains
  unchanged and separately proves full-original PCM exactness for synthetic
  frames. That synthetic PCM test is not a claim about the physical capture
  windows or their visible non-PCM-range samples.
- The Python self-test checks bounded schema/inputs, all nine retained exact
  request/response relationships, distinct gap-4 and gap-16 exceptions, the
  optional16 local boundary, no missing-request inference, negative answer
  structures, strict >=.95 marker comparisons, tamper rejection, and atomic
  no-overwrite behavior. Synthetic parser unit fixtures are never counted as
  real replay cases.

## Validation status

Passed:

```sh
python3 tools/raop_semantic_replay.py --self-test
python3 tools/raop_recovery_replay.py --self-test
python3 tools/raop_recovery_replay.py --help
python3 tools/raop_recovery_replay.py --check-report /tmp/raop-recovery-delivery.BUXCOv/report.json
cargo test --test raop_recovery_calibration --test raop_recovery_replay \
  --test raop_semantic_replay --test raop_gen1_surrogate \
  --test raop_semantic_profile
cargo test --lib control_receiver::recovery_tests
cargo test --tests -- --skip \
  receiver::raop_playback::tests::recovers_lost_control_packet_in_sequence_order
cargo test --all-targets --no-run
cargo fmt --all -- --check
```

The explicit legacy guard skip is necessary because that parent-owned test
still expects the old padded 12-byte request. It fails with actual length 8 vs
expected 12 against the supplied parser; the copied calibration and new UDP
fixtures correctly require the old form to be rejected. The ordinary tests are
otherwise clean. `--all-targets --no-run` compiles benchmarks without executing
them or passing the test-only skip argument to Criterion.

`cargo clippy --all-targets --all-features -- -D warnings` was attempted. It
remains blocked by pre-existing parent-source lints: `clippy::too_many_lines`
in `src/receiver/server.rs:89` and `clippy::doc_markdown` in
`src/discovery/advertiser.rs:272`. Neither was changed in this replay lane.

Physical hardware testing and global audio routing remain owned and gated by
the recovery worker. This replay lane contacts neither the physical receiver
nor any other non-loopback endpoint. No commit, push, or PR was made.

## Parent follow-up: actual request and response behavior restored

The zero-request result above is a preserved **historical failure**, not the
current receiver result. Real three-second fuzzer experiments showed that
ordinary roughly eight-millisecond packets kept resetting `last_packet_at`.
The old 15-to-100 ms request window was therefore never eligible before the
gap was concealed. The missing packet was genuinely absent, a control peer
was known, and stereo decoding worked; the failure was in retransmission
timing rather than a missing test fault or a device-support conclusion.

Parent playback now ages the unresolved gap independently of continuing
packets and resets that age when the gap closes. The explicit gen 1 profile
emits single-sequence requests in bounded groups of four, capped at 64
sequences per helper pass. This covers the full missing window without
removing the manager's bounded request budget. Generic grouped request
behavior remains intact. Direct reorder and continuous-stream regressions
were added; the latter is not presented as an independently observed pre-fix
failure witness.

A subsequent fresh-key matrix is preserved at
`/tmp/river-pilot-1ddba174/e1e044c4-3bdf/gen1-recovery-batched.kf8x/all.json`
and passes `--check-report`. Its actual observations are:

- Every full-original gap size (**1, 4, and 16 packets**) produces its intended
  recovery requests and responses, and decodes **132,352 stereo frames with
  zero concealment** locally. Response counts are respectively 1, 4, and 16.
- The final comparison reports **two request-field differences**. Remaining
  timing/retry and incidental-loss differences are not normalized into an
  equivalence claim. There is no third-party, raw-capture or physical-speaker
  inference from these local decodes.
- Normalized report markers are accepted when the known request type is true,
  and raw observations may omit the marker. This fixes a structural checker
  bug only. It neither weakens field comparisons nor invents optional NTP
  timestamps or on-device 16-byte support.
- Physical marker/audio thresholds are unchanged. The unchanged **0.95**
  physical correlation criterion still fails the retained cases, and
  `qualified_surrogate` remains `false` throughout. Restoring local audio is
  not proof of exact acoustic output from the AirPort.

Parent validation passes **1,073 library tests**, strict workspace lint,
the corrected old 12-byte recovery fixture, recovery calibration, semantic
regressions, and the nine-case local matrix. Retransmission retry lifetime,
negative formats, and negative recovery verdicts remain independently
evidence-gated rather than part of this positive full-original result.
