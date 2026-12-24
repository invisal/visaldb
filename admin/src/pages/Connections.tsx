import { Badge } from "@cloudflare/kumo/components/badge";
import { Banner } from "@cloudflare/kumo/components/banner";
import { Button } from "@cloudflare/kumo/components/button";
import { Empty } from "@cloudflare/kumo/components/empty";
import { LayerCard } from "@cloudflare/kumo/components/layer-card";
import { LayerDialog } from "@cloudflare/kumo/components/layer-dialog";
import { Loader } from "@cloudflare/kumo/components/loader";
import { Text } from "@cloudflare/kumo/components/text";
import { PlugsIcon, WarningIcon } from "@phosphor-icons/react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { Link, useSearchParams } from "react-router";
import { type Connection, cancelStatement, endConnection, getConnections } from "../api";
import { formatAge } from "../catalog";

const HEAD = "border-b border-kumo-hairline px-4 py-2 font-medium";
const CELL = "border-b border-kumo-hairline px-4 py-2 align-top";

/** Who is connected to the server, and what they do. `?database=` shows those of one. */
export function Connections() {
  const database = useSearchParams()[0].get("database");
  const connections = useQuery({
    queryKey: ["connections"],
    queryFn: getConnections,
    refetchInterval: 2000,
  });
  const queryClient = useQueryClient();
  const cancel = useMutation({
    mutationFn: cancelStatement,
    onSettled: () => queryClient.invalidateQueries({ queryKey: ["connections"] }),
  });
  const [ending, setEnding] = useState<Connection | null>(null);
  const shown = connections.data?.filter((each) => !database || each.database === database);

  return (
    <div className="flex flex-col gap-4 p-6">
      <div className="flex flex-wrap items-baseline gap-3">
        <Text variant="heading" size="lg" as="h2">
          Connections
        </Text>
        {database && (
          <span className="text-kumo-subtle">
            to <span className="font-mono">{database}</span> ·{" "}
            <Link to="/connections" className="text-kumo-link hover:underline">
              Show all
            </Link>
          </span>
        )}
      </div>
      {/* The list from before stays while the server does not answer, so this says so. */}
      {connections.isError && (
        <Banner
          variant="error"
          size="sm"
          icon={<WarningIcon weight="fill" />}
          description={connections.error.message}
        />
      )}
      {cancel.isError && (
        <Banner
          variant="error"
          size="sm"
          icon={<WarningIcon weight="fill" />}
          description={`Connection ${cancel.variables}: ${cancel.error.message}`}
        />
      )}
      <LayerCard className="overflow-x-auto p-0">
        {connections.isPending ? (
          <div className="flex justify-center p-8">
            <Loader />
          </div>
        ) : !shown?.length ? (
          <Empty
            icon={<PlugsIcon size={32} />}
            title="No connections"
            description="PostgreSQL clients show here while they are connected. These pages do not."
          />
        ) : (
          <table className="w-full border-collapse">
            <thead>
              <tr className="text-left text-kumo-subtle">
                <th className={HEAD}>PID</th>
                <th className={HEAD}>Client</th>
                <th className={HEAD}>Database</th>
                <th className={HEAD}>State</th>
                <th className={HEAD}>Statement</th>
                <th className={HEAD}>Connected</th>
                <th className={HEAD} />
              </tr>
            </thead>
            <tbody>
              {shown.map((each) => (
                <tr key={each.pid} className="hover:bg-kumo-tint">
                  <td className={`${CELL} font-mono tabular-nums`}>{each.pid}</td>
                  <td className={CELL}>
                    <div>{[each.user, each.application].filter(Boolean).join(" · ")}</div>
                    <div className="font-mono text-kumo-subtle text-xs">{each.address}</div>
                  </td>
                  <td className={`${CELL} font-mono`}>{each.database}</td>
                  <td className={`${CELL} whitespace-nowrap`}>
                    <State connection={each} />
                  </td>
                  <td className={`${CELL} w-full max-w-0`}>
                    <div
                      className={`truncate font-mono text-sm ${each.state === "active" ? "" : "text-kumo-subtle"}`}
                      title={each.statement}
                    >
                      {each.statement}
                    </div>
                  </td>
                  <td className={`${CELL} whitespace-nowrap tabular-nums`}>
                    {formatAge(each.connected_seconds)}
                  </td>
                  <td className={CELL}>
                    <div className="flex justify-end gap-2">
                      {each.state === "active" && !each.ending && (
                        <Button
                          size="sm"
                          variant="secondary"
                          title="Stop the statement and keep the connection"
                          loading={cancel.isPending && cancel.variables === each.pid}
                          onClick={() => cancel.mutate(each.pid)}
                        >
                          Cancel
                        </Button>
                      )}
                      <Button
                        size="sm"
                        variant="secondary"
                        disabled={each.ending}
                        onClick={() => setEnding(each)}
                      >
                        {each.ending ? "Ending" : "End"}
                      </Button>
                    </div>
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        )}
      </LayerCard>
      {ending && <EndConnection connection={ending} onDone={() => setEnding(null)} />}
    </div>
  );
}

function State({ connection }: { connection: Connection }) {
  const { state, state_seconds, transaction_seconds } = connection;
  const variant = state === "active" ? "success" : state === "idle" ? "neutral" : "warning";
  return (
    <div className="flex flex-col gap-1">
      <span>
        <Badge variant={variant} appearance="dot">
          {state}
        </Badge>{" "}
        <span className="text-kumo-subtle tabular-nums">{formatAge(state_seconds)}</span>
      </span>
      {transaction_seconds !== null && state !== "active" && (
        <span className="text-kumo-subtle text-xs tabular-nums">
          transaction open for {formatAge(transaction_seconds)}
        </span>
      )}
    </div>
  );
}

function EndConnection({ connection, onDone }: { connection: Connection; onDone: () => void }) {
  const queryClient = useQueryClient();
  const end = useMutation({
    mutationFn: () => endConnection(connection.pid),
    onSuccess: onDone,
    // Also when it had ended already.
    onSettled: () => queryClient.invalidateQueries({ queryKey: ["connections"] }),
  });

  return (
    <LayerDialog.Alert
      open
      onOpenChange={(open) => !open && onDone()}
      dismissDisabled={end.isPending}
    >
      <LayerDialog.Content>
        <LayerDialog.Title>End connection {connection.pid}?</LayerDialog.Title>
        <LayerDialog.Description>
          The statement that it runs is stopped, and what its open transaction changed is rolled
          back. The client can connect again.
        </LayerDialog.Description>
        <LayerDialog.Body>
          {end.isError && (
            <Banner
              variant="error"
              size="sm"
              icon={<WarningIcon weight="fill" />}
              description={end.error.message}
            />
          )}
        </LayerDialog.Body>
        <LayerDialog.Actions>
          <LayerDialog.Action
            variant="destructive"
            loading={end.isPending}
            onClick={() => end.mutate()}
          >
            End connection
          </LayerDialog.Action>
        </LayerDialog.Actions>
      </LayerDialog.Content>
    </LayerDialog.Alert>
  );
}
