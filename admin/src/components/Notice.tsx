import { ErrorCircle16Filled, Warning16Filled } from "@fluentui/react-icons";
import type { ReactNode } from "react";

/** What went wrong, or what to know before going on, in the page itself. For the answer to a
 * click, use `toast` of the design system. */
export function Notice({
  kind = "error",
  title,
  children,
}: {
  kind?: "error" | "warning";
  title?: ReactNode;
  children?: ReactNode;
}) {
  const isError = kind === "error";
  const Icon = isError ? ErrorCircle16Filled : Warning16Filled;
  return (
    <div
      role={isError ? "alert" : undefined}
      className={`flex gap-2 rounded-lg border px-3 py-2 ${
        isError ? "border-danger-text/30 bg-danger-text/5" : "border-line-strong bg-text/3"
      }`}
    >
      <Icon
        aria-hidden="true"
        className={`mt-0.5 shrink-0 ${isError ? "text-danger-text" : "text-text-muted"}`}
      />
      <div className="min-w-0 break-words">
        {title && <div className="font-medium">{title}</div>}
        {children}
      </div>
    </div>
  );
}
