import { DocTable, DocTableCell, DocTableHead } from "./doc-table";

type Keys = {
  title: string;
  /** What the keys share, stored once. Without one, each key is stored whole. */
  prefix?: string;
  /** What each record stores of its key. */
  keys: string[];
};

/** Counted, and not written by hand, so that a total is never wrong. */
const bytes = (text: string) => new TextEncoder().encode(text).length;
const count = (bytes: number) => `${bytes} ${bytes === 1 ? "byte" : "bytes"}`;

const number = "text-right whitespace-nowrap tabular-nums";

/**
 * What the keys of one page take: a table for each way to store them, next to each other to
 * compare them. Its title is the head of the table. They are next to each other only when the
 * main part of the page (a container) has room for both, and one above the other if not.
 */
export function KeyBytes({ tables }: { tables: Keys[] }) {
  return (
    // At the top: a table with fewer rows is not as tall as the other.
    <div className="grid items-start gap-5 @2xl:grid-cols-2">
      {tables.map(({ title, prefix, keys }) => {
        const rows = [
          ...(prefix === undefined ? [] : [["Prefix", prefix]]),
          ...keys.map((key) => ["Key", key]),
        ];
        return (
          <DocTable key={title}>
            <thead>
              <tr>
                <DocTableHead colSpan={3}>{title}</DocTableHead>
              </tr>
            </thead>
            <tbody>
              {rows.map(([name, text], i) => (
                <tr key={i}>
                  <DocTableCell className="whitespace-nowrap">{name}</DocTableCell>
                  {/* This column takes the room that the other two do not need. */}
                  <DocTableCell className="w-full">
                    {/* In letters of one width, as each is a byte. Without the gray that code has
                        in other tables: here every row has one. */}
                    <code className="bg-transparent! p-0!">{text}</code>
                  </DocTableCell>
                  <DocTableCell className={number}>{count(bytes(text))}</DocTableCell>
                </tr>
              ))}
              <tr className="font-semibold">
                <DocTableCell colSpan={2}>Total</DocTableCell>
                <DocTableCell className={number}>
                  {count(rows.reduce((total, [, text]) => total + bytes(text), 0))}
                </DocTableCell>
              </tr>
            </tbody>
          </DocTable>
        );
      })}
    </div>
  );
}
