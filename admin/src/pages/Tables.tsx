import { Input } from "@cloudflare/kumo/components/input";
import { Loader } from "@cloudflare/kumo/components/loader";
import { Text } from "@cloudflare/kumo/components/text";
import { EyeIcon, TableIcon } from "@phosphor-icons/react";
import { useQuery } from "@tanstack/react-query";
import { useState } from "react";
import { useParams } from "react-router";
import { select } from "../api";
import { useBranch } from "../branch";
import { formatBytes, getTables } from "../catalog";
import { useWorkspace } from "../workspace";

export const tablesKey = (database: string, branch: string) => ["tables", database, branch];

export function useTables() {
  const { name = "" } = useParams();
  const branch = useBranch();
  return useQuery({
    queryKey: tablesKey(name, branch),
    queryFn: () => getTables(name, branch),
  });
}

/** The tables and views of the branch. One opens in a tab of its own, or the tab it has. */
export function TablesPanel({ active }: { active: string | null }) {
  const tables = useTables();
  const dispatch = useWorkspace();
  const [filter, setFilter] = useState("");
  const list = tables.data ?? [];
  const shown = list.filter((table) => table.name.toLowerCase().includes(filter.toLowerCase()));

  return (
    <div className="flex h-full flex-col">
      <div className="p-3">
        <Input
          aria-label="Find a table"
          size="sm"
          placeholder="Find a table"
          value={filter}
          onChange={(event) => setFilter(event.target.value)}
        />
      </div>
      {tables.isPending && <Loader className="m-4" />}
      {tables.isError && (
        <div className="px-4">
          <Text variant="error">{tables.error.message}</Text>
        </div>
      )}
      {tables.isSuccess && list.length === 0 && (
        <p className="px-4 text-kumo-subtle">No tables yet. CREATE TABLE in a query adds one.</p>
      )}
      <nav className="flex flex-col px-2 pb-2">
        {shown.map((table) => (
          <button
            key={table.name}
            type="button"
            aria-current={table.name === active ? "page" : undefined}
            onClick={() => dispatch({ type: "openTable", table: table.name })}
            className={`flex items-center gap-2 rounded-md px-2 py-1.5 text-left hover:bg-kumo-tint ${
              table.name === active ? "bg-kumo-tint font-medium" : ""
            }`}
          >
            {table.kind === "view" ? (
              <EyeIcon className="shrink-0 text-kumo-subtle" />
            ) : (
              <TableIcon className="shrink-0 text-kumo-subtle" />
            )}
            <span className="truncate font-mono">{table.name}</span>
            <span className="ml-auto shrink-0 text-kumo-subtle text-xs">
              {formatBytes(table.size)}
            </span>
          </button>
        ))}
      </nav>
      {tables.isSuccess && list.length > 0 && <Summary />}
    </div>
  );
}

/** How many tables and views, and how large the branch is. */
function Summary() {
  const { name = "" } = useParams();
  const branch = useBranch();
  const list = useTables().data ?? [];
  const size = useQuery({
    queryKey: ["size", name, branch],
    queryFn: async () => {
      const result = await select(name, "SELECT pg_database_size(current_database())", branch);
      return Number(result.rows[0]?.[0] ?? 0);
    },
  });
  const count = (kind: string) => list.filter((table) => table.kind === kind).length;
  const tables = count("table");
  const views = count("view");
  const parts = [
    `${tables} ${tables === 1 ? "table" : "tables"}`,
    ...(views > 0 ? [`${views} ${views === 1 ? "view" : "views"}`] : []),
    ...(size.data === undefined ? [] : [formatBytes(size.data)]),
  ];
  return (
    <div className="mt-auto border-kumo-hairline border-t px-4 py-2 text-kumo-subtle text-xs">
      {parts.join(" · ")}
    </div>
  );
}
