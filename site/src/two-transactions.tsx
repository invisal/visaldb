import { Card } from "@visaldb/design";

/* For the guide: what two transactions do, one step after the other. */

type Step = {
  by: "A" | "B";
  /** As in pseudo code, such as `Get("balance")`. */
  call: string;
  /** What the call gives, if the step is there to show it. */
  gives?: string;
  /** The call fails, and `gives` is the error: in red, after a cross. */
  fails?: boolean;
};

/** The colors of the two roots in the drawing of two transactions. */
const tints = { A: "bg-amber-500/30", B: "bg-purple-500/25" };

/** The name of a transaction, in its color. */
function Name({ by, short }: { by: Step["by"]; short?: boolean }) {
  return (
    <span
      aria-hidden
      className={`rounded-sm border border-line-strong px-1.5 font-sans text-xs leading-5 ${tints[by]}`}
    >
      {short ? by : `Transaction ${by}`}
    </span>
  );
}

/**
 * The steps of two transactions, from the first at the top to the last at the bottom. On a wide
 * page, each transaction has a column with its name at the top, and a line is between the two.
 * Each step has a row of its own, so the order can still be seen. On a narrow page, such as a
 * phone, there is one column, and each step begins with the letter of its transaction.
 */
export function TwoTransactions({ steps }: { steps: Step[] }) {
  return (
    // Wide is when the main part of the page (a container) has room for two columns.
    <Card className="relative font-mono text-sm leading-6">
      <span
        aria-hidden
        className="absolute inset-y-0 left-1/2 hidden border-l border-line-strong @2xl:block"
      />
      <div aria-hidden className="hidden grid-cols-2 border-b border-line-strong @2xl:grid">
        {(["A", "B"] as const).map((by) => (
          <div key={by} className="px-3 py-1.5">
            <Name by={by} />
          </div>
        ))}
      </div>
      {/* No line between the steps: they read as one run from top to bottom. */}
      <ol className="m-0 list-none py-1.5 pl-0">
        {steps.map(({ by, call, gives, fails }, i) => (
          <li key={i} className="m-0 p-0 @2xl:grid @2xl:grid-cols-2">
            <div
              className={`flex flex-wrap items-center gap-x-2 px-3 ${by === "B" ? "@2xl:col-start-2" : ""}`}
            >
              <span className="sr-only">Transaction {by}:</span>
              <span className="flex @2xl:hidden">
                <Name by={by} short />
              </span>
              <span>{call}</span>
              {gives && (
                <span className={fails ? "text-danger-text" : "text-text-muted"}>
                  → {fails && <span aria-hidden>❌ </span>}
                  {gives}
                </span>
              )}
            </div>
          </li>
        ))}
      </ol>
    </Card>
  );
}
