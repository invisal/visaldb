import type { ReactNode } from "react";

const dots = { active: "bg-accent", idle: "bg-text/30", warning: "bg-amber-500" };

/** A state in a word, with a dot in its color before it. */
export function Status({ kind, children }: { kind: keyof typeof dots; children: ReactNode }) {
  return (
    <span className="inline-flex items-center gap-2">
      <span aria-hidden="true" className={`size-2 shrink-0 rounded-full ${dots[kind]}`} />
      {children}
    </span>
  );
}
