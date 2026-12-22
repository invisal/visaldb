import { Badge } from "@cloudflare/kumo/components/badge";
import { Banner } from "@cloudflare/kumo/components/banner";
import { Button } from "@cloudflare/kumo/components/button";
import { Checkbox } from "@cloudflare/kumo/components/checkbox";
import { Input } from "@cloudflare/kumo/components/input";
import { LayerDialog } from "@cloudflare/kumo/components/layer-dialog";
import { Loader } from "@cloudflare/kumo/components/loader";
import { Select } from "@cloudflare/kumo/components/select";
import { Text } from "@cloudflare/kumo/components/text";
import {
  ArrowCounterClockwiseIcon,
  CheckIcon,
  GitBranchIcon,
  PlusIcon,
  WarningIcon,
} from "@phosphor-icons/react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { type FormEvent, type ReactNode, useId, useState } from "react";
import { useParams, useSearchParams } from "react-router";
import { ApiError, getBranches, getDatabases, runQuery } from "../api";
import { useBranch } from "../branch";
import { ident, literal } from "../catalog";
import { RowMenu } from "../components/RowMenu";

/** How far back the server keeps history, or `null` until it is known. */
function useRetention() {
  const databases = useQuery({ queryKey: ["databases"], queryFn: getDatabases });
  return databases.data?.retention_seconds ?? null;
}

/** The branches of a database: one is chosen for the tabs, and each can be branched from,
 * restored, or dropped. */
export function BranchesPanel() {
  const { name = "" } = useParams();
  const current = useBranch();
  const [search, setSearch] = useSearchParams();
  const branches = useQuery({ queryKey: ["branches", name], queryFn: () => getBranches(name) });
  const [dialog, setDialog] = useState<
    | { kind: "create"; from: string }
    | { kind: "restore"; branch: string }
    | { kind: "drop"; branch: string }
    | null
  >(null);
  const close = () => setDialog(null);
  const choose = (branch: string) => {
    const next = new URLSearchParams(search);
    if (branch === "main") {
      next.delete("branch");
    } else {
      next.set("branch", branch);
    }
    setSearch(next);
  };

  return (
    <div className="flex flex-col gap-3 p-3">
      <Button
        icon={<PlusIcon />}
        size="sm"
        onClick={() => setDialog({ kind: "create", from: current })}
      >
        New branch
      </Button>
      {branches.isPending && <Loader />}
      {branches.isError && <Text variant="error">{branches.error.message}</Text>}
      {branches.data && (
        <nav className="-mx-1 flex flex-col">
          {branches.data.map((branch) => {
            const isCurrent = branch.name === current;
            return (
              <div
                key={branch.name}
                className={`group flex items-center rounded-md pr-1 hover:bg-kumo-tint ${
                  isCurrent ? "bg-kumo-tint" : ""
                }`}
              >
                <button
                  type="button"
                  aria-current={isCurrent ? "true" : undefined}
                  onClick={() => choose(branch.name)}
                  className="flex min-w-0 flex-1 items-center gap-2 px-2 py-1.5 text-left"
                >
                  <GitBranchIcon className="shrink-0 text-kumo-subtle" />
                  <span className={`truncate font-mono ${isCurrent ? "font-medium" : ""}`}>
                    {branch.name}
                  </span>
                  {branch.name === "main" && <Badge variant="neutral">default</Badge>}
                  {isCurrent && <CheckIcon className="ml-auto shrink-0 text-kumo-brand" />}
                </button>
                <RowMenu
                  name={branch.name}
                  dropLabel="Drop branch"
                  blocked={
                    branch.name === "main"
                      ? "main is the default branch: it cannot be dropped."
                      : null
                  }
                  onDrop={() => setDialog({ kind: "drop", branch: branch.name })}
                  actions={[
                    {
                      label: "Branch from here…",
                      icon: <GitBranchIcon />,
                      onClick: () => setDialog({ kind: "create", from: branch.name }),
                    },
                    {
                      label: "Restore…",
                      icon: <ArrowCounterClockwiseIcon />,
                      onClick: () => setDialog({ kind: "restore", branch: branch.name }),
                    },
                  ]}
                />
              </div>
            );
          })}
        </nav>
      )}
      <Text variant="secondary" size="xs">
        A branch is a copy of the database that changes on its own, made at once whatever the size.
      </Text>
      {/* Each is made when it opens, so that it starts empty. */}
      {dialog?.kind === "create" && (
        <CreateBranch
          database={name}
          from={dialog.from}
          branches={(branches.data ?? []).map((branch) => branch.name)}
          onDone={close}
        />
      )}
      {dialog?.kind === "restore" && (
        <RestoreBranch database={name} branch={dialog.branch} onDone={close} />
      )}
      {dialog?.kind === "drop" && (
        <DropBranch
          database={name}
          branch={dialog.branch}
          onDone={() => {
            // The branch that was chosen is gone: back to main.
            if (dialog.branch === current) {
              choose("main");
            }
            close();
          }}
        />
      )}
    </div>
  );
}

