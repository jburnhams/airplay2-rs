// One question: "Why should I believe it works?" The five kinds of check, cheapest first, each
// with what it found. Facts are from fuzz/README.md and docs/devices/; the long version is
// docs/how-it-is-checked.md.
import { Card, Source } from "./parts";

const TARGETS = [
  ["Binary plist decoding", "libplist 2.3.0"],
  ["TLV8 pairing messages", "pair_ap (OwnTone, Shairport Sync)"],
  ["AirPlay 1 audio encryption", "Shairport Sync's packet decryption"],
  ["ALAC encoding", "Apple's ALAC decoder and Hammerton's"],
  ["AirPlay 2 encrypted audio", "Shairport Sync's ChaCha20-Poly1305 RTP decryption"],
  ["HAP-encrypted RTSP framing", "pair_ap's block framing"],
  ["PTP timing messages", "nqptp's wire structs"],
];

export function ChecksPage() {
  return (
    <div className="space-y-8">
      <header className="max-w-3xl space-y-2">
        <h1 className="type-title text-foreground">How it is checked</h1>
        <p className="type-body text-muted-foreground">
          Five kinds of check, from the cheapest to the most real. Every support claim is labelled with the
          kind it rests on. The full write-up is{" "}
          <Source path="docs/how-it-is-checked.md">docs/how-it-is-checked.md</Source>.
        </p>
      </header>

      <Card title="1. Differential fuzzing against C implementations">
        <p>
          Each target feeds the same input to the Rust and to C code that works with real devices, and fails
          if they disagree. CI runs each for 2 minutes on a pull request that touches the code under test and
          for 30 minutes weekly.
        </p>
        <table className="w-full text-left">
          <thead className="type-label text-muted-foreground">
            <tr>
              <th className="py-1 pr-3">Ours</th>
              <th className="py-1">Reference</th>
            </tr>
          </thead>
          <tbody>
            {TARGETS.map(([ours, ref]) => (
              <tr key={ours} className="border-t border-border">
                <td className="py-1 pr-3 text-foreground">{ours}</td>
                <td className="py-1">{ref}</td>
              </tr>
            ))}
          </tbody>
        </table>
        <p className="text-foreground">The first runs found a difference in every target within seconds:</p>
        <ul className="list-disc space-y-1 pl-5">
          <li>
            AirPlay 1 audio was encrypted with AES-CTR, where every real receiver uses AES-CBC. Our own
            receiver already used CBC, so the two halves of the repository disagreed. A real device would
            have played noise.
          </li>
          <li>
            Short plist integers were sign-extended, so 44100 decoded as -21436. Our encoder never wrote short
            integers, so round-trip tests passed.
          </li>
          <li>TLV8 joined any repeated type, where HomeKit joins only consecutive full fragments.</li>
          <li>
            Not ours: the ALAC decoder Shairport Sync uses by default breaks on packets that need 17-bit
            intermediate values.
          </li>
        </ul>
        <p>
          <Source path="fuzz/README.md">fuzz/README.md</Source>
        </p>
      </Card>

      <Card title="2. A separate implementation as the other end">
        <p>
          The integration tests run the sender against a bundled Python receiver. In the other direction,
          the Rust RAOP receiver has decoded audio from node_airtunes2, an independent sender: 265,760 stereo frames with the right tone in each
          channel and no concealed packets. Weaker than hardware, stronger than loopback.
        </p>
      </Card>

      <Card title="3. Real devices, measured and not listened to">
        <p>
          The test tone is 440 Hz in the left channel and 880 Hz in the right. A physical AirPort Express plays
          it, its analog output goes into the test machine's line-in, and a script measures the recording: the
          right frequency in each channel, the expected length, no gaps.
        </p>
        <p>
          That loop produced the first real audio, on an AirPort Express gen 2 in December 2026, and then on a
          gen 1. A twelve-case matrix on the gen 1 gave ten passes; with too little start-up latency the
          device did not produce the tones.
        </p>
        <p>
          <Source path="tools/verify_raop_audio.py">tools/verify_raop_audio.py</Source>,{" "}
          <Source path="docs/devices/airport-express-gen1.md">the gen 1 record</Source>
        </p>
      </Card>

      <Card title="4. Device surrogates">
        <p>
          CI has no hardware, so each device's observed behaviour becomes a surrogate: a receiver profile that
          answers as that model and firmware does, for a declared set of scenarios. A comparator sends the
          same probes and seeded random command sequences to the physical device and to the surrogate, and
          reports any difference on the wire.
        </p>
        <p>
          <Source path="docs/device-surrogates.md">docs/device-surrogates.md</Source>
        </p>
      </Card>

      <Card title="5. A ledger of what is and is not proven">
        <p>
          Early notes said devices worked when only a handshake had succeeded, and an agent reads its own old
          notes as fact. So every claim now carries a label: physical hardware, independent interoperability,
          differential, loopback or unverified.
        </p>
        <p>
          <Source path="docs/devices/README.md">The device evidence ledger</Source>
        </p>
      </Card>
    </div>
  );
}
