import {
  Add16Regular,
  ArrowCounterclockwise16Regular,
  Branch16Regular,
  Branch20Filled,
  Branch20Regular,
} from "@fluentui/react-icons";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import {
  Button,
  Checkbox,
  Dialog,
  Field,
  Input,
  Select,
  SidebarItem,
  SidebarScroll,
  SidebarSkeleton,
} from "@visaldb/design";
import { useState } from "react";
import { Link, useNavigate, useParams } from "react-router";
import { getBranches, getDatabases, messageOf, runQuery } from "../api";
import { useBranch } from "../branch";
import { ident, literal } from "../catalog";
import { DropDialog } from "../components/DropDialog";
import { Notice } from "../components/Notice";
import { RowMenu } from "../components/RowMenu";

/** How far back the server keeps history, or `null` until it is known. */
function useRetention() {
  const databases = useQuery({ queryKey: ["databases"], queryFn: getDatabases });
  return databases.data?.retention_seconds ?? null;
}

/** What the user may do in this database. The server refuses the rest. */
function useLevel(name: string) {
  const databases = useQuery({ queryKey: ["databases"], queryFn: getDatabases });
  return databases.data?.databases.find((database) => database.name === name)?.level;
}

/** The address of the page with another branch. main has none. */
const toBranch = (branch: string) => ({
  search: branch === "main" ? "" : `?${new URLSearchParams({ branch })}`,
});

/** The branches of a database: one is chosen for the tabs, and each can be branched from,
 * restored, or dropped. */
export function BranchesPanel() {
  const { name = "" } = useParams();
  const current = useBranch();
  const level = useLevel(name);
  const canEdit = level === "editor" || level === "admin";
  const navigate = useNavigate();
  const branches = useQuery({ queryKey: ["branches", name], queryFn: () => getBranches(name) });
  const [dialog, setDialog] = useState<
    | { kind: "create"; from: string }
    | { kind: "restore"; branch: string }
    | { kind: "drop"; branch: string }
    | null
  >(null);
  const close = () => setDialog(null);

  return (
    <>
      {canEdit && (
        <Button onClick={() => setDialog({ kind: "create", from: current })}>
          <Add16Regular />
          New branch
        </Button>
      )}
      {branches.isPending && <SidebarSkeleton rows={2} />}
      {branches.isError && (
        <p role="alert" className="break-words px-2 text-danger-text">
          {branches.error.message}
        </p>
      )}
      {branches.data && (
        <SidebarScroll>
          <nav aria-label="Branches" className="flex flex-col gap-0.5">
            {branches.data.map((branch) => (
              // The menu is beside the link and not in it, as a link cannot hold a button.
              <div key={branch.name} className="relative">
                <SidebarItem
                  render={<Link to={toBranch(branch.name)} />}
                  className="pr-9"
                  title={branch.name}
                  icon={<Branch20Regular />}
                  activeIcon={<Branch20Filled />}
                  label={branch.name}
                  trailing={branch.name === "main" ? "default" : undefined}
                  active={branch.name === current}
                />
                <div className="absolute inset-y-0 right-0.5 flex items-center">
                  {canEdit && (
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
                          icon: <Branch16Regular />,
                          onClick: () => setDialog({ kind: "create", from: branch.name }),
                        },
                        ...(level === "admin"
                          ? [
                              {
                                label: "Restore…",
                                icon: <ArrowCounterclockwise16Regular />,
                                onClick: () => setDialog({ kind: "restore", branch: branch.name }),
                              },
                            ]
                          : []),
                      ]}
                    />
                  )}
                </div>
              </div>
            ))}
          </nav>
        </SidebarScroll>
      )}
      <p className="px-2 text-text-muted text-xs">
        A branch is a copy of the database that changes on its own, made at once whatever the size.
      </p>
      {/* Each is made when it opens, so that it starts empty. */}
      {dialog?.kind === "create" && (
        <CreateBranch
          database={name}
          from={dialog.from}
          branches={(branches.data ?? []).map((branch) => branch.name)}
          onClosed={close}
        />
      )}
      {dialog?.kind === "restore" && (
        <RestoreBranch database={name} branch={dialog.branch} onClosed={close} />
      )}
      {dialog?.kind === "drop" && (
        <DropBranch
          database={name}
          branch={dialog.branch}
          onDropped={() => {
            // The branch that was chosen is gone: back to main.
            if (dialog.branch === current) {
              navigate(toBranch("main"));
            }
          }}
          onClosed={close}
        />
      )}
    </>
  );
}

/** Runs one statement of the dialogs, and refreshes what it changes. Gives back what went wrong. */
function useStatement(database: string) {
  const queryClient = useQueryClient();
  return async (sql: string) => {
    try {
      const response = await runQuery(database, sql);
      if (response.error) {
        return response.error.message;
      }
    } catch (error) {
      return messageOf(error);
    }
    for (const key of ["branches", "tables", "table", "rows", "schema", "size"]) {
      queryClient.invalidateQueries({ queryKey: [key, database] });
    }
  };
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
    <Field.Root name="at">
      <Field.Label>Point in time</Field.Label>
      <Input
        type="datetime-local"
        // To the second: just before a mistake.
        step={1}
        value={value}
        min={earliest && toLocalInput(earliest)}
        max={toLocalInput(now)}
        onChange={(event) => onChange(event.target.value)}
        required
      />
      <Field.Description>
        {value
          ? `Your time. Sent as ${toUtc(value)} UTC.`
          : earliest && `Back to ${earliest.toLocaleString()}.`}
      </Field.Description>
    </Field.Root>
  );
}

