import type { ReactNode } from "react";

/* Not part of the design system. Copy this file to use it. It needs Tailwind and the theme. */

/** A few, so a color keeps its meaning across drawings. Tints, so the keys read in both themes. */
const colors = {
  blue: "bg-blue-500/25",
  green: "bg-emerald-500/25",
  amber: "bg-amber-500/30",
  red: "bg-red-500/25",
  purple: "bg-purple-500/25",
};

export type TreeColor = keyof typeof colors;
export type TreeNode = {
  /** In order. A node with children has one more child than keys. */
  keys: (string | number)[];
  /** Leave out for a leaf. */
  children?: TreeNode[];
  color?: TreeColor;
  /**
   * The keys that get the color. Without it, all keys of the node do. Not in the file of the
   * design system: added here, for the way to one key.
   */
  marked?: (string | number)[];
  /** Flat and gray, for nodes that are there but not what is being explained. */
  subtle?: boolean;
  /**
   * How many keys the node has room for. The cells without a key are drawn empty. Not in the
   * file of the design system: added here, for a node that is full beside one that is not.
   */
  room?: number;
};

type BTreeProps = {
  /**
   * The top of the tree. Give two to show a copy on write: the old root and the new
   * one. A node that both reach is the same object in both, and is drawn once.
   */
  root: TreeNode | TreeNode[];
  /** Says what the tree shows, for screen readers. */
  label: string;
  /**
   * Writes the level of each row at the left, where the leaves are 0. Not in the file of the
   * design system: added here, for the level in the header of a page.
   */
  showLevels?: boolean;
  className?: string;
};

/** Of a node, and the room between levels and between nodes. */
const height = 32;
const levelGap = 44;
const gap = 16;

/**
 * A B+ tree: every node is a row of keys, and a line goes from between two keys to
 * the child for that range. The leaves are not chained to each other, as in a tree
 * that is copied on write. The tree keeps its size and is centered. When it is too
 * wide, it scrolls sideways.
 */
export function BTree({ root, label, showLevels = false, className = "" }: BTreeProps) {
  const roots = Array.isArray(root) ? root : [root];

  // The nodes of each level, from left to right. A node that a later root adds is
  // put before the next one it shares, which is beside the node it is a copy of.
  const levels: TreeNode[][] = [];
  const seen = new Set<TreeNode>();
  for (const top of roots) {
    const mine: TreeNode[][] = [];
    const walk = (node: TreeNode, level: number) => {
      (mine[level] ??= []).push(node);
      node.children?.forEach((child) => walk(child, level + 1));
    };
    walk(top, 0);
    mine.forEach((nodes, level) => {
      const order = (levels[level] ??= []);
      nodes.forEach((node, i) => {
        if (seen.has(node)) return;
        const shared = nodes.slice(i + 1).find((other) => seen.has(other));
        order.splice(shared ? order.indexOf(shared) : order.length, 0, node);
        seen.add(node);
      });
    });
  }

  // Every key is as wide as the longest, so the nodes line up.
  const longest = Math.max(
    1,
    ...[...seen].flatMap((node) => node.keys.map((key) => String(key).length)),
  );
  const cell = Math.max(32, Math.ceil(longest * 8.5) + 16);

  // From the leaves up. A parent is over the middle of its children, or as near as
  // the node before it lets it.
  const at = new Map<TreeNode, { x: number; y: number; width: number }>();
  for (let level = levels.length - 1; level >= 0; level--) {
    let next = -Infinity;
    for (const node of levels[level]) {
      const width = Math.max(1, node.keys.length, node.room ?? 0) * cell;
      const children = (node.children ?? []).map((child) => at.get(child)!);
      const from = Math.min(...children.map((child) => child.x));
      const to = Math.max(...children.map((child) => child.x + child.width));
      const x = Math.max(children.length ? (from + to - width) / 2 : 0, next);
      at.set(node, { x, y: level * (height + levelGap), width });
      next = x + width + gap;
    }
  }
  const all = [...at];
  const left = Math.min(...all.map(([, box]) => box.x));
  const width = Math.max(...all.map(([, box]) => box.x + box.width)) - left;

  const lines = all.flatMap(([parent, from], n) =>
    (parent.children ?? []).map((child, i) => {
      const to = at.get(child)!;
      return (
        <line
          key={`${n}-${i}`}
          // From between two keys, where the pointer to this child is.
          x1={from.x + Math.min(i, parent.keys.length) * cell}
          y1={from.y + height}
          x2={to.x + to.width / 2}
          y2={to.y}
          className={parent.subtle || child.subtle ? "stroke-line-strong/50" : "stroke-line-strong"}
        />
      );
    }),
  );

  const list = (node: TreeNode, key = 0): ReactNode => (
    <li key={key}>
      {node.keys.join(", ")}
      {node.children && <ul>{node.children.map(list)}</ul>}
    </li>
  );

  return (
    // Framed like a Card. The dots are the page, as in the other drawings.
    <div
      className={`relative overflow-x-auto rounded-lg border border-line-strong bg-content p-5 shadow-xs ${className}`}
      style={{
        backgroundImage: "radial-gradient(circle, var(--line-strong) 1px, transparent 1.5px)",
        backgroundSize: "20px 20px",
        backgroundPosition: "center",
      }}
    >
      {showLevels &&
        levels.map((_, level) => (
          <span
            key={level}
            aria-hidden
            // Beside its row, which starts after the padding of the frame. Filled, to cover the dots.
            className="absolute left-4 flex items-center bg-content px-1 text-text-muted"
            style={{ top: 20 + level * (height + levelGap), height }}
          >
            Level {levels.length - 1 - level}
          </span>
        ))}
      <ul aria-label={label} className="sr-only">
        {roots.map(list)}
      </ul>
      <div
        aria-hidden
        className="relative mx-auto font-mono"
        style={{ width, height: levels.length * (height + levelGap) - levelGap }}
      >
        <svg width={width} height="100%" className="absolute top-0 left-0 overflow-visible">
          <g transform={`translate(${-left})`}>{lines}</g>
        </svg>
        {all.map(([node, { x, y, width }], i) => (
          <div
            key={i}
            // Filled, to cover the dots.
            className={`absolute rounded-sm bg-content ${node.subtle ? "text-text-muted" : ""}`}
            style={{ left: x - left, top: y, width, height }}
          >
            <div
              className={`flex size-full overflow-hidden rounded-sm border ${
                node.subtle
                  ? "border-line bg-text/5"
                  : // The surface of a Button: white on light, and lighter than the page on dark.
                    "border-line-strong bg-control shadow-raised-soft"
              }`}
            >
              {node.keys.map((key, n) => (
                <span
                  key={n}
                  className={`flex flex-1 items-center justify-center border-line-strong/60 not-first:border-l ${
                    !node.subtle && node.color && (node.marked?.includes(key) ?? true)
                      ? colors[node.color]
                      : ""
                  }`}
                >
                  {key}
                </span>
              ))}
              {/* The room that is left: cells like those of the keys, with nothing in them. */}
              {Array.from({ length: Math.max(0, (node.room ?? 0) - node.keys.length) }, (_, n) => (
                <span
                  key={`empty-${n}`}
                  className="flex-1 border-line-strong/60 not-first:border-l"
                />
              ))}
            </div>
          </div>
        ))}
      </div>
    </div>
  );
}