/** Runs one statement of the dialogs, and refreshes what it changes. */
function useStatement(database: string, onDone: () => void) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: async (sql: string) => {
      const response = await runQuery(database, sql);
      if (response.error) {
        throw new ApiError(400, response.error.message);
      }
    },
    onSuccess: () => {
      for (const key of ["branches", "tables", "table", "rows", "schema", "size"]) {
        queryClient.invalidateQueries({ queryKey: [key, database] });
      }
      onDone();
    },
  });
}

/** The value of an input of a date and time, in this browser's time, as UTC for SQL. */
function toUtc(local: string): string {
  return new Date(local).toISOString().slice(0, 19).replace("T", " ");
}

/** A `Date` as the value of an input of a date and time, in this browser's time. */
function toLocalInput(date: Date): string {
  const offset = date.getTimezoneOffset() * 60_000;
  return new Date(date.getTime() - offset).toISOString().slice(0, 19);
}

function PointInTime({
  value,
  onChange,
  retention,
}: {
  value: string;
  onChange: (value: string) => void;
  retention: number | null;
}) {
  const now = new Date();
  const earliest = retention === null ? undefined : new Date(now.getTime() - retention * 1000);
  return (
    <Input
      label="Point in time"
      type="datetime-local"
      // To the second: just before a mistake.
      step={1}
      value={value}
      min={earliest && toLocalInput(earliest)}
      max={toLocalInput(now)}
      onChange={(event) => onChange(event.target.value)}
      description={
        value
          ? `Your time. Sent as ${toUtc(value)} UTC.`
          : earliest && `Back to ${earliest.toLocaleString()}.`
      }
      required
    />
  );
}

function CreateBranch({
  database,
  from,
  branches,
  onDone,
}: {
  database: string;
  from: string;
  branches: string[];
  onDone: () => void;
}) {
  const retention = useRetention();
  const [name, setName] = useState("");
  const [source, setSource] = useState(from);
  const [inThePast, setInThePast] = useState(false);
  const [at, setAt] = useState("");
  const create = useStatement(database, onDone);
  const form = useId();
  const submit = (event: FormEvent) => {
    event.preventDefault();
    const when = inThePast && at ? ` AT ${literal(toUtc(at))}` : "";
    create.mutate(`CREATE BRANCH ${ident(name)} FROM ${ident(source)}${when}`);
  };

  return (
    <Layer onDone={onDone} pending={create.isPending}>
      <LayerDialog.Title>New branch</LayerDialog.Title>
      <LayerDialog.Description>
        A copy that changes on its own. It is made at once, whatever the size.
      </LayerDialog.Description>
      <LayerDialog.Body>
        <form id={form} className="flex flex-col gap-4" onSubmit={submit}>
          <Input
            label="Name"
            value={name}
            onChange={(event) => setName(event.target.value)}
            required
            autoFocus
          />
          <Select
            label="From"
            value={source}
            items={Object.fromEntries(branches.map((branch) => [branch, branch]))}
            onValueChange={(value) => setSource(String(value ?? "main"))}
          />
          <Checkbox
            label="As it was at a point in time"
            checked={inThePast}
            onCheckedChange={(checked) => setInThePast(checked === true)}
          />
          {inThePast && <PointInTime value={at} onChange={setAt} retention={retention} />}
          {create.isError && <ErrorBanner message={create.error.message} />}
        </form>
      </LayerDialog.Body>
      <LayerDialog.Actions dismissLabel="Cancel">
        <LayerDialog.Action
          form={form}
          type="submit"
          variant={"primary"}
          loading={create.isPending}
        >
          Create branch
        </LayerDialog.Action>
      </LayerDialog.Actions>
    </Layer>
  );
}

