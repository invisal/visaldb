import { Delete16Regular, MoreHorizontal16Regular } from "@fluentui/react-icons";
import { Menu } from "@visaldb/design";
import type { ReactNode } from "react";

export type RowAction = { label: string; icon: ReactNode; onClick: () => void };

/**
 * The "…" of a row, with dropping in it: it takes two clicks and a typed name to reach, never a
 * button beside the others. `blocked` says why it cannot be dropped now, below the item.
 */
export function RowMenu({
  name,
  dropLabel,
  blocked,
  onDrop,
  actions = [],
}: {
  /** For the label of the button, such as `Actions for shop`. */
  name: string;
  dropLabel: string;
  blocked: string | null;
  onDrop: () => void;
  /** Before dropping, which comes last, after a line. */
  actions?: RowAction[];
}) {
  return (
    <Menu.Root>
      <Menu.Trigger variant="ghost" size="icon-sm" aria-label={`Actions for ${name}`}>
        <MoreHorizontal16Regular />
      </Menu.Trigger>
      <Menu.Content align="end">
        {actions.map((action) => (
          <Menu.Item key={action.label} icon={action.icon} onClick={action.onClick}>
            {action.label}
          </Menu.Item>
        ))}
        {actions.length > 0 && <Menu.Separator />}
        <Menu.Item danger icon={<Delete16Regular />} disabled={blocked !== null} onClick={onDrop}>
          {dropLabel}…
        </Menu.Item>
        {blocked && (
          <div className="max-w-56 px-2 pt-1 pb-1.5 text-text-muted text-xs">{blocked}</div>
        )}
      </Menu.Content>
    </Menu.Root>
  );
}
