# How this library is checked

AirPlay has no published specification, and none of this code was written by hand: coding agents
wrote it, with one person directing them as a team lead would. That is a bad pair: an agent can write a sender and a receiver that agree with each other perfectly
and are both wrong. For most of 2026 that is what this repository was. Handshakes succeeded, the
tests passed, and no sound came out of any real device.

What changed it was giving the agent ways to check its work against something other than itself.
This page lists them, from the cheapest to the most real. The [README](../README.md) labels every
support claim with which of these it rests on.

## 1. Differential fuzzing against C implementations

Shairport Sync, OwnTone's `pair_ap`, libplist, nqptp and Apple's ALAC decoder are C code that works
with real devices. Each [fuzz target](../fuzz/README.md) feeds the same input to our Rust and to
one of them, and fails if they disagree. CI runs each target for 2 minutes on a pull request that
touches the code under test, and for 30 minutes weekly.

The first runs found a difference in every target within seconds:

- AirPlay 1 audio was encrypted with the wrong cipher (AES-CTR where every real receiver uses
  AES-CBC). Our own receiver already decrypted with CBC, so the two halves of this repository
  disagreed and no test had noticed. A real device would have played noise.
- Binary plists sign-extended short integers, so 44100 decoded as -21436. Our encoder never wrote
  short integers, so round-trip tests passed.
- TLV8 joined any repeated type, where HomeKit joins only consecutive full fragments.

The fuzzing also found a bug that is not ours: the ALAC decoder Shairport Sync uses by default
breaks on packets that need 17-bit intermediate values.

## 2. A separate implementation as the other end

The integration tests run our sender against a bundled Python receiver, and our receiver has
decoded audio from `node_airtunes2`, an independent sender (265,760 stereo frames, the right tone
in each channel, no concealed packets). Either is weaker than hardware and stronger than loopback.

## 3. Real devices, measured and not listened to

The test tone is 440 Hz in the left channel and 880 Hz in the right. A physical AirPort Express
plays it, its analog output goes into the test machine's line-in, and
[`tools/verify_raop_audio.py`](../tools/verify_raop_audio.py) measures the recording: the right
frequency in each channel, the expected length, no gaps. "It works" is a number the agent can read,
not something a person has to hear.

That loop is what produced the first real audio, on an AirPort Express gen 2 in December 2026, and
then on a gen 1. A twelve-case matrix on the gen 1 gave ten passes and two informative failures
(with too little start-up latency the device did not produce the tones).

## 4. Device surrogates

Hardware is slow, and CI has none. So each device's observed behaviour is turned into a
[surrogate](device-surrogates.md): a receiver profile that answers as that model and firmware
does, for a declared set of scenarios. A comparator sends the same probes, and seeded random
command sequences, to the physical device and to the surrogate and reports any difference on the
wire. Sanitized captures are kept in `tests/captures/` and replayed in tests.

## 5. A ledger of what is and is not proven

The [device evidence ledger](devices/README.md) and the
[feature matrix](../tests/feature_matrix/features.yaml) say, per device and per feature, which kind
of evidence exists. Every device must list every feature as `pass`, `known_failure`, `unsupported`
or `not_tested`, each with a reason, so a gap is written down and a `known_failure` that starts
passing fails the test until the file is updated.

This exists because of a mistake. Early notes and commit messages said devices worked when only a
handshake had succeeded. An agent reads its own old notes as fact, so the wrong claim was carried
forward. The labels (physical hardware, independent interoperability, differential, loopback,
unverified) are there so that neither a person nor an agent can mistake one for another.

## What this taught

- **Loopback proves agreement, not correctness.** Two halves written by the same author share the
  same mistakes.
- **An independent reference finds bugs in seconds** that months of self-written tests did not.
- **Put the physical world in the loop as a measurement.** A line-in recording and a frequency
  check let an agent iterate on real hardware without a person listening.
- **Write down what kind of evidence a claim rests on**, or successful exits turn into support
  claims.
