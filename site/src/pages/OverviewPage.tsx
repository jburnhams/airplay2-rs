// One question: "What is this, and does it actually work?" The answer is narrow on purpose:
// the README's status tables are the record, and this page says no more than they do.
import { Link } from "react-router";
import { Card, Source } from "./parts";

const STATUS = [
  {
    path: "AirPlay 2 sender to AirPort Express gen 2",
    evidence: "Physical hardware",
    detail: "Audible PCM and ALAC, 44.1 kHz 16-bit stereo, volume and mute, measured on the analog output.",
  },
  {
    path: "AirPlay 1 (RAOP) sender to AirPort Express gen 1",
    evidence: "Physical hardware",
    detail: "Audible PCM and RSA-encrypted ALAC, measured on line-in. No broader hardware claim.",
  },
  {
    path: "Other AirPlay 2 devices, codecs and transports",
    evidence: "Differential and loopback",
    detail: "Buffered TCP, AAC, 24-bit and 48 kHz paths have emulator coverage only.",
  },
  {
    path: "Receiver",
    evidence: "Loopback, partial reference",
    detail: "Not yet qualified against an Apple sender.",
  },
];

export function OverviewPage() {
  return (
    <div className="space-y-8">
      <header className="max-w-3xl space-y-3">
        <h1 className="type-title text-foreground">AirPlay audio in Rust, and how to know it works</h1>
        <p className="type-body text-foreground">
          airplay2-rs sends and receives AirPlay 1 (RAOP) and AirPlay 2 audio. AirPlay has no published
          specification, and none of this code was written by hand: coding agents wrote it, with one person
          directing them.
        </p>
        <p className="type-body text-muted-foreground">
          For most of 2026 the handshakes succeeded, the tests passed, and no real device made a sound. What
          changed that was giving the agents ways to check their work against something other than themselves:
          C implementations that work with real devices, independent senders and receivers, and a physical
          AirPort Express whose output is recorded and measured.
        </p>
        <p>
          <Link to="/checks" className="type-label text-primary underline underline-offset-2">
            How it is checked
          </Link>
        </p>
      </header>

      <section className="space-y-3">
        <h2 className="type-heading text-foreground">What is proven today</h2>
        <div className="overflow-x-auto rounded-surface border border-border bg-card">
          <table className="w-full text-left type-body-sm">
            <thead className="border-b border-border type-label text-muted-foreground">
              <tr>
                <th className="px-3 py-2">Path</th>
                <th className="px-3 py-2">Evidence</th>
                <th className="px-3 py-2">Envelope</th>
              </tr>
            </thead>
            <tbody>
              {STATUS.map((row) => (
                <tr key={row.path} className="border-b border-border last:border-0">
                  <td className="px-3 py-2 text-foreground">{row.path}</td>
                  <td className="px-3 py-2 whitespace-nowrap text-foreground">{row.evidence}</td>
                  <td className="px-3 py-2 text-muted-foreground">{row.detail}</td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
        <p className="type-caption text-muted-foreground">
          From the <Source path="README.md">README</Source> and the{" "}
          <Source path="docs/devices/README.md">device evidence ledger</Source>. A successful handshake or a
          passing loopback test is not a device-support claim.
        </p>
      </section>

      <div className="grid gap-4 md:grid-cols-3">
        <Card title="Loopback proves agreement">
          <p>Two halves written by the same author share the same mistakes. Passing tests showed only that the code agreed with itself.</p>
        </Card>
        <Card title="A reference finds bugs in seconds">
          <p>Differential fuzzing against C implementations found a difference in every target on its first run.</p>
        </Card>
        <Card title="Measure the real device">
          <p>A line-in recording and a frequency check let an agent work on real hardware without a person listening.</p>
        </Card>
      </div>
    </div>
  );
}
