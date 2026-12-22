import { Badge } from "@cloudflare/kumo/components/badge";
import { Banner } from "@cloudflare/kumo/components/banner";
import { Button } from "@cloudflare/kumo/components/button";
import { Empty } from "@cloudflare/kumo/components/empty";
import { Input } from "@cloudflare/kumo/components/input";
import { LayerCard } from "@cloudflare/kumo/components/layer-card";
import { LayerDialog } from "@cloudflare/kumo/components/layer-dialog";
import { Loader } from "@cloudflare/kumo/components/loader";
import { Text } from "@cloudflare/kumo/components/text";
import { DatabaseIcon, PlusIcon, TrashIcon, WarningIcon } from "@phosphor-icons/react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { type FormEvent, useId, useState } from "react";
import { Link } from "react-router";
import {
  createDatabase,
  type Databases,
  dropDatabase,
  getDatabaseSize,
  getDatabases,
} from "../api";
import { formatBytes } from "../catalog";
import { Disabled } from "../components/Disabled";

const ONE_FILE =
  'This server serves one file. A config with "files" or "s3" can have several databases.';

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
  const isOneFile = databases.data?.storage === "file";

  return (
    <div className="flex flex-col gap-4">
      <div className="flex flex-wrap items-center gap-3">
        <Text variant="heading" size="lg" as="h2">
          Databases
        </Text>
        {databases.data && <StorageBadge databases={databases.data} />}
        <div className="ml-auto">
          <Disabled reason={isOneFile ? ONE_FILE : null}>
            <Button
              variant="primary"
              icon={<PlusIcon />}
              disabled={!databases.data || isOneFile}
              onClick={() => setDialog({ kind: "create" })}
            >
              New database
            </Button>
          </Disabled>
        </div>
      </div>
      <LayerCard className="p-0">
        {databases.isPending ? (
          <div className="flex justify-center p-8">
            <Loader />
          </div>
        ) : databases.isError ? (
          <div className="p-6">
            <Text variant="error">{databases.error.message}</Text>
          </div>
        ) : databases.data.databases.length === 0 ? (
          <Empty
            icon={<DatabaseIcon size={32} />}
            title="No databases"
            description="New database adds one, as CREATE DATABASE does."
          />
        ) : (
          <table className="w-full border-collapse text-sm">
            <thead>
              <tr className="text-left text-kumo-subtle">
                <th className="border-b border-kumo-hairline px-4 py-2 font-medium">Name</th>
                <th className="border-b border-kumo-hairline px-4 py-2 text-right font-medium">
                  Size
                </th>
                <th className="border-b border-kumo-hairline px-4 py-2 font-medium">Sessions</th>
                <th className="border-b border-kumo-hairline px-4 py-2" />
              </tr>
            </thead>
            <tbody>
              {databases.data.databases.map((database) => (
                <tr key={database.name} className="hover:bg-kumo-tint">
                  <td className="border-b border-kumo-hairline px-4 py-2">
                    <Link
                      to={`/databases/${encodeURIComponent(database.name)}`}
                      className="font-mono text-kumo-link hover:underline"
                    >
                      {database.name}
                    </Link>
                  </td>
                  <td className="border-b border-kumo-hairline px-4 py-2 text-right tabular-nums">
                    <Size database={database.name} />
                  </td>
                  <td className="border-b border-kumo-hairline px-4 py-2">
                    {database.sessions > 0 ? (
                      <Badge variant="success" appearance="dot">
                        {database.sessions} open
                      </Badge>
                    ) : (
                      <Badge variant="neutral" appearance="dot">
                        idle
                      </Badge>
                    )}
                  </td>
                  <td className="border-b border-kumo-hairline px-2 py-1 text-right">
                    <Disabled
                      reason={
                        isOneFile
                          ? ONE_FILE
                          : database.sessions > 0
                            ? "Sessions use it. It can be dropped once they end."
                            : null
                      }
                    >
                      <Button
                        size="sm"
                        variant="ghost"
                        shape="square"
                        aria-label={`Drop ${database.name}`}
                        icon={<TrashIcon />}
                        disabled={isOneFile || database.sessions > 0}
                        onClick={() => setDialog({ kind: "drop", name: database.name })}
                      />
                    </Disabled>
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        )}
      </LayerCard>
      {/* Each is made when it opens, so that it starts empty. */}
      {dialog?.kind === "create" && <CreateDatabase onDone={close} />}
      {dialog?.kind === "drop" && <DropDatabase name={dialog.name} onDone={close} />}
    </div>
  );
}

function StorageBadge({ databases }: { databases: Databases }) {
  switch (databases.storage) {
    case "file":
      return <Badge variant="neutral">one file</Badge>;
    case "files":
      return <Badge variant="neutral">files</Badge>;
    case "s3":
      return (
        <Badge variant="blue">
          S3
          {databases.retention_seconds !== null &&
            ` · history ${formatDuration(databases.retention_seconds)}`}
        </Badge>
      );
  }
}

/** Such as `7 days` or `1 hour`, as the config says it. */
function formatDuration(seconds: number): string {
  const units: [number, string][] = [
    [86_400, "day"],
    [3_600, "hour"],
    [60, "minute"],
  ];
  for (const [size, name] of units) {
    if (seconds >= size && seconds % size === 0) {
      const count = seconds / size;
      return `${count} ${name}${count === 1 ? "" : "s"}`;
    }
  }
  return `${seconds} seconds`;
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
    return <span className="text-kumo-subtle">…</span>;
  }
  return size.isError ? null : formatBytes(size.data);
}

function useRefresh(onDone: () => void) {
  const queryClient = useQueryClient();
  return () => {
    queryClient.invalidateQueries({ queryKey: ["databases"] });
    onDone();
  };
}

function CreateDatabase({ onDone }: { onDone: () => void }) {
  const [name, setName] = useState("");
  const done = useRefresh(onDone);
  const create = useMutation({ mutationFn: () => createDatabase(name), onSuccess: done });
  const form = useId();
  const submit = (event: FormEvent) => {
    event.preventDefault();
    create.mutate();
  };

  return (
    <LayerDialog.Root
      open
      onOpenChange={(open) => !open && onDone()}
      dismissDisabled={create.isPending}
    >
      <LayerDialog.Content>
        <LayerDialog.Title>New database</LayerDialog.Title>
        <LayerDialog.Description>The same as CREATE DATABASE.</LayerDialog.Description>
        <LayerDialog.Body>
          <form id={form} className="flex flex-col gap-4" onSubmit={submit}>
            <Input
              label="Name"
              value={name}
              onChange={(event) => setName(event.target.value)}
              // The rule of the server: it is part of a file name, or of keys in S3.
              pattern="[A-Za-z0-9_\-]{1,63}"
              description="Letters, digits, _ and -, at most 63."
              required
              autoFocus
            />
            {create.isError && (
              <Banner
                variant="error"
                size="sm"
                icon={<WarningIcon weight="fill" />}
                description={create.error.message}
              />
            )}
          </form>
        </LayerDialog.Body>
        <LayerDialog.Actions dismissLabel="Cancel">
          <LayerDialog.Action form={form} type="submit" loading={create.isPending}>
            Create database
          </LayerDialog.Action>
        </LayerDialog.Actions>
      </LayerDialog.Content>
    </LayerDialog.Root>
  );
}

/** Asks for the name, as dropping takes every branch and all of the data. */
function DropDatabase({ name, onDone }: { name: string; onDone: () => void }) {
  const [typed, setTyped] = useState("");
  const done = useRefresh(onDone);
  const drop = useMutation({ mutationFn: () => dropDatabase(name), onSuccess: done });

  return (
    <LayerDialog.Alert
      open
      onOpenChange={(open) => !open && onDone()}
      dismissDisabled={drop.isPending}
    >
      <LayerDialog.Content>
        <LayerDialog.Title>
          Drop <span className="font-mono">{name}</span>?
        </LayerDialog.Title>
        <LayerDialog.Description>
          Every branch and all of the data are gone, and cannot be had back.
        </LayerDialog.Description>
        <LayerDialog.Body>
          <div className="flex flex-col gap-4">
            <Input
              label={
                <>
                  Type <span className="font-mono font-semibold">{name}</span> to confirm
                </>
              }
              value={typed}
              onChange={(event) => setTyped(event.target.value)}
              placeholder={name}
              autoFocus
            />
            {drop.isError && (
              <Banner
                variant="error"
                size="sm"
                icon={<WarningIcon weight="fill" />}
                description={drop.error.message}
              />
            )}
          </div>
        </LayerDialog.Body>
        <LayerDialog.Actions>
          <LayerDialog.Action
            variant="destructive"
            disabled={typed !== name}
            loading={drop.isPending}
            onClick={() => drop.mutate()}
          >
            Drop database
          </LayerDialog.Action>
        </LayerDialog.Actions>
      </LayerDialog.Content>
    </LayerDialog.Alert>
  );
}
