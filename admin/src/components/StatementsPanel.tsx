import { ArrowDown16Regular } from "@fluentui/react-icons";
import { keepPreviousData, useQuery } from "@tanstack/react-query";
import { Button, Table, TableCell, TableHead, TableRow } from "@visaldb/design";
import { useState } from "react";
import { getInsights, type Insights, type InsightsOrder, type Statement } from "../api";
import { Notice } from "./Notice";
import { Segmented } from "./Segmented";

/** The finished hours, besides the one that runs. */
const RANGES = [
  { value: "1", label: "1 hour" },
  { value: "6", label: "6 hours" },
  { value: "24", label: "24 hours" },
] as const;

const COLUMNS: { order: InsightsOrder; label: string; title: string }[] = [
  { order: "calls", label: "Calls", title: "How often it ran" },
  { order: "time", label: "Total time", title: "The time of all its runs together" },
  { order: "mean", label: "Mean", title: "The time of one run, on average" },
  { order: "longest", label: "Longest", title: "The time of its longest run" },
  { order: "rows_read", label: "Rows read", title: "The rows that one run read, on average" },
];

const FEW = 10;
const MANY = 100;

const compact = new Intl.NumberFormat("en", { notation: "compact", maximumFractionDigits: 1 });
const clock = new Intl.DateTimeFormat(undefined, { hour: "numeric", minute: "2-digit" });
const day = new Intl.DateTimeFormat(undefined, {
  weekday: "short",
  hour: "numeric",
  minute: "2-digit",
});

/** Such as `340 µs`, `12 ms`, `1.4 s` or `3.2 min`. */
export function formatTime(seconds: number) {
  const digits = (value: number) => (value < 10 ? value.toFixed(1) : Math.round(value));
  if (seconds < 0.001) {
    return `${Math.round(seconds * 1e6)} µs`;
  }
  if (seconds < 1) {
    return `${digits(seconds * 1000)} ms`;
  }
  if (seconds < 60) {
    return `${digits(seconds)} s`;
  }
  return seconds < 3600 ? `${digits(seconds / 60)} min` : `${digits(seconds / 3600)} h`;
}

/**
 * Which statements the server spends its time on: all runs of one shape together, where every
 * constant is a `?`. The server keeps a day of it, and starts again when it does.
 */
export function StatementsPanel() {
  const [range, setRange] = useState<(typeof RANGES)[number]["value"]>("1");
  const [order, setOrder] = useState<InsightsOrder>("time");
  const [limit, setLimit] = useState(FEW);
  const insights = useQuery({
    queryKey: ["insights", range, order, limit],
    queryFn: () => getInsights(Number(range), order, limit),
    // The rows from before stay while those of another order are on their way.
    placeholderData: keepPreviousData,
    refetchInterval: 10_000,
  });
  const { data } = insights;
  // A chart of two hours says nothing.
  const charted = data !== undefined && data.hours.length > 2;
  return (
    <div className="overflow-hidden rounded-lg border border-line-strong shadow-xs">
      <div className="flex flex-wrap items-center gap-x-3 gap-y-1 border-line border-b px-4 py-2">
        <h2 className="font-medium">Statements</h2>
        {data && (
          <span className="text-text-muted">
            since {(data.hours.length > 12 ? day : clock).format(data.hours[0])}
          </span>
        )}
        <Segmented
          label="Range"
          options={RANGES}
          value={range}
          onChange={setRange}
          className="ml-auto"
        />
      </div>
      {insights.isError && (
        <div className="p-3">
          <Notice>{insights.error.message}</Notice>
        </div>
      )}
      {data && (
        <div className="overflow-x-auto">
          <Table className="min-w-4xl">
            <thead>
              <tr>
                <TableHead>Database</TableHead>
                <TableHead>Statement</TableHead>
                {COLUMNS.map((column) => (
                  <TableHead
                    key={column.order}
                    numeric
                    aria-sort={order === column.order ? "descending" : undefined}
                  >
                    <button
                      type="button"
                      title={`${column.title}. Sort by it.`}
                      onClick={() => setOrder(column.order)}
                      className="inline-flex items-center gap-1 hover:text-text focus-visible:outline-2 focus-visible:outline-accent"
                    >
                      {order === column.order && <ArrowDown16Regular aria-hidden="true" />}
                      {column.label}
                    </button>
                  </TableHead>
                ))}
                {charted && <TableHead>Time in each hour</TableHead>}
              </tr>
            </thead>
            <tbody>
              {data.statements.map((each) => (
                <Row
                  key={`${each.database} ${each.statement}`}
                  statement={each}
                  insights={data}
                  charted={charted}
                />
              ))}
              {data.statements.length === 0 && (
                <TableRow>
                  <TableCell colSpan={8} className="whitespace-normal text-text-muted">
                    No statements ran in this time. Those of PostgreSQL clients and agents are
                    counted, and what someone runs in the SQL editor.
                  </TableCell>
                </TableRow>
              )}
            </tbody>
          </Table>
        </div>
      )}
      {data && data.count > 0 && (
        <div className="flex flex-wrap items-center gap-x-6 gap-y-1 border-line border-t px-4 py-2">
          <span className="text-text-muted">
            {data.statements.length < data.count
              ? `${data.statements.length} of ${compact.format(data.count)} statements`
              : `${data.count} ${data.count === 1 ? "statement" : "statements"}`}
            , with ? for every constant
          </span>
          {data.other.calls > 0 && (
            <span
              className="text-text-muted"
              title="An hour keeps 1792 different statements. With more, those that took the least time are counted together."
            >
              {compact.format(data.other.calls)} calls of others, {formatTime(data.other.seconds)}
            </span>
          )}
          {data.count > FEW && (
            <Button
              size="sm"
              className="ml-auto"
              onClick={() => setLimit(limit === FEW ? MANY : FEW)}
            >
              {limit === FEW ? `Show ${Math.min(MANY, data.count)}` : `Show ${FEW}`}
            </Button>
          )}
        </div>
      )}
    </div>
  );
}

