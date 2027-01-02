// Every request carries X-VisalDB: the server refuses /api without it, so that pages of other
// sites cannot use the API through the browser.

export class ApiError extends Error {
  constructor(
    readonly status: number,
    message: string,
  ) {
    super(message);
  }
}

export async function api<T>(path: string, init: RequestInit = {}): Promise<T> {
  const headers = new Headers(init.headers);
  headers.set("X-VisalDB", "1");
  if (init.body !== undefined) {
    headers.set("Content-Type", "application/json");
  }
  const response = await fetch(`/api${path}`, { ...init, headers, credentials: "same-origin" });
  if (!response.ok) {
    let message = response.statusText;
    try {
      const body: { error?: string } = await response.json();
      message = body.error ?? message;
    } catch {
      // Not JSON, such as when the server is not running behind the dev proxy.
    }
    throw new ApiError(response.status, message);
  }
  // Some answers have no body, such as the 201 of a new database.
  const text = await response.text();
  return (text ? JSON.parse(text) : undefined) as T;
}

export const isUnauthorized = (error: unknown) => error instanceof ApiError && error.status === 401;

/** What to show of an error, which has no text when the server gave none. */
export const messageOf = (error: unknown) =>
  (error instanceof Error && error.message) || "Something went wrong. Try again.";

export type Me = {
  /** `null` when the server has no users. */
  user: string | null;
  /** May do everything, as everyone may when the server has no users. */
  admin: boolean;
  has_users: boolean;
  /** The user is in the config of the server, so only that changes the password. */
  in_config: boolean;
};

/** What a user may do in a database. A reader only reads. */
export type Level = "reader" | "editor";

export type Database = {
  name: string;
  /** Of whoever is logged in. */
  level: Level | "admin";
  /** How many PostgreSQL sessions use it now. */
  sessions: number;
  /** Everything in storage: all branches, and the history that is kept. `null` until the server
   * has listed it, soon after it started. */
  stored_bytes: number | null;
  /** Only in the log on the computer of the server, and not in storage yet. */
  waiting_bytes: number;
  /** How old the oldest change is that waits. */
  waiting_seconds: number | null;
  /** The last time that waiting changes went to storage since the server started, in
   * milliseconds since 1970. */
  last_flush: number | null;
  /** The earliest time to restore to, in milliseconds since 1970. */
  oldest_restore: number | null;
  /** Another server has opened it, so this one no longer serves it. */
  taken_over: boolean;
  /** Why storage does not work, and since when, in milliseconds since 1970. */
  problem: { reason: string; since: number } | null;
};

export const getMe = () => api<Me>("/me");

export const login = (user: string, password: string) =>
  api<{ user: string }>("/login", { method: "POST", body: JSON.stringify({ user, password }) });

export const logout = () => api<void>("/logout", { method: "POST" });

/** The password of who is logged in. This login stays, and the others of the user end. */
export const changePassword = (current: string, password: string) =>
  api<void>("/me/password", { method: "POST", body: JSON.stringify({ current, password }) });

export type Storage = "files" | "s3";

export type Databases = {
  storage: Storage;
  /** How far back a branch can start, or main be restored to. */
  retention_seconds: number;
  databases: Database[];
};

export const getDatabases = () => api<Databases>("/databases");

/** When the log of a database is written out: after this long, or once it is this large. */
export type Flush = { interval_seconds: number; size_bytes: number; limit_bytes: number };

/** How the server keeps its databases, as its config says. */
export type ServerInfo = {
  version: string;
  /** Where PostgreSQL clients connect, such as `127.0.0.1:5432`. */
  listen: string;
  tls: boolean;
  /** Whether clients and these pages need a login. */
  users: boolean;
  retention_seconds: number;
  /** Where the server keeps a setting that was changed here, for its next start. It counts over
   * the config, which the server never writes. */
  settings_file: string;
  /** The settings that are not as the config says, each with what the config says: bytes or
   * seconds, or `null` if it does not say. */
  changed: Partial<Record<Setting, number | null>>;
  storage:
    | { kind: "files"; path: string; flush: Flush }
    | {
        kind: "s3";
        bucket: string;
        prefix: string;
        region: string | null;
        endpoint: string | null;
        local_path: string;
        flush: Flush;
      };
};

export const getServer = () => api<ServerInfo>("/server");

/** The counts are since the server started. */
export type CacheUsage = { bytes: number; capacity: number; hits: number; misses: number };

/** What changes while the server runs, unlike `ServerInfo`. */
export type Usage = {
  memory_cache: CacheUsage;
  /** Only with S3. */
  disk_cache: CacheUsage | null;
  /** The disk that has the local log. */
  disk: { free: number; total: number } | null;
};

export const getUsage = () => api<Usage>("/usage");

