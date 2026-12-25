import { Table, TableCell, TableFrame, TableHead, TableRow } from "@visaldb/design";
import type { Cell, QueryResponse, QueryResult } from "../api";
import { Notice } from "./Notice";
import { Status } from "./Status";

/** Each result of a run, then the error that stopped it. */
export function Results({ response, took }: { response: QueryResponse; took: number }) {
  const { results, notices, error, rolled_back } = response;
  return (
    <div className="flex flex-col gap-3">
      {results.map((result, index) => (
        // The results of one run do not change, so their order is their identity.
        // biome-ignore lint/suspicious/noArrayIndexKey: see above
        <ResultView key={index} result={result} index={index} several={results.length > 1} />
      ))}
      {notices.map((notice, index) => (
        // biome-ignore lint/suspicious/noArrayIndexKey: see above
        <p key={index} className="text-text-muted">
          {[`${notice.severity}: ${notice.message}`, notice.detail, notice.hint]
            .filter(Boolean)
            .join(" · ")}
        </p>
      ))}
      {error && (
        <Notice title={`${error.code}: ${error.message}`}>
          {(results.length > 0 || error.statement > 0) &&
            `In statement ${error.statement + 1}. The statements after it did not run.`}
        </Notice>
      )}
      {rolled_back && (
        <Notice kind="warning" title="The transaction was rolled back">
          Each run is a session of its own: end a transaction with COMMIT in the same run.
        </Notice>
      )}
      <p className="text-text-muted text-xs tabular-nums">{took} ms</p>
    </div>
  );
}

function ResultView({
  result,
  index,
  several,
}: {
  result: QueryResult;
  index: number;
  several: boolean;
}) {
  const heading = several ? `${index + 1}. ${result.command}` : result.command;
  if (result.columns.length === 0) {
    const changed = result.changes > 0 ? ` · ${result.changes} rows` : "";
    return (
      <Status kind="active">
        <span className="font-medium">{heading}</span>
        <span className="text-text-muted">done{changed}</span>
      </Status>
    );
  }
  return (
    <div className="flex flex-col gap-1.5">
      <div className="flex items-center gap-2">
        <span className="font-medium">{heading}</span>
        <span className="text-text-muted">
          {result.truncated
            ? `${result.row_count} rows, the first ${result.rows.length} shown`
            : `${result.row_count} ${result.row_count === 1 ? "row" : "rows"}`}
        </span>
      </div>
      {/* As wide as its columns, so that a narrow result is not a wide empty box. */}
      <TableFrame className="max-h-112 w-fit max-w-full overflow-auto">
        <Grid result={result} />
      </TableFrame>
    </div>
  );
}

/** The rows of a result, with the names and types of the columns above them. */
export function Grid({ result }: { result: QueryResult }) {
  return (
    <Table variant="grid">
      <thead>
        <tr>
          {result.columns.map((column, i) => (
            // biome-ignore lint/suspicious/noArrayIndexKey: names can repeat, as in SELECT 1, 1
            <TableHead key={i} numeric={isNumeric(column.type)}>
              {column.name}{" "}
              <span className="font-normal text-text-muted">{column.type?.toLowerCase()}</span>
            </TableHead>
          ))}
        </tr>
      </thead>
      <tbody>
        {result.rows.map((row, r) => (
          // biome-ignore lint/suspicious/noArrayIndexKey: rows of a result have no key
          <TableRow key={r}>
            {row.map((cell, c) => (
              // biome-ignore lint/suspicious/noArrayIndexKey: see above
              <CellView key={c} cell={cell} numeric={isNumeric(result.columns[c]?.type)} />
            ))}
          </TableRow>
        ))}
      </tbody>
    </Table>
  );
}

/** Numbers are aligned on the right, also those that come as text, such as large ones. */
const isNumeric = (type: string | null | undefined) =>
  /^(SMALLINT|INTEGER|BIGINT|REAL|DOUBLE|DECIMAL|NUMERIC)/.test(type ?? "");

function CellView({ cell, numeric }: { cell: Cell; numeric: boolean }) {
  if (cell === null) {
    return (
      <TableCell numeric={numeric} className="text-text-muted italic">
        null
      </TableCell>
    );
  }
  return (
    <TableCell
      numeric={numeric}
      className="max-w-128 overflow-hidden text-ellipsis whitespace-pre"
      title={String(cell)}
    >
      {String(cell)}
    </TableCell>
  );
}
