import { Link, NavLink, Route, Routes } from "react-router";
import { ExternalLink, Moon, Sun } from "lucide-react";
import { IconButton, useColorScheme } from "strata-react";
import { REPO } from "./config";
import { CapturesPage } from "./pages/CapturesPage";
import { ChecksPage } from "./pages/ChecksPage";
import { MatrixPage } from "./pages/MatrixPage";
import { OverviewPage } from "./pages/OverviewPage";

const NAV_ITEMS = [
  { to: "/", label: "Overview", end: true },
  { to: "/checks", label: "How it is checked" },
  { to: "/captures", label: "Recordings" },
  { to: "/matrix", label: "Feature matrix" },
];

export function App() {
  const { scheme, setPreference } = useColorScheme();
  const navClass = ({ isActive }: { isActive: boolean }) =>
    `whitespace-nowrap rounded-control px-2.5 py-1.5 type-label transition-state ${
      isActive ? "bg-accent text-accent-foreground" : "text-muted-foreground hover:text-foreground"
    }`;

  return (
    <div className="min-h-screen bg-background text-foreground">
      <header className="sticky top-0 z-20 border-b border-border bg-card">
        <div className="mx-auto flex max-w-5xl flex-wrap items-center justify-between gap-3 px-4 py-2.5">
          <Link to="/" className="type-heading text-foreground">
            airplay2-rs
          </Link>
          <nav className="flex items-center gap-1 overflow-x-auto" aria-label="Main navigation">
            {NAV_ITEMS.map((item) => (
              <NavLink key={item.to} to={item.to} end={item.end} className={navClass}>
                {item.label}
              </NavLink>
            ))}
            <a
              href={REPO}
              target="_blank"
              rel="noreferrer"
              className="ml-1 inline-flex items-center gap-1 whitespace-nowrap rounded-control px-2.5 py-1.5 type-label text-muted-foreground transition-state hover:text-foreground"
            >
              GitHub
              <ExternalLink className="h-3 w-3" aria-hidden="true" />
            </a>
            <IconButton
              size="sm"
              variant="ghost"
              icon={scheme === "dark" ? Sun : Moon}
              label={scheme === "dark" ? "Switch to light mode" : "Switch to dark mode"}
              onPress={() => setPreference(scheme === "dark" ? "light" : "dark")}
            />
          </nav>
        </div>
      </header>
      <main className="mx-auto max-w-5xl px-4 py-8">
        <Routes>
          <Route path="/" element={<OverviewPage />} />
          <Route path="/checks" element={<ChecksPage />} />
          <Route path="/captures" element={<CapturesPage />} />
          <Route path="/matrix" element={<MatrixPage />} />
        </Routes>
      </main>
    </div>
  );
}
