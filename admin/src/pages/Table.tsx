import { Badge } from "@cloudflare/kumo/components/badge";
import { Button } from "@cloudflare/kumo/components/button";
import { Loader } from "@cloudflare/kumo/components/loader";
import { Tabs } from "@cloudflare/kumo/components/tabs";
import { Text } from "@cloudflare/kumo/components/text";
import { CaretLeftIcon, CaretRightIcon, CodeIcon } from "@phosphor-icons/react";
import { keepPreviousData, useQuery } from "@tanstack/react-query";
import { useState } from "react";
import { useParams } from "react-router";
import { useBranch } from "../branch";
import { formatBytes, getRows, getTable, ident, PAGE_SIZE, type TableDetails } from "../catalog";
import { Grid } from "../components/Results";
import { type Tab, type TableView, useWorkspace } from "../workspace";
import { useTables } from "./Tables";

/** One table, in a tab: its rows, or how it is made. */
export function TableTab({ tab }: { tab: Extract<Tab, { kind: "table" }> }) {
  const { name = "" } = useParams();
  const branch = useBranch();
  const dispatch = useWorkspace();
  const { table, view } = tab;
  const kind = useTables().data?.find((each) => each.name === table)?.kind ?? "table";
  const details = useQuery({
    queryKey: ["table", name, branch, table],
    queryFn: () => getTable(name, table, kind, branch),
  });

  return (
    <div className="flex h-full min-h-0 flex-col">
      <div className="flex shrink-0 flex-wrap items-center gap-3 border-kumo-hairline border-b px-4 py-2">
        <Tabs
          variant="segmented"
          size="sm"
          value={view}
          tabs={[
            { value: "data", label: "Data" },
            { value: "structure", label: "Structure" },
          ]}
          onValueChange={(value) =>
            dispatch({ type: "setView", id: tab.id, view: value as TableView })
          }
        />
        {kind === "view" && <Badge variant="neutral">view</Badge>}
        {details.data && (
          <Text variant="secondary" size="sm" as="span">
            {details.data.rows.toLocaleString()} rows
            {details.data.size && ` · ${formatBytes(details.data.size.total)}`}
          </Text>
        )}
        <Button
          size="sm"
          variant="ghost"
          icon={<CodeIcon />}
          className="ml-auto"
          onClick={() =>
            dispatch({ type: "newQuery", text: `SELECT * FROM ${ident(table)} LIMIT 100;` })
          }
        >
          Open in a query
        </Button>
      </div>
      <div className="min-h-0 flex-1 overflow-auto p-4">
        {details.isPending && <Loader />}
        {details.isError && <Text variant="error">{details.error.message}</Text>}
        {details.data &&
          (view === "data" ? (
            <Data table={table} details={details.data} />
          ) : (
            <Structure details={details.data} />
          ))}
      </div>
    </div>
  );
}

function Data({ table, details }: { table: string; details: TableDetails }) {
  const { name = "" } = useParams();
  const branch = useBranch();
  const [chosen, setPage] = useState(0);
  const pages = Math.max(1, Math.ceil(details.rows / PAGE_SIZE));
  // Rows that were deleted since.
  const page = Math.min(pages - 1, chosen);
  const orderBy = details.columns
    .filter((column) => column.primaryKey)
    .map((column) => column.name);
  const rows = useQuery({
    queryKey: ["rows", name, branch, table, page],
    queryFn: () => getRows(name, table, branch, orderBy, page),
    placeholderData: keepPreviousData,
  });
  const go = setPage;
  const first = details.rows === 0 ? 0 : page * PAGE_SIZE + 1;
  const last = Math.min(details.rows, (page + 1) * PAGE_SIZE);

  return (
    <div className="flex flex-col gap-2">
      {rows.isError && <Text variant="error">{rows.error.message}</Text>}
      {rows.data && <Grid result={rows.data} />}
      <div className="flex items-center gap-2">
        <Button
          size="sm"
          shape="square"
          aria-label="Previous page"
          icon={<CaretLeftIcon />}
          disabled={page === 0}
          onClick={() => go(page - 1)}
        />
        <Button
          size="sm"
          shape="square"
          aria-label="Next page"
          icon={<CaretRightIcon />}
          disabled={page + 1 >= pages}
          onClick={() => go(page + 1)}
        />
        <Text variant="secondary" size="sm" as="span">
          {first}–{last} of {details.rows.toLocaleString()}
          {orderBy.length > 0 ? `, by ${orderBy.join(", ")}` : ""}
        </Text>
        {rows.isFetching && <Loader size="sm" />}
      </div>
    </div>
  );
}

