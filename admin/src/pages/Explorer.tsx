import { Input } from "@cloudflare/kumo/components/input";
import { Loader } from "@cloudflare/kumo/components/loader";
import { Text } from "@cloudflare/kumo/components/text";
import { EyeIcon, TableIcon } from "@phosphor-icons/react";
import { useQuery } from "@tanstack/react-query";
import { useState } from "react";
import { NavLink, Outlet, useParams } from "react-router";
import { formatBytes, getTables } from "../catalog";
import { useBranch } from "./Database";

export const tablesKey = (database: string, branch: string) => ["tables", database, branch];

export function useTables() {
  const { name = "" } = useParams();
  const branch = useBranch();
  return useQuery({
    queryKey: tablesKey(name, branch),
    queryFn: () => getTables(name, branch),
  });
}

/** The tables of a database on the left, and the one that is open on the right. */
export function Explorer() {
  const tables = useTables();
  const branch = useBranch();
  // Only the branch goes along: a page of rows is of the table that was open.
  const search = branch === "main" ? "" : `?branch=${encodeURIComponent(branch)}`;
  const [filter, setFilter] = useState("");
  const shown = (tables.data ?? []).filter((table) =>
    table.name.toLowerCase().includes(filter.toLowerCase()),
  );

  return (
    <div className="flex min-h-[32rem] gap-6">
      <aside className="flex w-64 shrink-0 flex-col gap-2">
        <Input
          aria-label="Find a table"
          size="sm"
          placeholder="Find a table"
          value={filter}
          onChange={(event) => setFilter(event.target.value)}
        />
        {tables.isPending && <Loader className="m-4" />}
        {tables.isError && <Text variant="error">{tables.error.message}</Text>}
        <nav className="flex flex-col">
          {shown.map((table) => (
            <NavLink
              key={table.name}
              to={{ pathname: encodeURIComponent(table.name), search }}
              className={({ isActive }) =>
                `flex items-center gap-2 rounded-md px-2 py-1.5 text-sm hover:bg-kumo-tint ${
                  isActive ? "bg-kumo-tint font-semibold" : ""
                }`
              }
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
            </NavLink>
          ))}
        </nav>
      </aside>
      <section className="min-w-0 flex-1">
        <Outlet />
      </section>
    </div>
  );
}
