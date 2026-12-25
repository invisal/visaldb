import { Add16Regular } from "@fluentui/react-icons";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import {
  Button,
  Dialog,
  Field,
  Input,
  LayoutBody,
  LayoutContent,
  Table,
  TableCell,
  TableFrame,
  TableHead,
  TableRow,
} from "@visaldb/design";
import { useState } from "react";
import { Link } from "react-router";
import {
  createDatabase,
  type Database,
  dropDatabase,
  getDatabaseSize,
  getDatabases,
  messageOf,
} from "../api";
import { formatAge, formatBytes } from "../catalog";
import { DropDialog } from "../components/DropDialog";
import { Loading } from "../components/Loading";
import { LoadPanel } from "../components/LoadPanel";
import { Notice } from "../components/Notice";
import { RowMenu } from "../components/RowMenu";
import { ServerPanel } from "../components/ServerPanel";
import { Status } from "../components/Status";
import { MainSidebar, PageHeader } from "../Layout";

const LINK =
  "rounded-sm hover:underline focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-accent";

/** The overview after login: where the databases are, and each of them. */
export function Dashboard() {
  // The whole answer, as the other pages read the same key.
  const databases = useQuery({
    queryKey: ["databases"],
    queryFn: getDatabases,
    refetchInterval: 5000,
  });
  const [dialog, setDialog] = useState<{ kind: "create" } | { kind: "drop"; name: string } | null>(
    null,
  );
  const close = () => setDialog(null);
  const list = databases.data?.databases ?? [];

  return (
    <>
      <MainSidebar />
      <LayoutContent>
        <PageHeader>
          <h1 className="font-medium">Databases</h1>
        </PageHeader>
        <LayoutBody>
          <div className="flex min-h-full flex-col xl:flex-row">
            <section aria-label="Databases" className="flex min-w-0 flex-1 flex-col gap-3 p-6">
              <LoadPanel />
              <Button
                variant="primary"
                className="self-end"
                disabled={!databases.data}
                onClick={() => setDialog({ kind: "create" })}
              >
                <Add16Regular />
                New database
              </Button>
              {/* The list from before stays while the server does not answer, so this says so. */}
              {databases.isError && <Notice>{databases.error.message}</Notice>}
              {list.map((database) => (
                <Problem key={database.name} database={database} />
              ))}
              {databases.isPending && <Loading />}
              {databases.data && (
                <DatabaseList list={list} onDrop={(name) => setDialog({ kind: "drop", name })} />
              )}
              {list.length > 0 && (
                <p className="max-w-prose text-text-muted">
                  Data is what main has now. Stored is everything in storage, with all branches and
                  the history that is kept. Waiting is only in the log on the server, and not in
                  storage yet.
                </p>
              )}
            </section>
            <aside
              aria-label="Server"
              className="order-first border-line border-b xl:order-none xl:w-80 xl:shrink-0 xl:border-b-0 xl:border-l"
            >
              <ServerPanel />
            </aside>
          </div>
        </LayoutBody>
      </LayoutContent>
      {/* Each is made when it opens, so that it starts empty. */}
      {dialog?.kind === "create" && <CreateDatabase onClosed={close} />}
      {dialog?.kind === "drop" && <DropDatabase name={dialog.name} onClosed={close} />}
    </>
  );
}

function DatabaseList({ list, onDrop }: { list: Database[]; onDrop: (name: string) => void }) {
  return (
    <TableFrame>
      <Table>
        <thead>
          <tr>
            <TableHead>Name</TableHead>
            <TableHead numeric>Data</TableHead>
            <TableHead numeric>Stored</TableHead>
            <TableHead numeric>Waiting</TableHead>
            <TableHead>Sessions</TableHead>
            <TableHead className="w-0">
              <span className="sr-only">Actions</span>
            </TableHead>
          </tr>
        </thead>
        <tbody>
          {list.map((database) => (
            <TableRow key={database.name}>
              <TableCell>
                <Link
                  to={`/databases/${encodeURIComponent(database.name)}`}
                  className={`font-medium ${LINK}`}
                >
                  {database.name}
                </Link>
              </TableCell>
              <TableCell numeric>
                <Size database={database.name} />
              </TableCell>
              <TableCell numeric title={restoreWindow(database)}>
                {database.stored_bytes === null ? (
                  <span className="text-text-muted">…</span>
                ) : (
                  formatBytes(database.stored_bytes)
                )}
              </TableCell>
              <TableCell numeric title={lastFlush(database)}>
                <Waiting database={database} />
              </TableCell>
              <TableCell>
                {database.sessions > 0 ? (
                  <Link
                    to={`/connections?database=${encodeURIComponent(database.name)}`}
                    className={LINK}
                  >
                    <Status kind="active">{database.sessions} open</Status>
                  </Link>
                ) : (
                  <Status kind="idle">
                    <span className="text-text-muted">idle</span>
                  </Status>
                )}
              </TableCell>
              <TableCell className="px-2">
                <RowMenu
                  name={database.name}
                  dropLabel="Drop database"
                  blocked={
                    database.sessions > 0
                      ? "Sessions use it. It can be dropped once they end."
                      : null
                  }
                  onDrop={() => onDrop(database.name)}
                />
              </TableCell>
            </TableRow>
          ))}
          {list.length === 0 && (
            <TableRow>
              <TableCell colSpan={6} className="text-text-muted">
                No databases. New database adds one, as CREATE DATABASE does.
              </TableCell>
            </TableRow>
          )}
        </tbody>
      </Table>
    </TableFrame>
  );
}

