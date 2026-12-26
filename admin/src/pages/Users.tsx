import { Add16Regular, Edit16Regular } from "@fluentui/react-icons";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import {
  Button,
  Dialog,
  Field,
  Input,
  LayoutBody,
  LayoutContent,
  Radio,
  RadioGroup,
  Select,
  Table,
  TableCell,
  TableFrame,
  TableHead,
  TableRow,
} from "@visaldb/design";
import { useState } from "react";
import { Navigate } from "react-router";
import {
  changeRole,
  createRole,
  dropRole,
  type Grants,
  getRoles,
  type Level,
  messageOf,
  type Role,
} from "../api";
import { DropDialog } from "../components/DropDialog";
import { Loading } from "../components/Loading";
import { Notice } from "../components/Notice";
import { useDatabases } from "../components/Problems";
import { RowMenu } from "../components/RowMenu";
import { MainSidebar, PageHeader, useMe } from "../Layout";

/** Everyone who can log in, and what each may do. Only for admins. */
export function Users() {
  const me = useMe().data;
  const roles = useQuery({ queryKey: ["roles"], queryFn: getRoles, enabled: me?.admin === true });
  const [dialog, setDialog] = useState<
    { kind: "create" } | { kind: "edit"; role: Role } | { kind: "drop"; name: string } | null
  >(null);
  const close = () => setDialog(null);
  if (!me?.admin) {
    return <Navigate to="/databases" replace />;
  }

  return (
    <>
      <MainSidebar />
      <LayoutContent>
        <PageHeader>
          <h1 className="font-medium">Users</h1>
        </PageHeader>
        <LayoutBody>
          <div className="flex flex-col gap-3 p-6">
            <Button
              variant="primary"
              className="self-end"
              disabled={!roles.data}
              onClick={() => setDialog({ kind: "create" })}
            >
              <Add16Regular />
              New user
            </Button>
            {!me.has_users && (
              <Notice kind="warning" title="Everyone who can connect may do everything">
                The first user is an admin. From then on everyone has to log in, here and with
                PostgreSQL clients, and open connections end.
              </Notice>
            )}
            {roles.isError && <Notice>{roles.error.message}</Notice>}
            {roles.isPending && <Loading />}
            {roles.data && (
              <UserList
                list={roles.data}
                own={me.user}
                onEdit={(role) => setDialog({ kind: "edit", role })}
                onDrop={(name) => setDialog({ kind: "drop", name })}
              />
            )}
            <p className="max-w-prose text-text-muted">
              A reader only reads. An editor also changes data and tables, and makes branches. An
              admin may do everything, on the whole server. What you change counts at once: open
              connections that may do something else now are ended.
            </p>
          </div>
        </LayoutBody>
      </LayoutContent>
      {/* Each is made when it opens, so that it starts empty. */}
      {dialog?.kind === "create" && <EditUser isFirst={!me.has_users} onClosed={close} />}
      {dialog?.kind === "edit" && <EditUser role={dialog.role} isFirst={false} onClosed={close} />}
      {dialog?.kind === "drop" && <DropUser name={dialog.name} onClosed={close} />}
    </>
  );
}

function UserList({
  list,
  own,
  onEdit,
  onDrop,
}: {
  list: Role[];
  own: string | null;
  onEdit: (role: Role) => void;
  onDrop: (name: string) => void;
}) {
  return (
    <TableFrame>
      <Table>
        <thead>
          <tr>
            <TableHead>Name</TableHead>
            <TableHead>Access</TableHead>
            <TableHead className="w-0">
              <span className="sr-only">Actions</span>
            </TableHead>
          </tr>
        </thead>
        <tbody>
          {list.map((role) => (
            <TableRow key={role.name}>
              <TableCell className="font-medium">
                {role.name}
                {role.name === own && <span className="font-normal text-text-muted"> (you)</span>}
              </TableCell>
              <TableCell className="whitespace-normal">
                <Access role={role} />
              </TableCell>
              <TableCell className="px-2 text-right">
                {role.in_config ? (
                  <span
                    className="text-text-muted"
                    title="The config has this user, so only the config can change it."
                  >
                    in config
                  </span>
                ) : (
                  <RowMenu
                    name={role.name}
                    dropLabel="Drop user"
                    blocked={role.name === own ? "You are logged in as this user." : null}
                    onDrop={() => onDrop(role.name)}
                    actions={[
                      { label: "Edit…", icon: <Edit16Regular />, onClick: () => onEdit(role) },
                    ]}
                  />
                )}
              </TableCell>
            </TableRow>
          ))}
          {list.length === 0 && (
            <TableRow>
              <TableCell colSpan={3} className="text-text-muted">
                No users. New user adds one, as CREATE ROLE does.
              </TableCell>
            </TableRow>
          )}
        </tbody>
      </Table>
    </TableFrame>
  );
}

function Access({ role }: { role: Role }) {
  if (role.admin) {
    return "Admin";
  }
  const parts = role.databases.map(({ name, level }) => `${name}: ${level}`);
  if (role.all_databases) {
    parts.unshift(`All databases: ${role.all_databases}`);
  }
  return parts.length > 0 ? (
    parts.join(", ")
  ) : (
    <span className="text-text-muted">No database yet</span>
  );
}

type Choice = Level | "none";

const levels = (none: string) =>
  [
    { value: "none", label: none },
    { value: "reader", label: "Reader" },
    { value: "editor", label: "Editor" },
  ] as const;

