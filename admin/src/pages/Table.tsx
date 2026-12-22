import { Badge } from "@cloudflare/kumo/components/badge";
import { Button } from "@cloudflare/kumo/components/button";
import { Loader } from "@cloudflare/kumo/components/loader";
import { Tabs } from "@cloudflare/kumo/components/tabs";
import { Text } from "@cloudflare/kumo/components/text";
import { CaretLeftIcon, CaretRightIcon, CodeIcon } from "@phosphor-icons/react";
import { keepPreviousData, useQuery } from "@tanstack/react-query";
import { Link, useNavigate, useParams, useSearchParams } from "react-router";
import { formatBytes, getRows, getTable, ident, PAGE_SIZE, type TableDetails } from "../catalog";
import { Grid } from "../components/Results";
import { useBranch } from "./Database";
import { useTables } from "./Explorer";

/** One table: its rows, or how it is made. */
export function Table() {
  const { name = "", table = "" } = useParams();
  const branch = useBranch();
  const navigate = useNavigate();
  const [search, setSearch] = useSearchParams();
  const view = search.get("view") === "structure" ? "structure" : "data";
  const kind = useTables().data?.find((each) => each.name === table)?.kind ?? "table";
  const details = useQuery({
    queryKey: ["table", name, branch, table],
    queryFn: () => getTable(name, table, kind, branch),
  });

  const openInSql = () => {
    localStorage.setItem(`visaldb.sql.${name}`, `SELECT * FROM ${ident(table)} LIMIT 100;`);
    navigate({ pathname: `/databases/${encodeURIComponent(name)}/sql`, search: searchOf(branch) });
  };

  return (
    <div className="flex flex-col gap-4">
      <div className="flex flex-wrap items-center gap-3">
        <Text variant="heading" size="lg" as="h3">
          <span className="font-mono">{table}</span>
        </Text>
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
          onClick={openInSql}
        >
          Open in SQL
        </Button>
      </div>
      <Tabs
        variant="segmented"
        size="sm"
        value={view}
        tabs={[
          { value: "data", label: "Data" },
          { value: "structure", label: "Structure" },
        ]}
        onValueChange={(value) => {
          const next = new URLSearchParams(search);
          next.set("view", value);
          next.delete("page");
          setSearch(next);
        }}
      />
      {details.isPending && <Loader />}
      {details.isError && <Text variant="error">{details.error.message}</Text>}
      {details.data &&
        (view === "data" ? <Data details={details.data} /> : <Structure details={details.data} />)}
    </div>
  );
}

const searchOf = (branch: string) =>
  branch === "main" ? "" : `?branch=${encodeURIComponent(branch)}`;

function Data({ details }: { details: TableDetails }) {
  const { name = "", table = "" } = useParams();
  const branch = useBranch();
  const [search, setSearch] = useSearchParams();
  const pages = Math.max(1, Math.ceil(details.rows / PAGE_SIZE));
  // An old address, or rows that were deleted since.
  const page = Math.min(pages - 1, Math.max(0, Number(search.get("page") ?? 0) || 0));
  const orderBy = details.columns
    .filter((column) => column.primaryKey)
    .map((column) => column.name);
  const rows = useQuery({
    queryKey: ["rows", name, branch, table, page],
    queryFn: () => getRows(name, table, branch, orderBy, page),
    placeholderData: keepPreviousData,
  });
  const go = (to: number) => {
    const next = new URLSearchParams(search);
    next.set("page", String(to));
    setSearch(next);
  };
  const first = details.rows === 0 ? 0 : page * PAGE_SIZE + 1;
  const last = Math.min(details.rows, (page + 1) * PAGE_SIZE);

  return (
    <div className="flex flex-col gap-2">
      {rows.isError && <Text variant="error">{rows.error.message}</Text>}
      {rows.data && <Grid result={rows.data} className="max-h-[36rem]" />}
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

/** `users(id)`, as a link to the table. */
function Reference({ target }: { target: string }) {
  const { name = "" } = useParams();
  const branch = useBranch();
  const table = target.split("(")[0]?.replace(/^"(.*)"$/, "$1") ?? target;
  const to = `/databases/${encodeURIComponent(name)}/tables/${encodeURIComponent(table)}`;
  return (
    <Link
      to={{
        pathname: to,
        search: `${searchOf(branch)}${branch === "main" ? "?" : "&"}view=structure`,
      }}
    >
      <Badge variant="blue">→ {target}</Badge>
    </Link>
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
      <table className="min-w-full border-collapse text-sm">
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
