// What the Explorer shows, read with SQL from pg_catalog, as PostgreSQL tools do.

import { ApiError, type QueryResult, runQuery, select } from "./api";

/** `name` as an identifier, in double quotes. */
export const ident = (name: string) => `"${name.replaceAll('"', '""')}"`;

/** `text` as a string literal. */
export const literal = (text: string) => `'${text.replaceAll("'", "''")}'`;

/** The size functions need the name in the statement: they cannot take it from a row. */
const regclass = (name: string) => `${literal(ident(name))}::regclass`;

export type TableKind = "table" | "timeseries" | "queue" | "view";

/** One and several of each kind, as the pages say it. */
export const KIND_NAMES: Record<TableKind, [one: string, many: string]> = {
  table: ["table", "tables"],
  timeseries: ["time series", "time series"],
  queue: ["queue", "queues"],
  view: ["view", "views"],
};

export type TableSummary = {
  name: string;
  kind: TableKind;
  /** With its indexes. `null` for a view. */
  size: number | null;
};

export async function getTables(database: string, branch: string): Promise<TableSummary[]> {
  const list = await select(
    database,
    `SELECT c.relname, c.relkind, a.amname
       FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
       LEFT JOIN pg_am a ON a.oid = c.relam
      WHERE n.nspname = 'public' AND c.relkind IN ('r', 'v')
      ORDER BY c.relname`,
    branch,
  );
  const tables: TableSummary[] = list.rows.map(([name, kind, method]) => ({
    name: String(name),
    kind: kind === "v" ? "view" : method === "timeseries" || method === "queue" ? method : "table",
    size: null,
  }));
  const real = tables.filter((table) => table.kind !== "view");
  if (real.length > 0) {
    const sizes = real.map((table) => `pg_total_relation_size(${regclass(table.name)})`);
    const result = await select(database, `SELECT ${sizes.join(", ")}`, branch);
    real.forEach((table, i) => {
      table.size = toNumber(result.rows[0]?.[i]);
    });
  }
  return tables;
}

export type ColumnInfo = {
  name: string;
  type: string;
  notNull: boolean;
  default: string | null;
  primaryKey: boolean;
  /** Such as `users(id)`, if a foreign key has it. */
  references: string | null;
};

export type IndexInfo = { name: string; unique: boolean; primary: boolean; definition: string };

export type ConstraintInfo = { name: string; kind: string; definition: string };

export type TableDetails = {
  columns: ColumnInfo[];
  indexes: IndexInfo[];
  constraints: ConstraintInfo[];
  rows: number;
  /** All of it, the rows only, and the indexes. `null` for a view. */
  size: { total: number; table: number; indexes: number } | null;
};

const CONSTRAINT_KINDS: Record<string, string> = {
  p: "primary key",
  f: "foreign key",
  u: "unique",
  c: "check",
  x: "exclusion",
};

