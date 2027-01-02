import type { ReactNode } from "react";
import type { TreeColor, TreeNode } from "./illustrations/b-tree";

/* What the pages of the guide in ../internal share: one tree, and the ways to color it. */

const leaf = (...keys: number[]): TreeNode => ({ keys });

/** The tree of every drawing of the guide. */
export const tree: TreeNode = {
  keys: [50],
  children: [
    { keys: [20, 35], children: [leaf(5, 10), leaf(20, 25), leaf(35, 40)] },
    { keys: [65, 80], children: [leaf(50, 55), leaf(65, 70), leaf(80, 90)] },
  ],
};

/** In every drawing, an internal node is blue and a leaf is green. */
const kind = (node: TreeNode) => (node.children ? "blue" : "green");

/** There, but not what is being explained. */
const subtle = (node: TreeNode): TreeNode => ({
  ...node,
  subtle: true,
  children: node.children?.map(subtle),
});

/** Every node in the color of its kind. */
export const kinds = (node: TreeNode): TreeNode => ({
  ...node,
  color: kind(node),
  children: node.children?.map(kinds),
});

/** The way to one key: on each level, only the key that decides where to go, and then the key itself. */
export const find = (node: TreeNode, key: number): TreeNode => {
  const at = node.keys.filter((other) => Number(other) <= key).length;
  return {
    ...node,
    color: kind(node),
    marked: [node.children ? node.keys[Math.max(0, at - 1)] : key],
    children: node.children?.map((child, i) => (i === at ? find(child, key) : subtle(child))),
  };
};

/**
 * To count the keys from first to last: the ways down to both ends, and all other nodes subtle.
 * `ends` are the ends that are looked for below this node. Between the two ways, there are none.
 */
export const countEnds = (
  node: TreeNode,
  first: number,
  last: number,
  ends = [first, last],
): TreeNode => {
  const childOf = (end: number) => node.keys.filter((key) => Number(key) <= end).length;
  return {
    ...node,
    color: kind(node),
    // On a leaf, only the keys that are counted there.
    marked: node.children
      ? undefined
      : node.keys.filter((key) => Number(key) >= first && Number(key) <= last),
    children: node.children?.map((child, i) => {
      const below = ends.filter((end) => childOf(end) === i);
      return below.length > 0 ? countEnds(child, first, last, below) : subtle(child);
    }),
  };
};

/** The nodes that reach a key from first to last, and the rest subtle. */
export const read = (node: TreeNode, first: number, last: number): TreeNode => {
  const from = node.keys.filter((key) => Number(key) <= first).length;
  const to = node.keys.filter((key) => Number(key) <= last).length;
  return {
    ...node,
    color: kind(node),
    children: node.children?.map((child, i) =>
      i >= from && i <= to ? read(child, first, last) : subtle(child),
    ),
  };
};

/**
 * A write of a key that is not in the tree, as two roots for one drawing: the tree as it was, and
 * the tree after the write. The nodes on the way to the key are gray under the old root, and
 * their copies have the color of their kind, or the color that is given. Every other node is
 * the same object under both roots, so it is drawn once.
 */
export const write = (node: TreeNode, key: number, color?: TreeColor): [TreeNode, TreeNode] => {
  const at = node.keys.filter((other) => Number(other) <= key).length;
  const below = node.children && write(node.children[at], key, color);
  const children = (copy: 0 | 1) =>
    node.children?.map((child, i) => (below && i === at ? below[copy] : child));
  return [
    { ...node, subtle: true, children: children(0) },
    {
      keys: node.children ? node.keys : [...node.keys, key].sort((a, b) => Number(a) - Number(b)),
      color: color ?? kind(node),
      children: children(1),
    },
  ];
};

/** A write of a key that is not in the tree, in place: only the leaf changes, and it has the color. */
export const writeInPlace = (node: TreeNode, key: number): TreeNode => {
  const at = node.keys.filter((other) => Number(other) <= key).length;
  if (!node.children) return write(node, key)[1];
  return {
    ...node,
    children: node.children.map((child, i) => (i === at ? writeInPlace(child, key) : child)),
  };
};

/**
 * Two transactions that began at the same root, and each wrote one key: the root that they began
 * with, and the root of each. Every page that one of them made a copy of is gray. The copies of
 * the first are amber, and those of the second are purple.
 */
