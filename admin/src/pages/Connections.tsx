import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import {
  Button,
  confirm,
  LayoutBody,
  LayoutContent,
  Table,
  TableCell,
  TableFrame,
  TableHead,
  TableRow,
  toast,
} from "@visaldb/design";
import { Link, useSearchParams } from "react-router";
import { type Connection, cancelStatement, endConnection, getConnections } from "../api";
import { formatAge } from "../catalog";
import { Loading } from "../components/Loading";
import { Notice } from "../components/Notice";
import { Status } from "../components/Status";
import { MainSidebar, PageHeader } from "../Layout";

/** Two lines fit in a row, so everything starts at the top. */
const CELL = "py-2 align-top";

/** Who is connected to the server, and what they do. `?database=` shows those of one. */
export function Connections() {
  const database = useSearchParams()[0].get("database");
  const connections = useQuery({
    queryKey: ["connections"],
    queryFn: getConnections,
    refetchInterval: 2000,
  });
  const queryClient = useQueryClient();
  // Also when it had ended already.
  const onSettled = () => queryClient.invalidateQueries({ queryKey: ["connections"] });
  const onError = (error: Error, pid: number) => toast.error(`Connection ${pid}: ${error.message}`);
  const cancel = useMutation({ mutationFn: cancelStatement, onSettled, onError });
  const end = useMutation({ mutationFn: endConnection, onSettled, onError });
  const askToEnd = async ({ pid }: Connection) => {
    const yes = await confirm({
      title: `End connection ${pid}?`,
      description:
        "The statement that it runs is stopped, and what its open transaction changed is rolled back. The client can connect again.",
      action: "End connection",
      danger: true,
    });
    if (yes) {
      end.mutate(pid);
    }
  };
  const shown = connections.data?.filter((each) => !database || each.database === database);

  return (
    <>
      <MainSidebar />
      <LayoutContent>
        <PageHeader>
          <h1 className="font-medium">Connections</h1>
          {database && (
            <span className="min-w-0 truncate text-text-muted">
              to {database} ·{" "}
              <Link to="/connections" className="text-accent hover:underline">
                Show all
              </Link>
            </span>
          )}
        </PageHeader>
        <LayoutBody>
          <div className="mx-auto flex max-w-7xl flex-col gap-3 p-6">
            {/* The list from before stays while the server does not answer, so this says so. */}
            {connections.isError && <Notice>{connections.error.message}</Notice>}
            {connections.isPending && <Loading />}
            {shown && (
              <TableFrame>
                {/* Not min-w-max, with which the statements would push the buttons out of view. */}
                <Table className="min-w-4xl">
                  <thead>
                    <tr>
                      <TableHead>PID</TableHead>
                      <TableHead>Client</TableHead>
                      <TableHead>Database</TableHead>
                      <TableHead>State</TableHead>
                      <TableHead>Statement</TableHead>
                      <TableHead>Connected</TableHead>
                      <TableHead>
                        <span className="sr-only">Actions</span>
                      </TableHead>
                    </tr>
                  </thead>
                  <tbody>
                    {shown.map((each) => (
                      <TableRow key={each.pid}>
                        <TableCell className={`${CELL} tabular-nums`}>{each.pid}</TableCell>
                        <TableCell className={CELL}>
                          <div>{[each.user, each.application].filter(Boolean).join(" · ")}</div>
                          <div className="text-text-muted text-xs">{each.address}</div>
                        </TableCell>
                        <TableCell className={CELL}>{each.database}</TableCell>
                        <TableCell className={CELL}>
                          <State connection={each} />
                        </TableCell>
                        {/* Takes the room that is left, and no more. */}
                        <TableCell className={`${CELL} w-full max-w-0`}>
                          <div
                            className={`truncate font-mono text-[13px] ${each.state === "active" ? "" : "text-text-muted"}`}
                            title={each.statement}
                          >
                            {each.statement}
                          </div>
                        </TableCell>
                        <TableCell className={`${CELL} tabular-nums`}>
                          {formatAge(each.connected_seconds)}
                        </TableCell>
                        <TableCell className="py-1 align-top">
                          <div className="flex justify-end gap-2">
                            {each.state === "active" && !each.ending && (
                              <Button
                                size="sm"
                                title="Stop the statement and keep the connection"
                                disabled={cancel.isPending && cancel.variables === each.pid}
                                onClick={() => cancel.mutate(each.pid)}
                              >
                                Cancel
                              </Button>
                            )}
                            <Button
                              size="sm"
                              disabled={
                                each.ending || (end.isPending && end.variables === each.pid)
                              }
                              onClick={() => askToEnd(each)}
                            >
                              {each.ending ? "Ending" : "End"}
                            </Button>
                          </div>
                        </TableCell>
                      </TableRow>
                    ))}
                    {shown.length === 0 && (
                      <TableRow>
                        <TableCell colSpan={7} className="whitespace-normal text-text-muted">
                          No connections. PostgreSQL clients show here while they are connected.
                          These pages do not.
                        </TableCell>
                      </TableRow>
                    )}
                  </tbody>
                </Table>
              </TableFrame>
            )}
          </div>
        </LayoutBody>
      </LayoutContent>
    </>
  );
}

function State({ connection }: { connection: Connection }) {
  const { state, state_seconds, transaction_seconds } = connection;
  const kind = state === "active" ? "active" : state === "idle" ? "idle" : "warning";
  return (
    <>
      <Status kind={kind}>
        {state}
        <span className="text-text-muted tabular-nums">{formatAge(state_seconds)}</span>
      </Status>
      {transaction_seconds !== null && state !== "active" && (
        <div className="text-text-muted text-xs tabular-nums">
          transaction open for {formatAge(transaction_seconds)}
        </div>
      )}
    </>
  );
}
