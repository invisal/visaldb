import { Eye16Regular, Eye20Filled, Eye20Regular } from "@fluentui/react-icons";
import type { TableKind } from "../catalog";

type Look = "small" | "regular" | "filled";

const VIEW = { small: Eye16Regular, regular: Eye20Regular, filled: Eye20Filled };

const HEADER = "M3.5 8V6A2.5 2.5 0 0 1 6 3.5h8A2.5 2.5 0 0 1 16.5 6v2z";

/** The whole table, and the one that leaves its corner to what is special about it. */
const GRID =
  "M6 3.5h8A2.5 2.5 0 0 1 16.5 6v8a2.5 2.5 0 0 1-2.5 2.5H6A2.5 2.5 0 0 1 3.5 14V6A2.5 2.5 0 0 1 6 3.5zM3.5 8h13M3.5 12.25h13M8 8v8.5";
const GRID_WITH_CORNER =
  "M9 16.5H6A2.5 2.5 0 0 1 3.5 14V6A2.5 2.5 0 0 1 6 3.5h8A2.5 2.5 0 0 1 16.5 6v2.75M3.5 8h13M3.5 12.25H9M8 8v8.5";

const SHAPES = {
  table: GRID,
  // A clock.
  timeseries: `${GRID_WITH_CORNER}M18.5 14.5a4 4 0 1 1-8 0 4 4 0 0 1 8 0zM14.5 12.25v2.25h1.75`,
  // An arrow: the next message goes out.
  queue: `${GRID_WITH_CORNER}M11 14.5h7.5M15.5 11.5l3 3-3 3`,
};

/**
 * What kind a table is, as an icon: `small` in tabs, and the others in the sidebar. The tables
 * are drawn here, so that all are the same table, beside the icons of Fluent.
 */
export function TableIcon({ kind, look }: { kind: TableKind; look: Look }) {
  if (kind === "view") {
    const Icon = VIEW[look];
    return <Icon />;
  }
  const size = look === "small" ? 16 : 20;
  return (
    <svg
      aria-hidden="true"
      width={size}
      height={size}
      viewBox="0 0 20 20"
      fill="none"
      stroke="currentColor"
      // One pixel, as those of Fluent have. The small one is drawn at 16 of 20.
      strokeWidth={look === "regular" ? 1 : look === "small" ? 1.25 : 1.5}
      strokeLinecap="round"
      strokeLinejoin="round"
    >
      {look === "filled" && <path d={HEADER} fill="currentColor" />}
      <path d={SHAPES[kind]} />
    </svg>
  );
}
