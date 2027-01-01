import { Card } from "@visaldb/design";

/* For the guide: what two transactions do, one step after the other. */

type Step = {
  by: "A" | "B";
  /** As in pseudo code, such as `Get("balance")`. */
  call: string;
  /** What the call gives, if the step is there to show it. */
  gives?: string;
};

/** The colors of the two roots in the drawing of two transactions. */
const tints = { A: "bg-amber-500/30", B: "bg-purple-500/25" };

/**
 * The steps of two transactions, from the first at the top to the last at the bottom. Each step
 * begins with the name of its transaction, in its color: "Transaction A" on a wide page, and
 * only the letter on a narrow one, such as a phone. One column on both.
 */
export function TwoTransactions({ steps }: { steps: Step[] }) {
  return (
    <Card className="font-mono text-sm leading-6">
      {/* No line between the steps: they read as one run from top to bottom. */}
      <ol className="m-0 list-none px-3 py-1.5">
        {steps.map(({ by, call, gives }, i) => (
          <li
            key={i}
            // On a wide page, the steps of B are set in, so the two transactions are apart.
            className={`m-0 flex flex-wrap items-center gap-x-2 p-0 ${by === "B" ? "@2xl:pl-32" : ""}`}
          >
            <span className="sr-only">Transaction {by}:</span>
            <span
              aria-hidden
              className={`rounded-sm border border-line-strong px-1.5 font-sans text-xs leading-5 ${tints[by]}`}
            >
              {/* The whole word when the main part of the page (a container) has room for it. */}
              <span className="hidden @2xl:inline">Transaction </span>
              {by}
            </span>
            <span>{call}</span>
            {gives && <span className="text-text-muted">→ {gives}</span>}
          </li>
        ))}
      </ol>
    </Card>
  );
}
