import { Table, TableCell, TableFrame, TableHead } from "@visaldb/design";
import type { ComponentProps, ReactNode } from "react";
import { Link } from "react-router";

/*
 * The table of the design system, in its frame. That one is for an app, where a cell is one line.
 * Here a cell can be a sentence, so it may wrap, and its text is as large as that of the page.
 * Prose leaves what is in the frame alone, so the links and code of the cells are styled here.
 */
export function DocTable(props: ComponentProps<"table">) {
  return (
    <TableFrame className="text-base leading-7 [&_a]:underline [&_a]:underline-offset-4 [&_code]:rounded-sm [&_code]:bg-selected [&_code]:px-1 [&_code]:py-0.5 [&_code]:font-mono">
      <Table className="min-w-0" {...props} />
    </TableFrame>
  );
}

const cell = "h-auto py-2 align-top whitespace-normal";

export const DocTableHead = (props: ComponentProps<"th">) => (
  <TableHead className={`${cell} static text-sm`} {...props} />
);

/** TableCell lets the later of two classes win, so className can change what a cell has here. */
export const DocTableCell = ({ className = "", ...props }: ComponentProps<"td">) => (
  <TableCell className={`${cell} ${className}`} {...props} />
);

type Group = {
  name: string;
  /** The cells after the name. With fewer than the table has columns for, the name takes the room. */
  rows: ReactNode[][];
};

/**
 * A table whose rows belong to groups, which Markdown cannot write. The name of a group is in the
 * first column, once, beside all its rows.
 */
export function GroupedTable({
  head,
  groups,
  link = false,
}: {
  head: string[];
  groups: Group[];
  /** The first cell of each row goes to the heading of the same name on the page. */
  link?: boolean;
}) {
  return (
    <DocTable>
      <thead>
        <tr>
          {head.map((name) => (
            <DocTableHead key={name}>{name}</DocTableHead>
          ))}
        </tr>
      </thead>
      <tbody>
        {groups.flatMap(({ name, rows }) =>
          rows.map((row, i) => (
            <tr key={`${name}-${i}`}>
              {i === 0 && (
                <DocTableCell
                  rowSpan={rows.length}
                  colSpan={head.length - row.length}
                  className="font-medium whitespace-nowrap"
                >
                  {name}
                </DocTableCell>
              )}
              {row.map((text, n) => (
                // The first cell of a row is not always the first column here, so it gets no more
                // room on the left. Only the last column is a sentence, which may wrap.
                <DocTableCell
                  key={n}
                  className={`first:pl-3! ${n < row.length - 1 ? "whitespace-nowrap" : ""}`}
                >
                  {link && n === 0 && typeof text === "string" ? (
                    // The id that a heading gets from its words. A link of the router, as it brings
                    // the scroll back to where it was after a plain link to a part of the page.
                    <Link to={`#${text.toLowerCase().replaceAll(" ", "-")}`}>{text}</Link>
                  ) : (
                    text
                  )}
                </DocTableCell>
              ))}
            </tr>
          )),
        )}
      </tbody>
    </DocTable>
  );
}

/**
 * The records of the key-value store: a key and its value in each row. The column of the keys is
 * as wide as its longest key, and the values take the rest. A Markdown table shares the room
 * between its columns, which leaves a short key in a wide column.
 */
export function KeyValueTable({ rows }: { rows: [ReactNode, ReactNode][] }) {
  return (
    <DocTable>
      <thead>
        <tr>
          <DocTableHead>Key</DocTableHead>
          <DocTableHead>Value</DocTableHead>
        </tr>
      </thead>
      <tbody>
        {rows.map(([key, value], i) => (
          <tr key={i}>
            <DocTableCell className="whitespace-nowrap">{key}</DocTableCell>
            <DocTableCell className="w-full">{value}</DocTableCell>
          </tr>
        ))}
      </tbody>
    </DocTable>
  );
}
