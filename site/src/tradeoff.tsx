import { Brain16Regular } from "@fluentui/react-icons";
import { Card } from "@visaldb/design";
import type { ReactNode } from "react";

type Effect = {
  /** What the decision changes: an operation, or the size. */
  on: string;
  /** By how much, as it was measured. */
  change: string;
  kind: "better" | "same" | "worse";
  /** Why, in a few words. */
  note?: string;
};

/** Only the change has a color. The theme has a red for text, and no green. */
const colors = {
  better: "text-emerald-700 dark:text-emerald-400",
  same: "text-text-muted",
  worse: "text-danger-text",
};

/**
 * What one decision changes, a line for each thing: what gets better first, and what gets worse
 * last. A figure says more than "faster", so each line has what was measured, and then why. The
 * text is as large as that of the page around it. Only the label is small.
 *
 * The reason is a third column only when the main part of the page (a container) has room for
 * it. On a narrow page, such as a phone, it goes under its line.
 *
 * A decision that was not measured, or that takes a few sentences to tell, is written as free
 * text in the card: the paragraphs between the tags. A card can have text, lines, or both.
 */
export function Tradeoff({ effects = [], children }: { effects?: Effect[]; children?: ReactNode }) {
  return (
    <Card>
      {/* Only a label: no band and no line under it. Written in capitals by the style. */}
      <div className="flex items-center gap-1.5 px-4 pt-3 pb-1 text-xs leading-5 font-semibold tracking-wider text-text-muted uppercase">
        <Brain16Regular aria-hidden />
        Trade-off
      </div>
      {/* Prose leaves what is in a card alone, so the paragraphs and links are styled here. */}
      {children && (
        <div className="flex flex-col gap-3 px-4 pt-1 pb-3 [&_a]:underline [&_a]:underline-offset-4">
          {children}
        </div>
      )}
      {/* One grid for all lines, so that the columns of every line are the same. */}
      <div
        className={`grid grid-cols-[auto_1fr] @2xl:grid-cols-[auto_auto_1fr] ${children && effects.length > 0 ? "border-t border-line" : ""}`}
      >
        {effects.map(({ on, change, kind, note }, i) => {
          // A line under each but the last. It is under the reason, and with three columns
          // under the other two as well.
          const last = i === effects.length - 1;
          const wide = last ? "" : "@2xl:border-b";
          return [
            <div key={`${on}-on`} className={`border-line pt-2 pr-3 pl-4 @2xl:pb-2 ${wide}`}>
              {on}
            </div>,
            <div
              key={`${on}-change`}
              className={`border-line pt-2 pr-4 pl-3 @2xl:pr-3 @2xl:pb-2 ${wide} ${colors[kind]}`}
            >
              {change}
            </div>,
            <div
              key={`${on}-note`}
              className={`col-span-2 border-line px-4 pb-2 text-text-muted @2xl:col-span-1 @2xl:pt-2 @2xl:pl-3 ${last ? "" : "border-b"}`}
            >
              {note}
            </div>,
          ];
        })}
      </div>
    </Card>
  );
}