/** The disk cache is only there with S3. */
export type Cache = "memory" | "disk";

/** What the server can change while it runs. */
export type Setting = `${Cache}_cache` | "flush_interval";

/** Changes a setting at once, to a text as the config has it: `1GB` for a cache, `30s` for the
 * flush interval. The server keeps it in its settings file. */
export const changeSetting = (setting: Setting, value: string) =>
  api<void>(`/settings/${setting}`, { method: "PUT", body: JSON.stringify({ value }) });

/** Back to what the config says for the setting, at once. */
export const resetSetting = (setting: Setting) =>
  api<void>(`/settings/${setting}`, { method: "DELETE" });

/** The start of a minute in milliseconds since 1970. The CPU and the memory are at their highest
 * in it, the rest is all of it. */
export type LoadMinute = [
  time: number,
  /** Of the CPU. */
  own: number,
  other: number,
  memory_own: number,
  memory_other: number,
  /** Of the memory cache. */
  hits: number,
  misses: number,
  /** Of PostgreSQL clients, and of what someone wrote in these pages. */
  queries: number,
  rows_read: number,
  rows_written: number,
  /** Of the disk cache, so what had to come from S3. */
  disk_misses: number,
];

export type Load = {
  /** In percent of all cores together. */
  cpu: { own: number; other: number };
  /** In bytes. The total is what the computer has. */
  memory: { own: number; other: number; total: number };
  /** At most the last day, without those in which the server did not run. */
  minutes: LoadMinute[];
};

/** `null` where the server cannot measure it, such as on macOS. */
export const getLoad = (since: number) => api<Load | null>(`/load?since=${since}`);

/** What the runs of a statement did together. */
export type StatementNumbers = {
  calls: number;
  /** Of all runs together. */
  seconds: number;
  /** Of the longest single run. */
  longest_seconds: number;
  rows_read: number;
  rows_written: number;
  rows_returned: number;
  /** Runs that ended with an error, were stopped, or took too long. */
  failures: number;
};

/** All runs of one shape of statement in one database: its text, with `?` for every constant. */
export type Statement = StatementNumbers & {
  database: string;
  statement: string;
  /** For each of the hours of `Insights`. */
  by_hour: [calls: number, seconds: number][];
};

export type Insights = {
  /** When each hour began, in milliseconds since 1970. The last one is not over. */
  hours: number[];
  /** How many statements there are, of which only the first are here. */
  count: number;
  /** Of all of them. */
  total: StatementNumbers;
  /** Of the statements that had to make room, in an hour with too many different ones. */
  other: StatementNumbers;
  statements: Statement[];
};

export type InsightsOrder = "time" | "calls" | "mean" | "longest" | "rows_read";

/** The statements that took the most, of PostgreSQL clients, agents and what someone wrote in
 * these pages. `hours` are the finished ones, besides the one that runs: at most 24. */
export const getInsights = (hours: number, order: InsightsOrder, limit: number) =>
  api<Insights>(`/insights?hours=${hours}&order=${order}&limit=${limit}`);

/** A PostgreSQL client that is connected. */
export type Connection = {
  /** As in `pg_stat_activity`. No other connection had it before. */
  pid: number;
  database: string;
  user: string;
  /** What the client calls itself, which can be empty. */
  application: string;
  address: string;
  state: "active" | "idle" | "idle in transaction" | "idle in transaction (aborted)";
  /** The start of the one that runs, or of the last one. */
  statement: string;
  connected_seconds: number;
  /** How long its transaction is open, if one is. */
  transaction_seconds: number | null;
  /** How long it is in this state. */
  state_seconds: number;
  /** Someone has ended it, and it goes once its statement is done. */
  ending: boolean;
};

export const getConnections = () => api<Connection[]>("/connections");

/** Stops the statement that it runs, and rolls back what it has open. */
export const endConnection = (pid: number) =>
  api<void>(`/connections/${pid}`, { method: "DELETE" });

/** Stops the statement that it runs, and nothing else. Fails if it runs none. */
export const cancelStatement = (pid: number) =>
  api<void>(`/connections/${pid}/cancel`, { method: "POST" });

/** The same as CREATE DATABASE. */
export const createDatabase = (name: string, sample?: string) =>
  api<void>("/databases", { method: "POST", body: JSON.stringify({ name, sample }) });

/** Data that a new database can start with. The server downloads it from GitHub. */
export type Sample = {
  id: string;
  title: string;
  description: string;
  tables: number;
  rows: number;
  bytes: number;
  license: string;
};

export const getSamples = () => api<Sample[]>("/samples");

/** The same as DROP DATABASE. Refused while sessions use it. */
export const dropDatabase = (name: string) =>
  api<void>(`/databases/${encodeURIComponent(name)}`, { method: "DELETE" });