function Row({
  statement,
  insights,
  charted,
}: {
  statement: Statement;
  insights: Insights;
  charted: boolean;
}) {
  const { calls, seconds, longest_seconds, rows_read, rows_returned, failures } = statement;
  const share = insights.total.seconds > 0 ? (seconds / insights.total.seconds) * 100 : 0;
  const read = rows_read / calls;
  // Many rows read for few that come back is often a missing index.
  const wasted = rows_read >= 1000 * calls && rows_read >= 100 * Math.max(rows_returned, calls);
  return (
    <TableRow>
      <TableCell className="max-w-48 truncate text-text-muted" title={statement.database}>
        {statement.database}
      </TableCell>
      {/* Takes the room that is left, and no more. */}
      <TableCell className="w-full max-w-0">
        <div className="truncate font-mono text-[13px]" title={statement.statement}>
          {statement.statement}
        </div>
      </TableCell>
      <TableCell numeric className="whitespace-nowrap">
        {failures > 0 && (
          <span className="mr-2 text-danger-text text-xs">{compact.format(failures)} failed</span>
        )}
        {compact.format(calls)}
      </TableCell>
      <TableCell numeric className="whitespace-nowrap">
        <span className="mr-2 text-text-muted text-xs" title="Of the time of all statements">
          {share > 0 && share < 1 ? "<1" : Math.round(share)}%
        </span>
        {formatTime(seconds)}
      </TableCell>
      <TableCell numeric className="whitespace-nowrap">
        {formatTime(seconds / calls)}
      </TableCell>
      <TableCell numeric className="whitespace-nowrap">
        {formatTime(longest_seconds)}
      </TableCell>
      <TableCell numeric className="whitespace-nowrap">
        {wasted && (
          <span
            className="mr-2 text-text-muted text-xs"
            title="It reads many rows for the few that it returns. An index may help: EXPLAIN shows how it finds its rows."
          >
            returns {compact.format(Math.round(rows_returned / calls))}
          </span>
        )}
        {compact.format(Math.round(read))}
      </TableCell>
      {charted && (
        <TableCell>
          <Hours hours={insights.hours} byHour={statement.by_hour} />
        </TableCell>
      )}
    </TableRow>
  );
}

/** The time of all runs in each hour, the highest as a full column. */
function Hours({ hours, byHour }: { hours: number[]; byHour: Statement["by_hour"] }) {
  const most = Math.max(...byHour.map(([, seconds]) => seconds));
  return (
    <div
      role="img"
      aria-label={`Time in each of the last ${hours.length} hours, at most ${formatTime(most)}`}
      className="flex h-5 w-max items-end gap-px"
    >
      {byHour.map(([calls, seconds], index) => (
        <div
          key={hours[index]}
          title={`${clock.format(hours[index])}: ${compact.format(calls)} calls, ${formatTime(seconds)}`}
          // The whole height can be pointed at, also where the column is low or empty.
          className="flex h-full w-1.5 items-end hover:bg-text/7"
        >
          <div
            className="w-full rounded-t-[1px] bg-accent"
            style={{ height: seconds > 0 ? `${Math.max(6, (seconds / most) * 100)}%` : 0 }}
          />
        </div>
      ))}
    </div>
  );
}