function RestoreBranch({
  database,
  branch,
  onDone,
}: {
  database: string;
  branch: string;
  onDone: () => void;
}) {
  const retention = useRetention();
  const [at, setAt] = useState("");
  const [keep, setKeep] = useState(true);
  const stamp = new Date().toISOString().slice(0, 16).replace(/[-:]/g, "").replace("T", "_");
  const [kept, setKept] = useState(`${branch}_before_${stamp}`);
  const restore = useStatement(database, onDone);
  const form = useId();
  const submit = (event: FormEvent) => {
    event.preventDefault();
    const keeping = keep ? ` KEEPING ${ident(kept)}` : "";
    restore.mutate(`RESTORE ${ident(branch)} TO ${literal(toUtc(at))}${keeping}`);
  };

  return (
    <Layer onDone={onDone} pending={restore.isPending}>
      <LayerDialog.Title>
        Restore <span className="font-mono">{branch}</span>
      </LayerDialog.Title>
      <LayerDialog.Description>
        The branch goes back to how it was at this time. What was written since is lost, unless a
        copy is kept.
      </LayerDialog.Description>
      <LayerDialog.Body>
        <form id={form} className="flex flex-col gap-4" onSubmit={submit}>
          <PointInTime value={at} onChange={setAt} retention={retention} />
          <Checkbox
            label="Keep how it is now as a branch"
            checked={keep}
            onCheckedChange={(checked) => setKeep(checked === true)}
          />
          {keep ? (
            <Input
              label="Name of the copy"
              value={kept}
              onChange={(event) => setKept(event.target.value)}
              required
            />
          ) : (
            <Banner
              variant="alert"
              size="sm"
              icon={<WarningIcon weight="fill" />}
              description="Without a copy, the changes since then cannot be had back."
            />
          )}
          {restore.isError && <ErrorBanner message={restore.error.message} />}
        </form>
      </LayerDialog.Body>
      <LayerDialog.Actions dismissLabel="Cancel">
        <LayerDialog.Action
          form={form}
          type="submit"
          variant={!keep ? "destructive" : "primary"}
          loading={restore.isPending}
        >
          Restore
        </LayerDialog.Action>
      </LayerDialog.Actions>
    </Layer>
  );
}

function DropBranch({
  database,
  branch,
  onDone,
}: {
  database: string;
  branch: string;
  onDone: () => void;
}) {
  const drop = useStatement(database, onDone);
  const [typed, setTyped] = useState("");
  return (
    // An alert: a click beside it does not close it.
    <LayerDialog.Alert
      open
      onOpenChange={(open) => !open && onDone()}
      dismissDisabled={drop.isPending}
    >
      <LayerDialog.Content>
        <LayerDialog.Title>
          Drop <span className="font-mono">{branch}</span>?
        </LayerDialog.Title>
        <LayerDialog.Description>
          The branch and what was written on it are gone, and cannot be had back. Other branches
          keep what they have.
        </LayerDialog.Description>
        <LayerDialog.Body>
          <div className="flex flex-col gap-4">
            <Input
              label={
                <>
                  Type <span className="font-mono font-semibold">{branch}</span> to confirm
                </>
              }
              value={typed}
              onChange={(event) => setTyped(event.target.value)}
              placeholder={branch}
              autoFocus
            />
            {drop.isError && <ErrorBanner message={drop.error.message} />}
          </div>
        </LayerDialog.Body>
        <LayerDialog.Actions>
          <LayerDialog.Action
            variant="destructive"
            disabled={typed !== branch}
            loading={drop.isPending}
            onClick={() => drop.mutate(`DROP BRANCH ${ident(branch)}`)}
          >
            Drop branch
          </LayerDialog.Action>
        </LayerDialog.Actions>
      </LayerDialog.Content>
    </LayerDialog.Alert>
  );
}

function ErrorBanner({ message }: { message: string }) {
  return (
    <Banner variant="error" size="sm" icon={<WarningIcon weight="fill" />} description={message} />
  );
}

/** An open dialog, which cannot be closed while its statement runs. */
function Layer({
  onDone,
  pending,
  children,
}: {
  onDone: () => void;
  pending: boolean;
  children: ReactNode;
}) {
  return (
    <LayerDialog.Root open onOpenChange={(open) => !open && onDone()} dismissDisabled={pending}>
      <LayerDialog.Content size="lg">{children}</LayerDialog.Content>
    </LayerDialog.Root>
  );
}
