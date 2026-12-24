import { Badge } from "@cloudflare/kumo/components/badge";
import { Banner } from "@cloudflare/kumo/components/banner";
import { Text } from "@cloudflare/kumo/components/text";
import { WarningIcon } from "@phosphor-icons/react";
import type { Cell, QueryResponse, QueryResult } from "../api";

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
        <Text key={index} variant="secondary" size="sm">
          {[`${notice.severity}: ${notice.message}`, notice.detail, notice.hint]
            .filter(Boolean)
            .join(" · ")}
        </Text>
      ))}
      {error && (
        <Banner
          variant="error"
          icon={<WarningIcon weight="fill" />}
          title={`${error.code}: ${error.message}`}
          description={
            results.length > 0 || error.statement > 0
              ? `In statement ${error.statement + 1}. The statements after it did not run.`
              : undefined
          }
        />
      )}
      {rolled_back && (
        <Banner
          variant="alert"
          icon={<WarningIcon weight="fill" />}
          title="The transaction was rolled back"
          description="Each run is a session of its own: end a transaction with COMMIT in the same run."
        />
      )}
      <Text variant="secondary" size="xs">
        {took} ms
      </Text>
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
      <div className="flex items-center gap-2">
        <Badge variant="success" appearance="dot">
          {heading}
        </Badge>
        <Text variant="secondary" size="sm" as="span">
          done{changed}
        </Text>
      </div>
    );
  }
  return (
    <div className="flex flex-col gap-1">
      <div className="flex items-center gap-2">
        <Text bold size="sm" as="span">
          {heading}
        </Text>
        <Text variant="secondary" size="sm" as="span">
          {result.truncated
            ? `${result.row_count} rows, the first ${result.rows.length} shown`
            : `${result.row_count} ${result.row_count === 1 ? "row" : "rows"}`}
        </Text>
      </div>
      <Grid result={result} className="max-h-[28rem]" />
    </div>
  );
}

/** The rows of a result, with the names and types of the columns above them. */
export function Grid({ result, className = "" }: { result: QueryResult; className?: string }) {
  return (
    <div
      className={`overflow-auto rounded-lg border border-kumo-hairline bg-kumo-base ${className}`}
    >
      <table className="min-w-full border-collapse font-mono text-[13px]">
        <thead className="sticky top-0 bg-kumo-elevated">
          <tr>
            {result.columns.map((column, i) => (
              // biome-ignore lint/suspicious/noArrayIndexKey: names can repeat, as in SELECT 1, 1
              <th key={i} className="border-b border-kumo-hairline px-3 py-1.5 text-left">
                <div className="font-semibold">{column.name}</div>
                <div className="font-normal text-kumo-subtle text-xs">{column.type ?? ""}</div>
              </th>
            ))}
          </tr>
        </thead>
        <tbody>
          {result.rows.map((row, r) => (
            // biome-ignore lint/suspicious/noArrayIndexKey: rows of a result have no key
            <tr key={r} className="hover:bg-kumo-tint">
              {row.map((cell, c) => (
                // biome-ignore lint/suspicious/noArrayIndexKey: see above
                <CellView key={c} cell={cell} isNumber={isNumeric(result.columns[c]?.type)} />
              ))}
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}

/** Numbers are aligned on the right, also those that come as text, such as large ones. */
const isNumeric = (type: string | null | undefined) =>
  /^(SMALLINT|INTEGER|BIGINT|REAL|DOUBLE|DECIMAL|NUMERIC)/.test(type ?? "");

function CellView({ cell, isNumber }: { cell: Cell; isNumber: boolean }) {
  const base = "border-b border-kumo-hairline px-3 py-1 whitespace-pre max-w-[32rem] truncate";
  if (cell === null) {
    return <td className={`${base} text-kumo-subtle italic`}>NULL</td>;
  }
  return (
    <td className={`${base} ${isNumber ? "text-right" : ""}`} title={String(cell)}>
      {String(cell)}
    </td>
  );
}
