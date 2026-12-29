import type { ReactNode } from "react";

/* For the guide: who calls whom when a row goes from the source to the sink. */

/** The parts of the example plan, in the order that a row goes through them. */
const parts = [
  { name: "users", kind: "Source" },
  { name: "Filter", kind: "Operator" },
  { name: "Limit", kind: "Operator" },
  { name: "Result", kind: "Sink" },
];

const models = {
  /** The sink runs the loop, and each part calls the one before it. */
  pull: {
    driver: "Sink",
    call: { text: "Next()", to: "left" },
    answer: { text: "a row", to: "right" },
    label:
      "The sink calls Next() of the limit, which calls Next() of the filter, which calls Next() of the source. A row comes back from each call",
  },
  /** The source runs the loop, and each part calls the one after it. */
  push: {
    driver: "Source",
    call: { text: "Add(row)", to: "right" },
    answer: { text: "enough?", to: "left" },
    label:
      "The source calls Add(row) of the filter, which calls Add(row) of the limit, which calls Add(row) of the sink. Each call is answered with whether it is enough",
  },
} as const;

/** A line with a word over it, and its head at the end that it goes to. */
export function Arrow({
  text,
  to,
  dashed,
  words,
}: {
  text: string;
  to: "left" | "right";
  dashed?: boolean;
  /** The text is words, and not a call. */
  words?: boolean;
}) {
  return (
    <div className="flex flex-col items-center">
      {/* Filled, to cover the dots. */}
      <span
        className={`bg-content px-1 leading-5 ${dashed || words ? "text-text-muted" : "font-mono"}`}
      >
        {text}
      </span>
      <svg
        aria-hidden
        viewBox="0 0 96 8"
        className={`h-2 w-24 fill-none stroke-text-muted ${to === "left" ? "-scale-x-100" : ""}`}
      >
        <path d="M4 4H91" strokeDasharray={dashed ? "4 4" : undefined} />
        <path d="M87 0.5L91.5 4L87 7.5" />
      </svg>
    </div>
  );
}

/** A source, an operator or a sink. */
export function Box({ name, kind, marked }: { name: string; kind: string; marked?: boolean }) {
  return (
    // The surface of a Button, as in the other drawings.
    <div className="overflow-hidden rounded-sm border border-line-strong bg-control shadow-raised-soft">
      <div
        className={`flex h-14 w-22 flex-col items-center justify-center leading-5 ${marked ? "bg-amber-500/30" : ""}`}
      >
        {name}
        <span className="text-sm text-text-muted">{kind}</span>
      </div>
    </div>
  );
}

/** Framed like the other drawings. What is too wide scrolls sideways, like the tree. */
export function Frame({ label, children }: { label: string; children: ReactNode }) {
  return (
    <div
      role="img"
      aria-label={label}
      className="overflow-x-auto rounded-lg border border-line-strong bg-content p-5 shadow-xs"
      style={{
        backgroundImage: "radial-gradient(circle, var(--line-strong) 1px, transparent 1.5px)",
        backgroundSize: "20px 20px",
        backgroundPosition: "center",
      }}
    >
      {children}
    </div>
  );
}

/**
 * The parts of the example plan from left to right, as a row goes through them. Between two
 * parts is the call, and under it the answer, dashed. The part that runs the loop has a color.
 * The drawing keeps its size and is centered.
 */
export function StepCalls({ model }: { model: keyof typeof models }) {
  const { driver, call, answer, label } = models[model];
  return (
    <Frame label={label}>
      <div className="mx-auto flex w-max items-center">
        {parts.map(({ name, kind }, i) => (
          <div key={name} className="flex items-center">
            {i > 0 && (
              <div className="flex flex-col gap-1 px-2">
                <Arrow {...call} />
                <Arrow {...answer} dashed />
              </div>
            )}
            <Box name={name} kind={kind} marked={kind === driver} />
          </div>
        ))}
      </div>
    </Frame>
  );
}
