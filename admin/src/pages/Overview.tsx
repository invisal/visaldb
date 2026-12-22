import { Empty } from "@cloudflare/kumo/components/empty";
import { LayerCard } from "@cloudflare/kumo/components/layer-card";
import { Text } from "@cloudflare/kumo/components/text";
import { TableIcon } from "@phosphor-icons/react";
import { useQuery } from "@tanstack/react-query";
import { useParams } from "react-router";
import { select } from "../api";
import { formatBytes } from "../catalog";
import { useBranch } from "./Database";
import { useTables } from "./Explorer";

/** A database before a table is chosen: how large it is, and what it has. */
export function Overview() {
  const { name = "" } = useParams();
  const branch = useBranch();
  const tables = useTables();
  const size = useQuery({
    queryKey: ["size", name, branch],
    queryFn: async () => {
      const result = await select(name, "SELECT pg_database_size(current_database())", branch);
      return Number(result.rows[0]?.[0] ?? 0);
    },
  });
  const list = tables.data ?? [];

  if (tables.isSuccess && list.length === 0) {
    return (
      <Empty
        icon={<TableIcon size={32} />}
        title="No tables yet"
        description="CREATE TABLE in the SQL tab adds one."
      />
    );
  }
  const stats: [string, string][] = [
    ["Size", size.data === undefined ? "…" : formatBytes(size.data)],
    ["Tables", String(list.filter((table) => table.kind === "table").length)],
    ["Views", String(list.filter((table) => table.kind === "view").length)],
  ];
  return (
    <div className="flex flex-col gap-4">
      <div className="grid grid-cols-3 gap-4">
        {stats.map(([label, value]) => (
          <LayerCard key={label}>
            <LayerCard.Primary className="flex flex-col gap-1">
              <Text variant="secondary" size="sm">
                {label}
              </Text>
              <Text variant="heading" size="lg" as="span">
                {value}
              </Text>
            </LayerCard.Primary>
          </LayerCard>
        ))}
      </div>
      <Text variant="secondary" size="sm">
        Choose a table on the left to see its rows and how it is made.
      </Text>
    </div>
  );
}
