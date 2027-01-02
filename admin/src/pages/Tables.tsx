import { useQuery } from "@tanstack/react-query";
import {
  SearchInput,
  SidebarItem,
  SidebarScroll,
  SidebarSkeleton,
  useSidebar,
} from "@visaldb/design";
import { useState } from "react";
import { useParams } from "react-router";
import { select } from "../api";
import { useBranch } from "../branch";
import { formatBytes, getTables, KIND_NAMES, type TableKind } from "../catalog";
import { TableIcon } from "../components/TableIcon";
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
  const { small, setOpen } = useSidebar();
  const [filter, setFilter] = useState("");
  const list = tables.data ?? [];
  const shown = list.filter((table) =>
    table.name.toLowerCase().includes(filter.trim().toLowerCase()),
  );
  const open = (table: string) => {
    dispatch({ type: "openTable", table });
    // The drawer only closes by itself for links.
    if (small) {
      setOpen(false);
    }
  };

  return (
    <>
      <SearchInput
        aria-label="Find a table"
        placeholder="Find a table"
        value={filter}
        onChange={(event) => setFilter(event.target.value)}
        onKeyDown={(event) => {
          if (event.key === "Enter" && shown[0]) {
            open(shown[0].name);
          } else if (event.key === "Escape") {
            setFilter("");
          }
        }}
      />
      {tables.isPending && <SidebarSkeleton />}
      {tables.isError && (
        <p role="alert" className="break-words px-2 text-danger-text">
          {tables.error.message}
        </p>
      )}
      {tables.isSuccess && list.length === 0 && (
        <p className="px-2 text-text-muted">No tables yet. CREATE TABLE in a query adds one.</p>
      )}
      {list.length > 0 && shown.length === 0 && (
        <p className="px-2 text-text-muted">Nothing matches “{filter}”.</p>
      )}
      {shown.length > 0 && (
        <SidebarScroll>
          <nav aria-label="Tables" className="flex flex-col gap-0.5">
            {shown.map((table) => (
              <SidebarItem
                key={table.name}
                render={<button type="button" />}
                className="w-full text-left"
                title={
                  table.kind === "table"
                    ? table.name
                    : `${table.name} (${KIND_NAMES[table.kind][0]})`
                }
                icon={<TableIcon kind={table.kind} look="regular" />}
                activeIcon={<TableIcon kind={table.kind} look="filled" />}
                label={table.name}
                trailing={formatBytes(table.size)}
                active={table.name === active}
                onClick={() => open(table.name)}
              />
            ))}
          </nav>
        </SidebarScroll>
      )}
      {list.length > 0 && <Summary />}
    </>
  );
}

/** How many there are of each kind, and how large the branch is. */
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
  const kinds = Object.entries(KIND_NAMES) as [TableKind, [string, string]][];
  const parts = [
    ...kinds.flatMap(([kind, [one, many]]) => {
      const count = list.filter((table) => table.kind === kind).length;
      return count > 0 ? [`${count} ${count === 1 ? one : many}`] : [];
    }),
    ...(size.data === undefined ? [] : [formatBytes(size.data)]),
  ];
  return <p className="mt-auto px-2 text-text-muted text-xs">{parts.join(" · ")}</p>;
}
