import { Button, Card } from "@visaldb/design";
import { useState } from "react";

/* For the guide: what a transaction remembers of its reads and writes. Run it step by step. */

type Step = {
  /** As in pseudo code. */
  call: string;
  /** What the call gives, once it ran. */
  gives?: string;
  /** What the call adds to the record. */
  adds?: { kind: "READ" | "SET"; what: string };
};

const steps: Step[] = [
  { call: "Begin()" },
  { call: 'a = Get("a")', gives: "30", adds: { kind: "READ", what: '"a"' } },
  { call: 'b = Get("b")', gives: "5", adds: { kind: "READ", what: '"b"' } },
  { call: 'Put("a", a - 10)', adds: { kind: "SET", what: '"a" = 20' } },
  { call: 'Put("b", b + 10)', adds: { kind: "SET", what: '"b" = 15' } },
  { call: "Commit()" },
];

const tints = { READ: "bg-blue-500/25", SET: "bg-amber-500/30" };

/**
 * The steps of one transaction, and beside them its record, which grows as the steps run. The
 * step that ran last has a color. On a narrow page, the record is below the steps.
 */
export function TransactionRecord() {
  /** How many steps ran. */
  const [ran, setRan] = useState(0);
  const record = steps.slice(0, ran).flatMap(({ adds }) => adds ?? []);

  return (
    <Card className="text-sm leading-6">
      {/* Side by side when the main part of the page (a container) has room for it. */}
      <div className="grid divide-line-strong max-@2xl:divide-y @2xl:grid-cols-2 @2xl:divide-x">
        <div>
          <div className="border-b border-line-strong px-3 py-1.5 font-medium">Transaction</div>
          <ol className="m-0 list-none py-1.5 pl-0 font-mono">
            {steps.map(({ call, gives }, i) => (
              <li
                key={call}
                aria-current={i === ran - 1 ? "step" : undefined}
                className={`m-0 flex gap-x-2 px-3 py-0 ${i === ran - 1 ? "bg-emerald-500/25" : ""} ${i >= ran ? "text-text-muted" : ""}`}
              >
                <span>{call}</span>
                {gives && i < ran && <span className="text-text-muted">→ {gives}</span>}
              </li>
            ))}
          </ol>
        </div>
        <div>
          <div className="border-b border-line-strong px-3 py-1.5 font-medium">Record</div>
          {/* As high as the full record, so nothing moves when it grows. */}
          <ul aria-live="polite" className="m-0 min-h-27 list-none py-1.5 pl-0 font-mono">
            {record.map(({ kind, what }) => (
              <li key={kind + what} className="m-0 flex items-center gap-x-2 px-3 py-0">
                <span
                  className={`w-12 rounded-sm border border-line-strong text-center font-sans text-xs leading-5 ${tints[kind]}`}
                >
                  {kind}
                </span>
                <span>{what}</span>
              </li>
            ))}
          </ul>
        </div>
      </div>
      <div className="flex gap-2 border-t border-line-strong bg-sidebar px-3 py-2">
        <Button size="sm" disabled={ran === steps.length} onClick={() => setRan(ran + 1)}>
          Next step
        </Button>
        <Button size="sm" variant="ghost" disabled={ran === 0} onClick={() => setRan(0)}>
          Reset
        </Button>
      </div>
    </Card>
  );
}
