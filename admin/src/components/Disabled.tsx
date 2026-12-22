import { Tooltip } from "@cloudflare/kumo/components/tooltip";
import type { ReactNode } from "react";

/**
 * Says why the control in it is disabled, on hover or focus. A disabled button gets no pointer
 * events, so the tooltip is on a span around it.
 */
export function Disabled({ reason, children }: { reason: string | null; children: ReactNode }) {
  if (reason === null) {
    return children;
  }
  return (
    <Tooltip
      content={reason}
      render={
        // biome-ignore lint/a11y/noNoninteractiveTabindex: so that the reason can be read with a keyboard too
        <span tabIndex={0} className="inline-flex w-fit">
          {children}
        </span>
      }
    />
  );
}
