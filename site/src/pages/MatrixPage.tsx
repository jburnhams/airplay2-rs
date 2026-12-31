// One question: "Which features work against which device?" Read from
// tests/feature_matrix/features.yaml at build time (matrix.ts), the file the test itself runs, so
// a cell here is the cell the test enforces. Every outcome is a word, never colour alone.
import type { Cell, Outcome } from "../../matrix";
import { Source } from "./parts";

const WORD: Record<Outcome, string> = {
  pass: "Pass",
  known_failure: "Known failure",
  unsupported: "Unsupported",
  not_tested: "Not tested",
};
const TONE: Record<Outcome, string> = {
  pass: "bg-success-subtle text-success",
  known_failure: "bg-danger-subtle text-danger",
  unsupported: "text-muted-foreground",
  not_tested: "bg-warning-subtle text-warning",
};
const MEANING: [Outcome, string][] = [
  ["pass", "is run and must work"],
  ["known_failure", "is run and must fail; a pass fails the test until the file is updated"],
  ["unsupported", "neither side offers it"],
  ["not_tested", "nothing here can tell"],
];

const KIND: Record<string, string> = {
  raop: "AirPlay 1 surrogate",
  ap2: "AirPlay 2 surrogate",
  live: "Real hardware",
};

function name(id: string) {
  return id.replaceAll("_", " ");
}

function Outcome({ cell }: { cell: Cell }) {
  return (
    <span className={`inline-block rounded-control px-1.5 py-0.5 type-caption ${TONE[cell.outcome]}`} title={cell.reason}>
      {WORD[cell.outcome]}
    </span>
  );
}

export function MatrixPage() {
  const { features, devices } = __MATRIX__;
  const notes = devices.flatMap((d) =>
    features.filter((f) => d.cases[f.id].reason).map((f) => ({ device: d.id, feature: f.label, cell: d.cases[f.id] })),
  );
  return (
    <div className="space-y-6">
      <header className="max-w-3xl space-y-2">
        <h1 className="type-title text-foreground">Feature matrix</h1>
        <p className="type-body text-muted-foreground">
          Every feature of the sender against every device it can be run on. Each device must list every
          feature, so a gap is always written down. Surrogates run in CI; real hardware runs only where the
          device is, and there the audio has to be recorded or listened to.
        </p>
        <p className="type-caption text-muted-foreground">
          Built from <Source path="tests/feature_matrix/features.yaml">tests/feature_matrix/features.yaml</Source>,
          the file the test reads.
        </p>
      </header>

      <div className="overflow-x-auto rounded-surface border border-border bg-card">
        <table className="w-full text-left type-body-sm">
          <thead className="border-b border-border align-bottom type-label text-muted-foreground">
            <tr>
              <th className="px-3 py-2">Feature</th>
              {devices.map((d) => (
                <th key={d.id} className="px-3 py-2">
                  <span className="block text-foreground">{name(d.id)}</span>
                  <span className="type-caption">{KIND[d.kind] ?? d.kind}</span>
                </th>
              ))}
            </tr>
          </thead>
          <tbody>
            {features.map((f) => (
              <tr key={f.id} className="border-b border-border last:border-0">
                <th scope="row" className="px-3 py-2 font-normal text-foreground">
                  {f.label}
                </th>
                {devices.map((d) => (
                  <td key={d.id} className="px-3 py-2">
                    <Outcome cell={d.cases[f.id]} />
                  </td>
                ))}
              </tr>
            ))}
          </tbody>
        </table>
      </div>

      <dl className="grid gap-x-4 gap-y-1 type-caption text-muted-foreground sm:grid-cols-[auto_1fr]">
        {MEANING.map(([outcome, meaning]) => (
          <div key={outcome} className="contents">
            <dt>
              <Outcome cell={{ outcome }} />
            </dt>
            <dd>{meaning}</dd>
          </div>
        ))}
      </dl>

      <section className="space-y-2">
        <h2 className="type-heading text-foreground">Why a cell is not a pass</h2>
        <ul className="space-y-1 type-body-sm text-muted-foreground">
          {notes.map((n) => (
            <li key={`${n.device}-${n.feature}`}>
              <span className="text-foreground">{name(n.device)}</span>, {n.feature}: {WORD[n.cell.outcome].toLowerCase()},{" "}
              {n.cell.reason}
            </li>
          ))}
        </ul>
      </section>
    </div>
  );
}
