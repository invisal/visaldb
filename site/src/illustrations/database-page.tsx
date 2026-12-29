import { useEffect, useRef, useState } from "react";

/* Not part of the design system. Copy this file to use it. It needs Tailwind and the theme. */

/** A few, so a color keeps its meaning across drawings. Tints, so the label reads in both themes. */
const colors = {
  blue: "bg-blue-500/25",
  green: "bg-emerald-500/25",
  amber: "bg-amber-500/30",
  red: "bg-red-500/25",
};

const cuts = { left: "rounded-l-none border-l-0", right: "rounded-r-none border-r-0" };

/** The least width of one square, and the height of a line. */
const pitch = 24;
const height = 32;

export type PageColor = keyof typeof colors;
export type PagePart = {
  /** Leave out for parts too small to name, such as each cell pointer. */
  label?: string;
  /** In bytes. */
  size: number;
  /** Without one, the part is as white as the content. */
  color?: PageColor;
  /** Flat and gray, for parts that are there but not what is being explained. */
  subtle?: boolean;
};

type DatabasePageProps = {
  /** Of the whole page, in bytes. What the parts leave over is free space. */
  size: number;
  /** Bytes in one square. A part smaller than this still gets one. */
  unit?: number;
  /** From the start of the page, such as the header and the cell pointers. */
  head?: PagePart[];
  /** Up to the end of the page, in the order they are drawn, such as the rows. */
  tail?: PagePart[];
  /**
   * A name for what the parts leave over, written in the middle of it. Not in the file of the
   * design system: added here, for a page that is a header and its content.
   */
  free?: string;
  /**
   * Written above where the tail begins, with an arrow down to it. Also not in the file of the
   * design system: added here, for a place in the page that a field of the header names.
   */
  tailLabel?: string;
  className?: string;
};

/**
 * The layout of one page of a database file, on a grid of squares. A part runs on
 * to the next line like text does. It is a drawing and not a measurement: the
 * squares stay the same size, so a narrow page has fewer in a line and more lines.
 */
export function DatabasePage({
  size,
  unit = 8,
  head = [],
  tail = [],
  free,
  tailLabel,
  className = "",
}: DatabasePageProps) {
  const grid = useRef<HTMLDivElement>(null);
  const [columns, setColumns] = useState(0);
  useEffect(() => {
    const observer = new ResizeObserver(([{ contentRect }]) =>
      setColumns(Math.max(4, Math.floor(contentRect.width / pitch))),
    );
    observer.observe(grid.current!);
    return () => observer.disconnect();
  }, []);

  const sized = (part: PagePart) => ({
    ...part,
    // Raised off the page. A subtle one is flat and faintly gray, so it is the quieter of the two.
    box: part.subtle
      ? "border border-line text-text-muted"
      : // The surface of a Button: white on light, and lighter than the page on dark.
        "border border-line-strong bg-control shadow-raised-soft",
    fill: part.subtle ? "bg-text/5" : part.color ? colors[part.color] : "",
    squares: Math.max(1, Math.round(part.size / unit)),
  });
  const start = head.map(sized);
  const end = tail.map(sized);
  const count = (parts: typeof start) => parts.reduce((total, part) => total + part.squares, 0);
  // Whole lines, so the page ends at the right edge. Free space takes what is left.
  // None until the width is known, or the page would be very tall for a moment.
  const rows = columns && Math.ceil(Math.max(size / unit, count(start) + count(end)) / columns);

  /** One piece for each line a part is on. */
  const pieces = (parts: typeof start, from: number) =>
    parts.flatMap((part, i) => {
      const first = from + count(parts.slice(0, i));
      const last = first + part.squares;
      const lines = [];
      for (let row = Math.floor(first / columns); row * columns < last; row++) {
        const left = Math.max(first, row * columns);
        lines.push({
          row,
          column: left - row * columns,
          span: Math.min(last, (row + 1) * columns) - left,
        });
      }
      // The label goes where there is the most room for it.
      const widest = Math.max(...lines.map((line) => line.span));
      const labelled = lines.findIndex((line) => line.span === widest);
      return lines.map((line, n) => ({
        ...line,
        box: part.box,
        fill: part.fill,
        label: n === labelled && part.label,
        // Where the part goes on, the end is cut straight and runs to the edge.
        cut: [n > 0 && cuts.left, n < lines.length - 1 && cuts.right].filter(Boolean).join(" "),
        cutGap: [n > 0 && "pl-0", n < lines.length - 1 && "pr-0"].filter(Boolean).join(" "),
      }));
    });
  /** The square where the tail begins. */
  const tailAt = rows * columns - count(end);
  const drawn = columns ? [...pieces(start, 0), ...pieces(end, tailAt)] : [];
  const tailColumn = tailAt % columns;
  // The words go after the arrow. On a narrow page the tail can begin near the right edge, with
  // no room for them there (about 8px a letter), so they go before the arrow.
  const wordsFirst =
    columns - tailColumn < Math.ceil((((tailLabel?.length ?? 0) + 2) * 8) / pitch) + 1;

  return (
    // Framed like a Card.
    <div className={`rounded-lg border border-line-strong bg-content p-1.5 shadow-xs ${className}`}>
      <ol className="sr-only">
        {[...start, { label: free ?? "Free space" }, ...end].map(
          (part, i) => part.label && <li key={i}>{part.label}</li>,
        )}
      </ol>
      <div
        ref={grid}
        aria-hidden
        className="grid font-mono text-text"
        style={{
          gridTemplateColumns: `repeat(${columns || 1}, 1fr)`,
          gridTemplateRows: `repeat(${rows}, ${height}px)`,
          // A fine pattern of its own, not one dot a square. Only free space lets it show.
          backgroundImage: "radial-gradient(circle, var(--line-strong) 1px, transparent 1.5px)",
          backgroundSize: "20px 20px",
          backgroundPosition: "center",
        }}
      >
        {drawn.map((piece, i) => (
          // The padding is the gap between parts. It is filled, to cover the dots.
          <div
            key={i}
            className={`flex min-w-0 bg-content p-px ${piece.cutGap}`}
            style={{
              gridRow: piece.row + 1,
              gridColumn: `${piece.column + 1} / span ${piece.span}`,
            }}
          >
            <div className={`flex min-w-0 flex-1 rounded-sm ${piece.box} ${piece.cut}`}>
              <span
                className={`flex min-w-0 flex-1 items-center rounded-[3px] px-1.5 ${piece.fill} ${piece.cut}`}
              >
                <span className="truncate">{piece.label}</span>
              </span>
            </div>
          </div>
        ))}
        {tailLabel && tailAt >= columns && (
          // In the line above the tail, with the arrow over the first square of it.
          <div
            className={`pointer-events-none flex items-end px-1 pb-0.5 ${wordsFirst ? "justify-end" : ""}`}
            style={{
              gridRow: Math.floor(tailAt / columns),
              gridColumn: wordsFirst ? `1 / ${tailColumn + 2}` : `${tailColumn + 1} / -1`,
            }}
          >
            {/* Filled, to cover the dots behind the words. */}
            <span className="bg-content px-1 whitespace-nowrap">
              {wordsFirst ? `${tailLabel} ↓` : `↓ ${tailLabel}`}
            </span>
          </div>
        )}
        {free && columns > 0 && (
          <div
            className="pointer-events-none grid place-items-center text-text-muted"
            style={{ gridRow: "1 / -1", gridColumn: "1 / -1" }}
          >
            {/* Filled, to cover the dots behind the word. */}
            <span className="bg-content px-2">{free}</span>
          </div>
        )}
      </div>
    </div>
  );
}
