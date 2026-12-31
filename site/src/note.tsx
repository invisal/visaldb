import { Info16Regular } from "@fluentui/react-icons";
import { Card } from "@visaldb/design";
import type { ReactNode } from "react";

/**
 * Something that the reader has to know to read the page, but that is not part of what it
 * tells: how the examples are written. Framed and labelled like a trade-off card.
 */
export function Note({ children }: { children: ReactNode }) {
  return (
    <Card>
      <div className="flex items-center gap-1.5 px-4 pt-3 pb-1 text-xs leading-5 font-semibold tracking-wider text-text-muted uppercase">
        <Info16Regular aria-hidden />
        Note
      </div>
      {/* Prose leaves what is in a card alone, so the paragraphs and links are styled here. */}
      <div className="flex flex-col gap-3 px-4 pt-1 pb-3 [&_a]:underline [&_a]:underline-offset-4">
        {children}
      </div>
    </Card>
  );
}
