// The feature matrix is read from tests/feature_matrix/features.yaml when the site is built, so
// the page cannot drift from the file the tests run. Used by vite.config.ts and vitest.config.ts.
import fs from "node:fs";
import path from "node:path";
import { parse } from "yaml";

export type Outcome = "pass" | "known_failure" | "unsupported" | "not_tested";
export interface Cell {
  outcome: Outcome;
  reason?: string;
}
export interface Device {
  id: string;
  kind: string;
  cases: Record<string, Cell>;
}
export interface Matrix {
  features: { id: string; label: string }[];
  devices: Device[];
}

const FILE = path.resolve(import.meta.dirname, "../tests/feature_matrix/features.yaml");

function cell(raw: unknown, where: string): Cell {
  if (raw === "pass") return { outcome: "pass" };
  if (raw && typeof raw === "object") {
    const [[outcome, reason]] = Object.entries(raw as Record<string, string>);
    if (outcome === "known_failure" || outcome === "unsupported" || outcome === "not_tested") {
      return { outcome, reason: String(reason) };
    }
  }
  throw new Error(`features.yaml: cannot read ${where}`);
}

interface Doc {
  features: Record<string, string>;
  devices: Record<string, { kind: string; cases: Record<string, unknown> }>;
}

/** The matrix from the parsed file. Throws on a device that leaves a feature out or a cell it cannot read. */
export function toMatrix(doc: Doc): Matrix {
  const features = Object.entries(doc.features).map(([id, label]) => ({ id, label }));
  const devices = Object.entries(doc.devices).map(([id, d]) => ({
    id,
    kind: d.kind,
    cases: Object.fromEntries(features.map((f) => [f.id, cell(d.cases[f.id], `${id}.${f.id}`)])),
  }));
  return { features, devices };
}

export function loadMatrix(): Matrix {
  return toMatrix(parse(fs.readFileSync(FILE, "utf-8")) as Doc);
}