const showTime = (time: number) => new Date(time).toLocaleString();

const restoreWindow = ({ oldest_restore }: Database) =>
  oldest_restore === null ? undefined : `Can be restored back to ${showTime(oldest_restore)}`;

const lastFlush = ({ last_flush }: Database) =>
  last_flush === null
    ? "Nothing was written to storage since the server started"
    : `Last written to storage at ${showTime(last_flush)}`;

function Waiting({ database }: { database: Database }) {
  if (database.waiting_seconds === null) {
    return <span className="text-text-muted">none</span>;
  }
  return (
    <>
      {formatBytes(database.waiting_bytes)}{" "}
      <span className="text-text-muted">for {formatAge(database.waiting_seconds)}</span>
    </>
  );
}

/** What someone has to look at, as commits are at risk, or not possible. */
function Problem({ database }: { database: Database }) {
  if (!database.taken_over && !database.problem) {
    return null;
  }
  return (
    <Notice title={database.name}>
      {database.taken_over
        ? "Another server has opened this database, so this one no longer serves it."
        : `Storage has not worked since ${showTime(database.problem?.since ?? 0)}: ${database.problem?.reason}`}
    </Notice>
  );
}

/** Asked for on its own, so that a slow database does not hold up the list. */
function Size({ database }: { database: string }) {
  const size = useQuery({
    queryKey: ["size", database, "main"],
    queryFn: () => getDatabaseSize(database),
    // Each asks the database, which counts as a session while it runs.
    staleTime: 30_000,
  });
  if (size.isPending) {
    return <span className="text-text-muted">…</span>;
  }
  return size.isError ? null : formatBytes(size.data);
}

/** Runs what a dialog does, and refreshes the list. Gives back what went wrong. */
function useAttempt() {
  const queryClient = useQueryClient();
  return async (run: () => Promise<unknown>) => {
    try {
      await run();
    } catch (error) {
      return messageOf(error);
    }
    queryClient.invalidateQueries({ queryKey: ["databases"] });
  };
}

function CreateDatabase({ onClosed }: { onClosed: () => void }) {
  const [open, setOpen] = useState(true);
  const attempt = useAttempt();
  return (
    <Dialog.Root
      open={open}
      onOpenChange={setOpen}
      onClosed={onClosed}
      onAction={(data) => attempt(() => createDatabase(String(data.get("name"))))}
    >
      <Dialog.Content>
        <Dialog.Title>New database</Dialog.Title>
        <Dialog.Body>
          <Dialog.Description>The same as CREATE DATABASE.</Dialog.Description>
          <Field.Root name="name">
            <Field.Label>Name</Field.Label>
            {/* The rule of the server: it is part of a file name, or of keys in S3. */}
            <Input pattern="[A-Za-z0-9_\-]{1,63}" autoComplete="off" required />
            <Field.Description>Letters, digits, _ and -, at most 63.</Field.Description>
          </Field.Root>
        </Dialog.Body>
        <Dialog.Footer>
          <Dialog.Close>Cancel</Dialog.Close>
          <Dialog.Submit>Create database</Dialog.Submit>
        </Dialog.Footer>
      </Dialog.Content>
    </Dialog.Root>
  );
}

function DropDatabase({ name, onClosed }: { name: string; onClosed: () => void }) {
  const attempt = useAttempt();
  return (
    <DropDialog
      name={name}
      action="Drop database"
      description="Every branch and all of the data are gone, and cannot be had back."
      onDrop={() => attempt(() => dropDatabase(name))}
      onClosed={onClosed}
    />
  );
}
