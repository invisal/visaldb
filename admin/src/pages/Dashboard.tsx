import { Badge } from "@cloudflare/kumo/components/badge";
import { Empty } from "@cloudflare/kumo/components/empty";
import { LayerCard } from "@cloudflare/kumo/components/layer-card";
import { Loader } from "@cloudflare/kumo/components/loader";
import { Table } from "@cloudflare/kumo/components/table";
import { Text } from "@cloudflare/kumo/components/text";
import { DatabaseIcon } from "@phosphor-icons/react";
import { useQuery } from "@tanstack/react-query";
import { Link } from "react-router";
import { getDatabases } from "../api";

/** The overview after login: the databases of the server. */
export function Dashboard() {
  const databases = useQuery({
    queryKey: ["databases"],
    queryFn: () => getDatabases().then((body) => body.databases),
    refetchInterval: 5000,
  });

  return (
    <div className="flex flex-col gap-4">
      <Text variant="heading" size="lg" as="h2">
        Databases
      </Text>
      <LayerCard className="p-0">
        {databases.isPending ? (
          <div className="flex justify-center p-8">
            <Loader />
          </div>
        ) : databases.isError ? (
          <div className="p-6">
            <Text variant="error">{databases.error.message}</Text>
          </div>
        ) : databases.data.length === 0 ? (
          <Empty
            icon={<DatabaseIcon size={32} />}
            title="No databases"
            description="CREATE DATABASE in a PostgreSQL client adds one."
          />
        ) : (
          <Table>
            <Table.Header>
              <Table.Row>
                <Table.Head>Name</Table.Head>
                <Table.Head>Sessions</Table.Head>
              </Table.Row>
            </Table.Header>
            <Table.Body>
              {databases.data.map((database) => (
                <Table.Row key={database.name}>
                  <Table.Cell>
                    <Link
                      to={`/databases/${encodeURIComponent(database.name)}`}
                      className="font-mono text-kumo-link hover:underline"
                    >
                      {database.name}
                    </Link>
                  </Table.Cell>
                  <Table.Cell>
                    {database.sessions > 0 ? (
                      <Badge variant="success" appearance="dot">
                        {database.sessions} open
                      </Badge>
                    ) : (
                      <Badge variant="neutral" appearance="dot">
                        idle
                      </Badge>
                    )}
                  </Table.Cell>
                </Table.Row>
              ))}
            </Table.Body>
          </Table>
        )}
      </LayerCard>
    </div>
  );
}
