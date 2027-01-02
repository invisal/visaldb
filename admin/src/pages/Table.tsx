import { Code16Regular } from "@fluentui/react-icons";
import { useQuery } from "@tanstack/react-query";
import {
  Button,
  LayoutBody,
  LayoutHeader,
  Table,
  TableCell,
  TableFrame,
  TableHead,
  TableRow,
} from "@visaldb/design";
import { type ReactNode, useState } from "react";
import { useParams } from "react-router";
import { useBranch } from "../branch";
import { formatBytes, getTable, ident, KIND_NAMES, type TableDetails } from "../catalog";
import { Loading } from "../components/Loading";
import { Notice } from "../components/Notice";
import { Segmented } from "../components/Segmented";
import { NOTHING } from "../staging";
import { type Tab, useWorkspace } from "../workspace";
import { TableData } from "./TableData";
import { useTables } from "./Tables";

const VIEWS = [
  { value: "data", label: "Data" },
  { value: "structure", label: "Structure" },
] as const;

/** One table, in a tab: its rows, or how it is made. */
export function TableTab({ tab }: { tab: Extract<Tab, { kind: "table" }> }) {
  const { name = "" } = useParams();
  const branch = useBranch();
  const dispatch = useWorkspace();
  const { table, view } = tab;
  // Changes to rows that are not saved yet.
  const [staged, setStaged] = useState(NOTHING);
  const kind = useTables().data?.find((each) => each.name === table)?.kind ?? "table";
  const details = useQuery({
    queryKey: ["table", name, branch, table],
    queryFn: () => getTable(name, table, kind, branch),
  });

  const header = (actions?: ReactNode) => (
    <LayoutHeader>
      <Segmented
        label="View"
        options={VIEWS}
        value={view}
        onChange={(value) => dispatch({ type: "setView", id: tab.id, view: value })}
      />
      {kind !== "table" && <Tag>{KIND_NAMES[kind][0]}</Tag>}
      {details.data && (
        <span className="truncate text-text-muted text-xs">
          {details.data.rows.toLocaleString()} rows
          {details.data.size && ` · ${formatBytes(details.data.size.total)}`}
        </span>
      )}
      <div className="ml-auto flex shrink-0 items-center gap-1">
        {actions}
        <Button
          size="sm"
          variant="ghost"
          onClick={() =>
            dispatch({ type: "newQuery", text: `SELECT * FROM ${ident(table)} LIMIT 100;` })
          }
        >
          <Code16Regular />
          Open in a query
        </Button>
      </div>
    </LayoutHeader>
  );

  return (
    <>
      {details.data ? (
        view === "data" ? (
          <TableData
            table={table}
            kind={kind}
            details={details.data}
            header={header}
            staged={staged}
            setStaged={setStaged}
          />
        ) : (
          <>
            {header()}
            <Structure details={details.data} />
          </>
        )
      ) : (
        <>
          {header()}
          <LayoutBody className="p-4">
            {details.isPending && <Loading />}
            {details.isError && <Notice>{details.error.message}</Notice>}
          </LayoutBody>
        </>
      )}
    </>
  );
}

function Structure({ details }: { details: TableDetails }) {
  return (
    <LayoutBody className="flex flex-col gap-6 p-4">
      <Section title="Columns">
        <SimpleTable
          head={["Name", "Type", "Null", "Default", ""]}
          rows={details.columns.map((column) => [
            <span key="n" className="font-mono text-[13px]">
              {column.name}
            </span>,
            <span key="t" className="font-mono text-[13px] text-text-muted">
              {column.type}
            </span>,
            column.notNull ? "not null" : "",
            <span key="d" className="font-mono text-[13px]">
              {column.default ?? ""}
            </span>,
            <span key="k" className="flex items-center gap-2">
              {column.primaryKey && <Tag>primary key</Tag>}
              {column.references && <Reference target={column.references} />}
            </span>,
          ])}
        />
      </Section>
      <Section title="Indexes">
        <SimpleTable
          head={["Name", "", "Definition"]}
          rows={details.indexes.map((index) => [
            <span key="n" className="font-mono text-[13px]">
              {index.name}
            </span>,
            index.primary ? "primary" : index.unique ? "unique" : "",
            <span key="d" className="font-mono text-[13px] text-text-muted">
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
            <span key="n" className="font-mono text-[13px]">
              {constraint.name}
            </span>,
            constraint.kind,
            <span key="d" className="font-mono text-[13px] text-text-muted">
              {constraint.definition}
            </span>,
          ])}
          empty="No constraints"
        />
      </Section>
      {details.size && (
        <p className="text-text-muted">
          Rows {formatBytes(details.size.table)}, indexes {formatBytes(details.size.indexes)}
        </p>
      )}
    </LayoutBody>
  );
}

/** `users(id)`, which opens how that table is made. */
function Reference({ target }: { target: string }) {
  const dispatch = useWorkspace();
  const table = target.split("(")[0]?.replace(/^"(.*)"$/, "$1") ?? target;
  return (
    <button
      type="button"
      className="rounded-sm text-accent hover:underline focus-visible:outline-2 focus-visible:outline-accent"
      onClick={() => dispatch({ type: "openTable", table, view: "structure" })}
    >
      → {target}
    </button>
  );
}

function Tag({ children }: { children: ReactNode }) {
  return <span className="rounded-sm bg-text/7 px-1.5 py-0.5 text-xs">{children}</span>;
}

function Section({ title, children }: { title: string; children: ReactNode }) {
  return (
    <section className="flex flex-col gap-2">
      <h2 className="font-medium">{title}</h2>
      {children}
    </section>
  );
}

function SimpleTable({
  head,
  rows,
  empty = "",
}: {
  head: string[];
  rows: ReactNode[][];
  empty?: string;
}) {
  if (rows.length === 0) {
    return <p className="text-text-muted">{empty}</p>;
  }
  return (
    <TableFrame>
      <Table>
        <thead>
          <tr>
            {head.map((label, i) => (
              // biome-ignore lint/suspicious/noArrayIndexKey: some are empty
              <TableHead key={i}>{label}</TableHead>
            ))}
          </tr>
        </thead>
        <tbody>
          {rows.map((cells, r) => (
            // biome-ignore lint/suspicious/noArrayIndexKey: the rows are in a fixed order
            <TableRow key={r}>
              {cells.map((cell, c) => (
                // biome-ignore lint/suspicious/noArrayIndexKey: see above
                <TableCell key={c}>{cell}</TableCell>
              ))}
            </TableRow>
          ))}
        </tbody>
      </Table>
    </TableFrame>
  );
}
