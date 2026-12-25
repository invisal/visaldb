import { useState } from "react";

export type Bounds = { min: number; max: number; initial: number };

const clamp = (size: number, { min, max }: Bounds) =>
  Math.min(max, Math.max(min, Math.round(size)));

/** A size that a handle changes, kept in the browser. */
export function useStoredSize(key: string, bounds: Bounds) {
  const [size, setSize] = useState(() =>
    clamp(Number(localStorage.getItem(key)) || bounds.initial, bounds),
  );
  const change = (next: number) => {
    const clamped = clamp(next, bounds);
    setSize(clamped);
    localStorage.setItem(key, String(clamped));
  };
  return [size, change] as const;
}

/**
 * The bottom edge of a pane above another, to drag. For panes side by side, the design system
 * has SplitView. It lies over the border, a little wider than it so that it is easy to catch.
 * The arrow keys move it too, and a double click puts it back. The pane must be `relative`.
 */
export function ResizeHandle({
  label,
  size,
  bounds,
  onChange,
}: {
  label: string;
  size: number;
  bounds: Bounds;
  onChange: (size: number) => void;
}) {
  const [dragging, setDragging] = useState(false);

  const start = (event: React.PointerEvent<HTMLDivElement>) => {
    event.preventDefault();
    const from = event.clientY - size;
    const handle = event.currentTarget;
    handle.setPointerCapture(event.pointerId);
    setDragging(true);
    const move = (moved: PointerEvent) => onChange(moved.clientY - from);
    const end = () => {
      setDragging(false);
      handle.removeEventListener("pointermove", move);
      handle.removeEventListener("pointerup", end);
      handle.removeEventListener("pointercancel", end);
    };
    handle.addEventListener("pointermove", move);
    handle.addEventListener("pointerup", end);
    handle.addEventListener("pointercancel", end);
  };

  return (
    // biome-ignore lint/a11y/useSemanticElements: an <hr> cannot be dragged or focused
    <div
      role="separator"
      aria-orientation="horizontal"
      aria-label={label}
      aria-valuenow={size}
      aria-valuemin={bounds.min}
      aria-valuemax={bounds.max}
      tabIndex={0}
      onPointerDown={start}
      onDoubleClick={() => onChange(bounds.initial)}
      onKeyDown={(event) => {
        const step = event.shiftKey ? 64 : 16;
        if (event.key === "ArrowUp") {
          onChange(size - step);
        } else if (event.key === "ArrowDown") {
          onChange(size + step);
        }
      }}
      className="group absolute inset-x-0 -bottom-1.5 z-10 flex h-3 cursor-row-resize touch-none items-center outline-none"
    >
      {/* The colors of the handle of SplitView. */}
      <div
        className={`h-0.75 w-full transition-colors group-focus-visible:bg-accent ${
          dragging ? "bg-text/40" : "group-hover:bg-text/20"
        }`}
      />
    </div>
  );
}