function CreateBranch({
  database,
  from,
  branches,
  onClosed,
}: {
  database: string;
  from: string;
  branches: string[];
  onClosed: () => void;
}) {
  const retention = useRetention();
  const [open, setOpen] = useState(true);
  const [source, setSource] = useState(from);
  const [inThePast, setInThePast] = useState(false);
  const [at, setAt] = useState("");
  const run = useStatement(database);

  return (
    <Dialog.Root
      open={open}
      onOpenChange={setOpen}
      onClosed={onClosed}
      onAction={(data) => {
        const when = inThePast ? ` AT ${literal(toUtc(at))}` : "";
        return run(`CREATE BRANCH ${ident(String(data.get("name")))} FROM ${ident(source)}${when}`);
      }}
    >
      <Dialog.Content>
        <Dialog.Title>New branch</Dialog.Title>
        <Dialog.Body>
          <Dialog.Description>
            A copy that changes on its own. It is made at once, whatever the size.
          </Dialog.Description>
          <Field.Root name="name">
            <Field.Label>Name</Field.Label>
            <Input autoComplete="off" required />
          </Field.Root>
          <Field.Root>
            <Field.Label>From</Field.Label>
            <Select
              options={branches.map((branch) => ({ value: branch, label: branch }))}
              value={source}
              onValueChange={setSource}
            />
          </Field.Root>
          <Checkbox checked={inThePast} onCheckedChange={setInThePast}>
            As it was at a point in time
          </Checkbox>
          {inThePast && <PointInTime value={at} onChange={setAt} retention={retention} />}
        </Dialog.Body>
        <Dialog.Footer>
          <Dialog.Close>Cancel</Dialog.Close>
          <Dialog.Submit>Create branch</Dialog.Submit>
        </Dialog.Footer>
      </Dialog.Content>
    </Dialog.Root>
  );
}

function RestoreBranch({
  database,
  branch,
  onClosed,
}: {
  database: string;
  branch: string;
  onClosed: () => void;
}) {
  const retention = useRetention();
  const [open, setOpen] = useState(true);
  const [at, setAt] = useState("");
  const [keep, setKeep] = useState(true);
  const [kept, setKept] = useState(() => {
    const stamp = new Date().toISOString().slice(0, 16).replace(/[-:]/g, "").replace("T", "_");
    return `${branch}_before_${stamp}`;
  });
  const run = useStatement(database);

  return (
    <Dialog.Root
      open={open}
      onOpenChange={setOpen}
      onClosed={onClosed}
      onAction={() => {
        const keeping = keep ? ` KEEPING ${ident(kept)}` : "";
        return run(`RESTORE ${ident(branch)} TO ${literal(toUtc(at))}${keeping}`);
      }}
    >
      <Dialog.Content>
        <Dialog.Title>
          Restore <span className="font-mono">{branch}</span>
        </Dialog.Title>
        <Dialog.Body>
          <Dialog.Description>
            The branch goes back to how it was at this time. What was written since is lost, unless
            a copy is kept.
          </Dialog.Description>
          <PointInTime value={at} onChange={setAt} retention={retention} />
          <Checkbox checked={keep} onCheckedChange={setKeep}>
            Keep how it is now as a branch
          </Checkbox>
          {keep ? (
            <Field.Root name="kept">
              <Field.Label>Name of the copy</Field.Label>
              <Input
                value={kept}
                onChange={(event) => setKept(event.target.value)}
                autoComplete="off"
                required
              />
            </Field.Root>
          ) : (
            <Notice kind="warning">
              Without a copy, the changes since then cannot be had back.
            </Notice>
          )}
        </Dialog.Body>
        <Dialog.Footer>
          <Dialog.Close>Cancel</Dialog.Close>
          <Dialog.Submit variant={keep ? "primary" : "danger"}>Restore</Dialog.Submit>
        </Dialog.Footer>
      </Dialog.Content>
    </Dialog.Root>
  );
}

function DropBranch({
  database,
  branch,
  onDropped,
  onClosed,
}: {
  database: string;
  branch: string;
  onDropped: () => void;
  onClosed: () => void;
}) {
  const run = useStatement(database);
  return (
    <DropDialog
      name={branch}
      action="Drop branch"
      description="The branch and what was written on it are gone, and cannot be had back. Other branches keep what they have."
      onDrop={async () => {
        const problem = await run(`DROP BRANCH ${ident(branch)}`);
        if (problem === undefined) {
          onDropped();
        }
        return problem;
      }}
      onClosed={onClosed}
    />
  );
}
