import { Button } from "@cloudflare/kumo/components/button";
import { DropdownMenu } from "@cloudflare/kumo/components/dropdown";
import { DotsThreeIcon, TrashIcon } from "@phosphor-icons/react";
import type { ReactNode } from "react";

export type RowAction = { label: string; icon: ReactNode; onClick: () => void };

/**
 * The "…" of a row, with dropping in it: it takes two clicks and a typed name to reach, never a
 * button beside the others. `blocked` says why it cannot be dropped now, in place of the item.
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
    <DropdownMenu>
      <DropdownMenu.Trigger
        render={
          <Button
            size="sm"
            variant="ghost"
            shape="square"
            aria-label={`Actions for ${name}`}
            icon={<DotsThreeIcon weight="bold" />}
          />
        }
      />
      <DropdownMenu.Content align="end">
        {actions.map((action) => (
          <DropdownMenu.Item key={action.label} icon={action.icon} onClick={action.onClick}>
            {action.label}
          </DropdownMenu.Item>
        ))}
        {actions.length > 0 && <DropdownMenu.Separator />}
        <DropdownMenu.Item
          variant="danger"
          icon={<TrashIcon />}
          disabled={blocked !== null}
          onClick={onDrop}
        >
          {dropLabel}…
        </DropdownMenu.Item>
        {blocked && (
          <div className="max-w-56 px-2 pt-1 pb-1.5 text-kumo-subtle text-xs">{blocked}</div>
        )}
      </DropdownMenu.Content>
    </DropdownMenu>
  );
}
