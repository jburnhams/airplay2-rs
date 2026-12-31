import { describe, expect, it } from "vitest";
import { render, screen, within } from "@testing-library/react";
import { MemoryRouter } from "react-router";
import { ThemeProvider } from "strata-react";
import { App } from "../src/App";
import { loadMatrix, toMatrix } from "../matrix";
import captures from "../src/content/captures.json";

function renderAt(route: string) {
  return render(
    <ThemeProvider>
      <MemoryRouter initialEntries={[route]}>
        <App />
      </MemoryRouter>
    </ThemeProvider>,
  );
}

describe("airplay2-rs site", () => {
  it("opens on the overview with the narrow hardware claim", () => {
    renderAt("/");
    expect(screen.getByRole("heading", { level: 1, name: /AirPlay audio in Rust/ })).toBeInTheDocument();
    expect(screen.getByText("AirPlay 2 sender to AirPort Express gen 2")).toBeInTheDocument();
    expect(screen.getAllByText("Physical hardware")).toHaveLength(2);
  });

  it("plays each recording and reports the tone measured on each channel", () => {
    const { container } = renderAt("/captures");
    expect(screen.getByRole("heading", { level: 1, name: "What the device played" })).toBeInTheDocument();
    const sources = [...container.querySelectorAll("audio")].map((a) => a.getAttribute("src"));
    expect(sources).toEqual(captures.captures.map((c) => expect.stringContaining(c.file)));
    for (const c of captures.captures) {
      // The left channel carries 440 Hz and the right 880 Hz, each within 1 Hz, and the other tone at least 60 dB down.
      expect(Math.abs(c.left.peak_hz - 440)).toBeLessThan(1);
      expect(Math.abs(c.right.peak_hz - 880)).toBeLessThan(1);
      expect(c.left.db_880).toBeLessThan(-60);
      expect(c.right.db_440).toBeLessThan(-60);
      expect(c.left.spectrum_db).toHaveLength(captures.frequencies_hz.length);
      expect(screen.getByText(new RegExp(`Left peaks at ${c.left.peak_hz} Hz`))).toBeInTheDocument();
    }
  });

  it("lists the five kinds of check", () => {
    renderAt("/checks");
    expect(screen.getByRole("heading", { level: 1, name: "How it is checked" })).toBeInTheDocument();
    expect(screen.getAllByRole("heading", { level: 2 })).toHaveLength(5);
  });

  it("draws every feature and device of features.yaml", () => {
    const matrix = loadMatrix();
    renderAt("/matrix");
    const table = screen.getByRole("table");
    // one header row, then a row per feature
    expect(within(table).getAllByRole("row")).toHaveLength(matrix.features.length + 1);
    expect(within(table).getAllByRole("columnheader")).toHaveLength(matrix.devices.length + 1);
    expect(within(table).getByRole("rowheader", { name: "Lost audio packets are asked for again and restored" })).toBeInTheDocument();
    const passes = matrix.devices.flatMap((d) => Object.values(d.cases)).filter((c) => c.outcome === "pass").length;
    expect(within(table).getAllByText("Pass")).toHaveLength(passes);
  });

  it("refuses a device that leaves a feature out, and a cell it cannot read", () => {
    const features = { connect: "Connect", volume: "Volume" };
    const device = (cases: Record<string, unknown>) => ({ features, devices: { d: { kind: "raop", cases } } });
    expect(toMatrix(device({ connect: "pass", volume: { not_tested: "no way to tell" } })).devices[0].cases.volume).toEqual({
      outcome: "not_tested",
      reason: "no way to tell",
    });
    expect(() => toMatrix(device({ connect: "pass" }))).toThrow("cannot read d.volume");
    expect(() => toMatrix(device({ connect: "pass", volume: "maybe" }))).toThrow("cannot read d.volume");
    expect(() => toMatrix(device({ connect: "pass", volume: { broken: "why" } }))).toThrow("cannot read d.volume");
  });
});
