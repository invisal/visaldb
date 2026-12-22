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
 * The edge of a pane, to drag: the right edge of a sidebar (`x`), or the bottom of a pane above
 * another (`y`). It lies over the border, a little wider than it so that it is easy to catch.
 * The arrow keys move it too, and a double click puts it back. The pane must be `relative`.
 */
export function ResizeHandle({
  axis,
  label,
  size,
  bounds,
  onChange,
}: {
  axis: "x" | "y";
  label: string;
  size: number;
  bounds: Bounds;
  onChange: (size: number) => void;
}) {
  const [dragging, setDragging] = useState(false);
  const isX = axis === "x";

  const start = (event: React.PointerEvent<HTMLDivElement>) => {
    event.preventDefault();
    const at = (pointer: { clientX: number; clientY: number }) =>
      isX ? pointer.clientX : pointer.clientY;
    const from = at(event) - size;
    const handle = event.currentTarget;
    handle.setPointerCapture(event.pointerId);
    setDragging(true);
    const move = (moved: PointerEvent) => onChange(at(moved) - from);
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

  const [less, more] = isX ? ["ArrowLeft", "ArrowRight"] : ["ArrowUp", "ArrowDown"];
  return (
    // biome-ignore lint/a11y/useSemanticElements: an <hr> cannot be dragged or focused
    <div
      role="separator"
      aria-orientation={isX ? "vertical" : "horizontal"}
      aria-label={label}
      aria-valuenow={size}
      aria-valuemin={bounds.min}
      aria-valuemax={bounds.max}
      tabIndex={0}
      onPointerDown={start}
      onDoubleClick={() => onChange(bounds.initial)}
      onKeyDown={(event) => {
        const step = event.shiftKey ? 64 : 16;
        if (event.key === less) {
          onChange(size - step);
        } else if (event.key === more) {
          onChange(size + step);
        }
      }}
      className={`group absolute z-10 touch-none outline-none ${
        isX
          ? "inset-y-0 -right-1.5 w-3 cursor-col-resize"
          : "inset-x-0 -bottom-1.5 flex h-3 cursor-row-resize items-center"
      }`}
    >
      <div
        className={`transition-colors group-hover:bg-kumo-brand group-focus-visible:bg-kumo-brand ${
          isX ? "mx-auto h-full w-0.5" : "h-0.5 w-full"
        } ${dragging ? "bg-kumo-brand" : ""}`}
      />
    </div>
  );
}
