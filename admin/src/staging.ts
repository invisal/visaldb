// Changes to the rows of a table that are not saved yet, and the SQL that saves them.
// Nothing here talks to the server: the page shows the SQL first, and runs it when asked.

import type { Cell } from "./api";
import { type ColumnInfo, ident, literal } from "./catalog";

/** A value that was typed. `undefined` in a new row: not given, so the default of the column. */
export type Value = Cell | undefined;

export type Staged = {
  /** By the key of the row: the row as it was read, and the new values by column. */
  edits: Record<string, { original: Cell[]; values: Record<number, Cell> }>;
  /** New rows, in the order they were added. */
  added: { key: string; cells: Value[] }[];
  /** By the key of the row: the row as it was read. */
  removed: Record<string, Cell[]>;
};

export const NOTHING: Staged = { edits: {}, added: [], removed: {} };

/** How many rows have a change. */
export const countOf = (staged: Staged) =>
  Object.keys(staged.edits).length + staged.added.length + Object.keys(staged.removed).length;

/** Whether a typed value is what the row already has. The server sends some numbers as text. */
export const same = (a: Value, b: Value) =>
  a === null || b === null || a === undefined || b === undefined
    ? a === b
    : String(a) === String(b);

const isText = (type: string) => /^(text|character)/.test(type);
const isBoolean = (type: string) => type === "boolean";
const isInteger = (type: string) => /^(smallint|integer|bigint)/.test(type);
export const isNumeric = (type: string) =>
  isInteger(type) || /^(real|double precision|numeric)/.test(type);

const NUMBER = /^-?(\d+\.?\d*|\.\d+)(e[+-]?\d+)?$/i;
const TRUE = ["true", "t", "yes", "y", "1"];
const FALSE = ["false", "f", "no", "n", "0"];

/**
 * What was typed or pasted into a column, as a value. Throws if the column cannot hold it.
 * Nothing typed is null, but in text, where it is the empty text: Delete makes those null.
 */
export function parse(type: string, text: string): Cell {
  if (isText(type)) {
    return text;
  }
  const trimmed = text.trim();
  if (trimmed === "") {
    return null;
  }
  if (isBoolean(type)) {
    const lower = trimmed.toLowerCase();
    if (TRUE.includes(lower)) {
      return true;
    }
    if (FALSE.includes(lower)) {
      return false;
    }
    throw new Error("Not true or false");
  }
  if (isInteger(type) && !/^-?\d+$/.test(trimmed)) {
    throw new Error("Not a whole number");
  }
  if (isNumeric(type) && !NUMBER.test(trimmed) && !/^-?(nan|infinity)$/i.test(trimmed)) {
    throw new Error("Not a number");
  }
  // Kept as text, so that a number larger than JavaScript can hold stays exact.
  return trimmed;
}

/**
 * A value as SQL for a column of this type, which is what `format_type` says. The server does
 * not turn text into a date or a number by itself, so everything but text and plain numbers
 * is cast.
 */
export function toSql(type: string, value: Value): string {
  if (value === undefined) {
    return "DEFAULT";
  }
  if (value === null) {
    return "NULL";
  }
  if (isText(type)) {
    return literal(String(value));
  }
  if (isBoolean(type) && typeof value === "boolean") {
    return value ? "true" : "false";
  }
  if (isNumeric(type) && NUMBER.test(String(value))) {
    return String(value);
  }
  return `CAST(${literal(String(value))} AS ${type})`;
}

/** The statements that save everything: rows that go first, then changed ones, then new ones. */
export function statementsOf(table: string, columns: ColumnInfo[], staged: Staged): string[] {
  const keys = columns.flatMap((column, index) => (column.primaryKey ? [index] : []));
  const is = (index: number, value: Value) => {
    const column = columns[index] as ColumnInfo;
    const name = ident(column.name);
    return value === null ? `${name} IS NULL` : `${name} = ${toSql(column.type, value)}`;
  };
  const where = (row: Cell[]) => keys.map((index) => is(index, row[index])).join(" AND ");
  const name = ident(table);
  const statements: string[] = [];
  for (const row of Object.values(staged.removed)) {
    statements.push(`DELETE FROM ${name} WHERE ${where(row)};`);
  }
  for (const { original, values } of Object.values(staged.edits)) {
    const set = Object.entries(values).map(([index, value]) => {
      const column = columns[Number(index)] as ColumnInfo;
      return `${ident(column.name)} = ${toSql(column.type, value)}`;
    });
    statements.push(`UPDATE ${name} SET ${set.join(", ")} WHERE ${where(original)};`);
  }
  for (const { cells } of staged.added) {
    // What was not given is left out, so that the column gets its default. A row needs one
    // column at least: there is no INSERT without VALUES.
    let given = columns.flatMap((_, index) => (cells[index] === undefined ? [] : [index]));
    if (given.length === 0) {
      given = [0];
    }
    const names = given.map((index) => ident((columns[index] as ColumnInfo).name));
    const values = given.map((index) => toSql((columns[index] as ColumnInfo).type, cells[index]));
    statements.push(`INSERT INTO ${name} (${names.join(", ")}) VALUES (${values.join(", ")});`);
  }
  return statements;
}

/** One transaction if there is more than one statement: all of it is saved, or nothing. */
export function scriptOf(statements: string[]): string {
  return statements.length > 1
    ? ["BEGIN;", ...statements, "COMMIT;"].join("\n")
    : statements.join("\n");
}
