// The one question: what did the device actually play? Two short cuts of the line-in recording,
// and the spectrum measured from each, so a reader can hear and see the claim instead of taking it
// on trust. Every number is read from src/content/captures.json, which scripts/make_captures.py
// writes from the recording; nothing here is typed in by hand.
import { LineChart, MediaPlayer } from "strata-react";
import data from "../content/captures.json";
import { Card, Source } from "./parts";

type Channel = { peak_hz: number; db_440: number; db_880: number; spectrum_db: number[] };

const TICKS = [50, 100, 200, 440, 880, 2000, 4000, 8000].map(Math.log10);
const hz = (logX: number) => `${Math.round(10 ** logX)} Hz`;
const db = (y: number) => `${y.toFixed(0)} dB`;

function Spectrum({ label, channel }: { label: string; channel: Channel }) {
  // The tones are narrower than the gap between two of the 240 log-spaced frequencies, so the sweep
  // steps over them. The levels measured at exactly 440 Hz and 880 Hz are in the file too: add them,
  // or the chart would show only the noise floor.
  const series = [
    ...data.frequencies_hz.map((f, i) => ({ x: Math.log10(f), y: channel.spectrum_db[i] })),
    { x: Math.log10(440), y: channel.db_440 },
    { x: Math.log10(880), y: channel.db_880 },
  ].sort((a, b) => a.x - b.x);
  return (
    <LineChart
      label={label}
      series={series}
      seriesLabel="Level relative to the strongest frequency"
      xLabel="Frequency"
      formatX={hz}
      formatY={db}
      xTicks={TICKS}
      yMin={-120}
      yMax={0}
      end="none"
      height={180}
    />
  );
}

export function CapturesPage() {
  return (
    <div className="space-y-6">
      <header className="space-y-2">
        <h1 className="type-title text-foreground">What the device played</h1>
        <p className="max-w-3xl type-body text-muted-foreground">
          The test sends a 440 Hz tone on the left channel and an 880 Hz tone on the right to an AirPort Express gen 1,
          and records the device's line output. These are five seconds of each recording, and the spectrum measured
          from those five seconds. A swapped channel, a wrong sample rate or a corrupted stream would show here.
        </p>
        <p className="max-w-3xl type-body-sm text-muted-foreground">
          The tones are quiet and plain. This shows the right tone on the right channel; it is not a claim of
          bit-exact audio. The <Source path="tools/verify_raop_audio.py">verifier</Source> marks both recordings as
          not qualified for full fidelity.
        </p>
      </header>

      {data.captures.map((c) => (
        <Card key={c.id} title={`${c.codec.toUpperCase()} to ${c.device}`}>
          <p>
            Recorded {c.recorded}. Left peaks at {c.left.peak_hz} Hz with the 880 Hz tone at {c.left.db_880} dB; right
            peaks at {c.right.peak_hz} Hz with the 440 Hz tone at {c.right.db_440} dB. Over the whole recording the
            verifier found the tones in {c.verifier.positive_windows} of {c.verifier.total_windows} windows of{" "}
            {c.verifier.window_ms} ms, {c.verifier.longest_contiguous_windows} of them in a row.
          </p>
          <MediaPlayer
            label={`${c.codec.toUpperCase()} line-in recording, ${c.seconds} seconds`}
            kind="audio"
            src={`${import.meta.env.BASE_URL}${c.file}`}
            controls="native"
          />
          <div className="grid gap-4 md:grid-cols-2">
            <Spectrum label={`${c.codec.toUpperCase()}, left channel: level by frequency`} channel={c.left} />
            <Spectrum label={`${c.codec.toUpperCase()}, right channel: level by frequency`} channel={c.right} />
          </div>
        </Card>
      ))}

      <Card title="How the numbers were made">
        <p>{data.method}</p>
        <p>
          A five-second tone is narrower than the gap between two of those frequencies, so each chart also has the
          level measured at exactly 440 Hz and at exactly 880 Hz.
        </p>
        <p>
          The script is <Source path="site/scripts/make_captures.py">site/scripts/make_captures.py</Source>; the window
          test is <Source path="tools/verify_raop_audio.py">tools/verify_raop_audio.py</Source>.
        </p>
      </Card>
    </div>
  );
}