export const twoWrites = (node: TreeNode, first: number, second: number): TreeNode[] => {
  // Gray on both ways down. The second write is only made for that: its root is not used.
  const [began] = write(write(node, first)[0], second);
  return [began, write(began, first, "amber")[1], write(began, second, "purple")[1]];
};

/**
 * Two commits, one after the other, whose transactions began at the same root: that root, the root
 * after the first commit, and the root after the second made its write again in that one. Each
 * commit has the colors of `twoWrites`, and the last root reaches the pages of both.
 */
export const twoCommits = (node: TreeNode, first: number, second: number): TreeNode[] => {
  const [began, after] = twoWrites(node, first, second);
  return [began, after, write(after, second, "purple")[1]];
};

/** In the drawings of a split, a leaf has room for three keys, and its empty cells are drawn. */
const cells = (...keys: number[]): TreeNode => ({ keys, room: 3, color: "green" });

/** The root of such a drawing. It shows only its keys. */
const above = (keys: number[], ...children: TreeNode[]): TreeNode => ({
  keys,
  color: "blue",
  children,
});

/**
 * A split, as two drawings: the tree before it and the tree after it. A root with one key and
 * its two leaves are enough to show it. The last leaf is full.
 */
export const beforeSplit = above([80], cells(50, 65), cells(80, 90, 95));

/** A write of 85 makes two leaves of the full one, and the root gets the key of the second. */
export const afterSplit = above([80, 90], cells(50, 65), cells(80, 85), cells(90, 95));

/**
 * What sequential keys cost when every split is in the middle: the keys 1 to 9, put one after
 * the other. Each leaf that a split left behind has an empty cell, and no later key goes there.
 */
export const sequentialInTheMiddle = above(
  [3, 5, 7],
  cells(1, 2),
  cells(3, 4),
  cells(5, 6),
  cells(7, 8, 9),
);

/** The first special case: the last leaf is full with sequential keys, and 6 was inserted last. */
export const beforeHighest = above([4], cells(1, 2, 3), cells(4, 5, 6));

/** A write of 7 splits before the new record: the full leaf stays as it is. */
export const afterHighest = above([4, 7], cells(1, 2, 3), cells(4, 5, 6), cells(7));

/** The second special case: 2 was inserted last, and 100 is a key of something else. */
export const beforeFollowed = above([200], cells(1, 2, 100), cells(200, 300));

/** A write of 3 splits after the new record: 100 goes to the new leaf. */
export const afterFollowed = above([100, 200], cells(1, 2, 3), cells(100), cells(200, 300));

const tints = {
  blue: "bg-blue-500/25",
  green: "bg-emerald-500/25",
  amber: "bg-amber-500/30",
  purple: "bg-purple-500/25",
};

/** The color that something has in a drawing, before its name. The same tints as the drawings. */
export function Swatch({ color }: { color: keyof typeof tints }) {
  return (
    <span
      className={`mr-2 inline-block size-3 rounded-xs border border-line-strong align-[-1px] ${tints[color]}`}
    />
  );
}

/**
 * A call of the key-value store, such as Get(key), written as in pseudo code: in letters of one
 * width, and without the gray that code has in a table or a paragraph.
 */
export function Call({ children }: { children: ReactNode }) {
  return <code className="bg-transparent! p-0! font-mono whitespace-nowrap">{children}</code>;
}

/** In a table, the name of a row that is a part of the row above it: set in from the left. */
export function Part({ children }: { children: ReactNode }) {
  return <span className="pl-5">{children}</span>;
}

/**
 * Values as chips, one after the other, in a sentence or in a table: the values of a row, or
 * the parts of a key as it is stored. A chip without a color is gray. A color is that of the
 * same column in the drawings.
 */
export function Chips({
  parts,
  colors = [],
  color,
}: {
  parts: string[];
  colors?: (keyof typeof tints)[];
  /** One color for every chip: the values of one column. */
  color?: keyof typeof tints;
}) {
  return (
    <span className="inline-flex gap-0.5 align-middle whitespace-nowrap">
      {parts.map((part, i) => (
        <span
          key={i}
          className={`rounded-sm border border-line-strong px-1.5 text-sm leading-6 ${(color ?? colors[i]) ? tints[(color ?? colors[i]) as keyof typeof tints] : "bg-neutral-500/15"}`}
        >
          {part}
        </span>
      ))}
    </span>
  );
}