/** How large a database is, as pg_database_size says. */
export const getDatabaseSize = async (database: string) => {
  const result = await select(database, "SELECT pg_database_size(current_database())");
  return Number(result.rows[0]?.[0] ?? 0);
};

export type Column = { name: string; type: string | null };

/** A cell: numbers that JavaScript holds exactly, and everything else as PostgreSQL shows it. */
export type Cell = string | number | boolean | null;

export type QueryResult = {
  command: string;
  columns: Column[];
  /** At most 1000; `row_count` says how many there were. */
  rows: Cell[][];
  row_count: number;
  truncated: boolean;
  changes: number;
};

export type QueryError = {
  /** The SQLSTATE of PostgreSQL, such as 42P01. */
  code: string;
  message: string;
  /** Which statement failed, from 0. Those after it did not run. */
  statement: number;
};

/** What a user may do, apart from being an admin. */
export type Grants = {
  admin: boolean;
  /** In every database, also in those that are created later. */
  all_databases: Level | null;
  /** The higher of this and `all_databases` counts. */
  databases: { name: string; level: Level }[];
};

export type Role = Grants & {
  name: string;
  /** Only the config can change it. */
  in_config: boolean;
  /** A program, such as an agent, can use the server as this user with a token. */
  has_token: boolean;
};

export const getRoles = () => api<Role[]>("/roles");

export const createRole = (name: string, password: string, grants: Grants) =>
  api<void>("/roles", { method: "POST", body: JSON.stringify({ name, password, ...grants }) });

/** Replaces everything that the user may do. Without a password, it stays. */
export const changeRole = (name: string, password: string | null, grants: Grants) =>
  api<void>(`/roles/${encodeURIComponent(name)}`, {
    method: "PUT",
    body: JSON.stringify({ password, ...grants }),
  });

/** Makes a user for a program, such as an agent, that only gets in with the token in the answer.
 * Without a database, the level is for all of them. */
export const createAgent = (name: string, database: string | null, level: Level | "admin") =>
  api<{ token: string }>("/agents", {
    method: "POST",
    body: JSON.stringify({ name, database, level }),
  });

/** Gives a user a token, in place of the one from before. It is only in this answer. */
export const newToken = (name: string) =>
  api<{ token: string }>(`/roles/${encodeURIComponent(name)}/token`, { method: "POST" });

export const dropToken = (name: string) =>
  api<void>(`/roles/${encodeURIComponent(name)}/token`, { method: "DELETE" });

export const dropRole = (name: string) =>
  api<void>(`/roles/${encodeURIComponent(name)}`, { method: "DELETE" });

/** What a trigger said with RAISE. */
export type Notice = {
  /** Such as NOTICE or WARNING. */
  severity: string;
  message: string;
  detail: string | null;
  hint: string | null;
};

export type QueryResponse = {
  results: QueryResult[];
  notices: Notice[];
  error: QueryError | null;
  /** A transaction was left open, and its changes are gone. */
  rolled_back: boolean;
};

/** `count` is for SQL that someone wrote: only that shows in the load, and not what these pages
 * ask for themselves. */
export const runQuery = (database: string, sql: string, branch?: string, count = false) =>
  api<QueryResponse>(`/databases/${encodeURIComponent(database)}/query`, {
    method: "POST",
    body: JSON.stringify({ sql, branch, count }),
  });

/** Runs SQL that is expected to work, and returns its first result. */
export async function select(database: string, sql: string, branch?: string) {
  const response = await runQuery(database, sql, branch);
  const result = response.results[0];
  if (response.error || !result) {
    throw new ApiError(400, response.error?.message ?? "no result");
  }
  return result;
}

export type Branch = { name: string; current: boolean };

export const getBranches = async (database: string): Promise<Branch[]> => {
  const result = await select(database, "SHOW BRANCHES");
  return result.rows.map(([name, current]) => ({ name: String(name), current: current === true }));
};

/** The columns of each table and view, for completion in the editor. */
export const getSchema = async (
  database: string,
  branch?: string,
): Promise<Record<string, string[]>> => {
  const result = await select(
    database,
    `SELECT c.relname, a.attname
       FROM pg_class c
       JOIN pg_namespace n ON n.oid = c.relnamespace
       JOIN pg_attribute a ON a.attrelid = c.oid
      WHERE n.nspname = 'public' AND c.relkind IN ('r', 'v')
        AND a.attnum > 0 AND NOT a.attisdropped
      ORDER BY c.relname, a.attnum`,
    branch,
  );
  const schema: Record<string, string[]> = {};
  for (const [table, column] of result.rows) {
    const columns = schema[String(table)] ?? [];
    columns.push(String(column));
    schema[String(table)] = columns;
  }
  return schema;
};