/** Creates a user, or changes `role`. */
function EditUser({
  role,
  isFirst,
  onClosed,
}: {
  role?: Role;
  /** Someone has to be able to let others in, so the first is an admin. */
  isFirst: boolean;
  onClosed: () => void;
}) {
  const queryClient = useQueryClient();
  const databases = useDatabases().data?.databases ?? [];
  const [open, setOpen] = useState(true);
  // Nothing is chosen for a new one, so that nobody gets everything by accident.
  const [kind, setKind] = useState<"admin" | "databases" | null>(
    role ? (role.admin ? "admin" : "databases") : isFirst ? "admin" : null,
  );
  const [everywhere, setEverywhere] = useState<Choice>(role?.all_databases ?? "none");
  const [chosen, setChosen] = useState<Record<string, Choice>>(() =>
    Object.fromEntries(role?.databases.map(({ name, level }) => [name, level]) ?? []),
  );

  const save = async (data: FormData) => {
    if (kind === null) {
      return "Choose what the user may do.";
    }
    const isAdmin = kind === "admin";
    const grants: Grants = {
      admin: isAdmin,
      all_databases: isAdmin || everywhere === "none" ? null : everywhere,
      databases: isAdmin
        ? []
        : databases.flatMap(({ name }) => {
            const level = chosen[name] ?? "none";
            return level === "none" ? [] : [{ name, level }];
          }),
    };
    if (!role && !isAdmin && !grants.all_databases && grants.databases.length === 0) {
      return "Choose a level for at least one database.";
    }
    const password = String(data.get("password") ?? "");
    try {
      if (role) {
        await changeRole(role.name, password || null, grants);
      } else {
        await createRole(String(data.get("name")), password, grants);
      }
    } catch (error) {
      return messageOf(error);
    }
    queryClient.invalidateQueries({ queryKey: ["roles"] });
    // It can be their own, or the first, after which everyone has to log in.
    queryClient.invalidateQueries({ queryKey: ["me"] });
  };

  return (
    <Dialog.Root open={open} onOpenChange={setOpen} onClosed={onClosed} onAction={save}>
      <Dialog.Content>
        <Dialog.Title>
          {role ? (
            <>
              Edit <span className="font-mono">{role.name}</span>
            </>
          ) : (
            "New user"
          )}
        </Dialog.Title>
        <Dialog.Body>
          {!role && (
            <Field.Root name="name">
              <Field.Label>Name</Field.Label>
              <Input autoComplete="off" maxLength={63} required />
            </Field.Root>
          )}
          <Field.Root name="password">
            <Field.Label>{role ? "New password" : "Password"}</Field.Label>
            <Input type="password" autoComplete="new-password" required={!role} />
            {role && <Field.Description>Leave it empty to keep the old one.</Field.Description>}
          </Field.Root>
          <div className="flex flex-col gap-2">
            <div id="access" className="font-medium">
              Access
            </div>
            <RadioGroup
              aria-labelledby="access"
              value={kind}
              onValueChange={(value) => setKind(value as "admin" | "databases")}
            >
              <Radio value="admin" description="Everything, also users and databases">
                Admin
              </Radio>
              <Radio
                value="databases"
                disabled={isFirst}
                description={isFirst ? "The first user has to be an admin" : undefined}
              >
                Only databases
              </Radio>
            </RadioGroup>
            {kind === "databases" && (
              // Under the text of its radio.
              <div className="flex max-h-64 flex-col gap-2 overflow-y-auto pl-6">
                <LevelRow
                  label="All databases, also new ones"
                  none="No access"
                  value={everywhere}
                  onChange={setEverywhere}
                />
                {databases.map(({ name }) => (
                  <LevelRow
                    key={name}
                    label={name}
                    none={everywhere === "none" ? "No access" : "As for all"}
                    value={chosen[name] ?? "none"}
                    onChange={(level) => setChosen({ ...chosen, [name]: level })}
                  />
                ))}
              </div>
            )}
          </div>
        </Dialog.Body>
        <Dialog.Footer>
          <Dialog.Close>Cancel</Dialog.Close>
          <Dialog.Submit>{role ? "Save" : "Create user"}</Dialog.Submit>
        </Dialog.Footer>
      </Dialog.Content>
    </Dialog.Root>
  );
}

function LevelRow({
  label,
  none,
  value,
  onChange,
}: {
  label: string;
  /** What it is without a level. */
  none: string;
  value: Choice;
  onChange: (level: Choice) => void;
}) {
  return (
    <div className="flex items-center justify-between gap-3">
      <span className="min-w-0 truncate" title={label}>
        {label}
      </span>
      <Select
        aria-label={`Level for ${label}`}
        className="w-32 shrink-0"
        options={levels(none)}
        value={value}
        onValueChange={onChange}
      />
    </div>
  );
}

function DropUser({ name, onClosed }: { name: string; onClosed: () => void }) {
  const queryClient = useQueryClient();
  return (
    <DropDialog
      name={name}
      action="Drop user"
      description="Their open connections end, and they cannot log in any more. No data is lost."
      onDrop={async () => {
        try {
          await dropRole(name);
        } catch (error) {
          return messageOf(error);
        }
        queryClient.invalidateQueries({ queryKey: ["roles"] });
      }}
      onClosed={onClosed}
    />
  );
}