export async function getTable(
  database: string,
  table: string,
  kind: TableKind,
  branch: string,
): Promise<TableDetails> {
  const name = regclass(table);
  const statements = [
    `SELECT a.attname, format_type(a.atttypid, a.atttypmod), a.attnotnull,
            pg_get_expr(d.adbin, d.adrelid)
       FROM pg_attribute a
       LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum
      WHERE a.attrelid = ${name} AND a.attnum > 0 AND NOT a.attisdropped
      ORDER BY a.attnum`,
    `SELECT i.relname, x.indisunique, x.indisprimary, pg_get_indexdef(x.indexrelid)
       FROM pg_index x JOIN pg_class i ON i.oid = x.indexrelid
      WHERE x.indrelid = ${name}
      ORDER BY x.indisprimary DESC, i.relname`,
    `SELECT conname, contype, pg_get_constraintdef(oid)
       FROM pg_constraint WHERE conrelid = ${name}
      ORDER BY contype, conname`,
    `SELECT count(*) FROM ${ident(table)}`,
  ];
  if (kind !== "view") {
    statements.push(
      `SELECT pg_total_relation_size(${name}), pg_table_size(${name}), pg_indexes_size(${name})`,
    );
  }
  const response = await runQuery(database, statements.join(";\n"), branch);
  if (response.error) {
    throw new ApiError(400, response.error.message);
  }
  const [columns, indexes, constraints, count, sizes] = response.results as [
    QueryResult,
    QueryResult,
    QueryResult,
    QueryResult,
    QueryResult | undefined,
  ];
  const constraintList = constraints.rows.map(([name, kind, definition]) => ({
    name: String(name),
    kind: CONSTRAINT_KINDS[String(kind)] ?? String(kind),
    definition: String(definition ?? ""),
  }));
  const keyColumns = (kind: string) =>
    constraintList
      .filter((constraint) => constraint.kind === kind)
      .map((constraint) => constraint.definition);
  const primary = keyColumns("primary key").flatMap(columnsOf);
  // FOREIGN KEY (user_id) REFERENCES users(id)
  const references = new Map<string, string>();
  for (const definition of keyColumns("foreign key")) {
    const target = definition.split(/\s+REFERENCES\s+/i)[1];
    for (const column of columnsOf(definition)) {
      if (target) {
        references.set(column, target);
      }
    }
  }
  const sizeRow = sizes?.rows[0];
  return {
    columns: columns.rows.map(([name, type, notNull, fallback]) => ({
      name: String(name),
      type: String(type),
      notNull: notNull === true,
      default: fallback === null ? null : String(fallback),
      primaryKey: primary.includes(String(name)),
      references: references.get(String(name)) ?? null,
    })),
    indexes: indexes.rows.map(([name, unique, primary, definition]) => ({
      name: String(name),
      unique: unique === true,
      primary: primary === true,
      definition: String(definition ?? ""),
    })),
    constraints: constraintList,
    rows: toNumber(count.rows[0]?.[0]) ?? 0,
    size: sizeRow
      ? {
          total: toNumber(sizeRow[0]) ?? 0,
          table: toNumber(sizeRow[1]) ?? 0,
          indexes: toNumber(sizeRow[2]) ?? 0,
        }
      : null,
  };
}

/** The columns in the first parentheses, such as `PRIMARY KEY (a, b)`. */
function columnsOf(definition: string): string[] {
  const inside = definition.match(/\(([^)]*)\)/)?.[1] ?? "";
  return inside
    .split(",")
    .map((name) =>
      name
        .trim()
        .replace(/^"(.*)"$/, "$1")
        .replaceAll('""', '"'),
    )
    .filter(Boolean);
}

export const PAGE_SIZE = 100;

/** A page of rows, in the order of the primary key if there is one. */
export function getRows(
  database: string,
  table: string,
  branch: string,
  orderBy: string[],
  page: number,
) {
  const order = orderBy.length > 0 ? ` ORDER BY ${orderBy.map(ident).join(", ")}` : "";
  const sql = `SELECT * FROM ${ident(table)}${order} LIMIT ${PAGE_SIZE} OFFSET ${page * PAGE_SIZE}`;
  return select(database, sql, branch);
}

function toNumber(cell: unknown): number | null {
  if (cell === null || cell === undefined) {
    return null;
  }
  const number = Number(cell);
  return Number.isFinite(number) ? number : null;
}

export function formatBytes(bytes: number | null): string {
  if (bytes === null) {
    return "";
  }
  const units = ["B", "KB", "MB", "GB", "TB"];
  let value = bytes;
  let unit = 0;
  while (value >= 1024 && unit < units.length - 1) {
    value /= 1024;
    unit++;
  }
  return `${unit === 0 ? value : value.toFixed(value < 10 ? 1 : 0)} ${units[unit]}`;
}

/** About how long, such as `8 s` or `3 min`. */
export function formatAge(seconds: number): string {
  if (seconds < 60) {
    return `${Math.floor(seconds)} s`;
  }
  return seconds < 3600 ? `${Math.floor(seconds / 60)} min` : `${Math.floor(seconds / 3600)} h`;
}