function Structure({ details }: { details: TableDetails }) {
  return (
    <div className="flex flex-col gap-6">
      <Section title="Columns">
        <SimpleTable
          head={["Name", "Type", "Null", "Default", ""]}
          rows={details.columns.map((column) => [
            <span key="n" className="font-mono">
              {column.name}
            </span>,
            <span key="t" className="font-mono text-kumo-subtle">
              {column.type}
            </span>,
            column.notNull ? "not null" : "",
            <span key="d" className="font-mono">
              {column.default ?? ""}
            </span>,
            <span key="k" className="flex gap-1">
              {column.primaryKey && <Badge variant="orange">primary key</Badge>}
              {column.references && <Reference target={column.references} />}
            </span>,
          ])}
        />
      </Section>
      <Section title="Indexes">
        <SimpleTable
          head={["Name", "", "Definition"]}
          rows={details.indexes.map((index) => [
            <span key="n" className="font-mono">
              {index.name}
            </span>,
            index.primary ? "primary" : index.unique ? "unique" : "",
            <span key="d" className="font-mono text-kumo-subtle">
              {index.definition}
            </span>,
          ])}
          empty="No indexes"
        />
      </Section>
      <Section title="Constraints">
        <SimpleTable
          head={["Name", "Kind", "Definition"]}
          rows={details.constraints.map((constraint) => [
            <span key="n" className="font-mono">
              {constraint.name}
            </span>,
            constraint.kind,
            <span key="d" className="font-mono text-kumo-subtle">
              {constraint.definition}
            </span>,
          ])}
          empty="No constraints"
        />
      </Section>
      {details.size && (
        <Text variant="secondary" size="sm">
          Rows {formatBytes(details.size.table)}, indexes {formatBytes(details.size.indexes)}
        </Text>
      )}
    </div>
  );
}

/** `users(id)`, which opens how that table is made. */
function Reference({ target }: { target: string }) {
  const dispatch = useWorkspace();
  const table = target.split("(")[0]?.replace(/^"(.*)"$/, "$1") ?? target;
  return (
    <button type="button" onClick={() => dispatch({ type: "openTable", table, view: "structure" })}>
      <Badge variant="blue">→ {target}</Badge>
    </button>
  );
}

function Section({ title, children }: { title: string; children: React.ReactNode }) {
  return (
    <div className="flex flex-col gap-2">
      <Text bold as="h4">
        {title}
      </Text>
      {children}
    </div>
  );
}

function SimpleTable({
  head,
  rows,
  empty = "",
}: {
  head: string[];
  rows: React.ReactNode[][];
  empty?: string;
}) {
  if (rows.length === 0) {
    return (
      <Text variant="secondary" size="sm">
        {empty}
      </Text>
    );
  }
  return (
    <div className="overflow-auto rounded-lg border border-kumo-hairline bg-kumo-base">
      <table className="min-w-full border-collapse">
        <thead className="bg-kumo-elevated">
          <tr>
            {head.map((label, i) => (
              // biome-ignore lint/suspicious/noArrayIndexKey: some are empty
              <th key={i} className="border-b border-kumo-hairline px-3 py-1.5 text-left">
                {label}
              </th>
            ))}
          </tr>
        </thead>
        <tbody>
          {rows.map((cells, r) => (
            // biome-ignore lint/suspicious/noArrayIndexKey: the rows are in a fixed order
            <tr key={r}>
              {cells.map((cell, c) => (
                // biome-ignore lint/suspicious/noArrayIndexKey: see above
                <td key={c} className="border-b border-kumo-hairline px-3 py-1.5 align-top">
                  {cell}
                </td>
              ))}
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}
