import type { ReactNode } from "react";
import { REPO } from "../config";

/** A link to a file in the repository at main, so every claim on the site points at its record. */
export function Source({ path, children }: { path: string; children: ReactNode }) {
  return (
    <a
      href={`${REPO}/blob/main/${path}`}
      target="_blank"
      rel="noreferrer"
      className="text-primary underline underline-offset-2"
    >
      {children}
    </a>
  );
}

export function Card({ title, children }: { title: string; children: ReactNode }) {
  return (
    <section className="space-y-2 rounded-surface border border-border bg-card p-4">
      <h2 className="type-heading text-foreground">{title}</h2>
      <div className="space-y-2 type-body-sm text-muted-foreground">{children}</div>
    </section>
  );
}
