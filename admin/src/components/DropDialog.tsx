import { Dialog, Field, Input } from "@visaldb/design";
import { type ReactNode, useState } from "react";

/** Asks for the name before it drops something, as it cannot be had back. */
export function DropDialog({
  name,
  action,
  description,
  onDrop,
  onClosed,
}: {
  name: string;
  /** Such as "Drop database". */
  action: string;
  description: ReactNode;
  /** Gives back what went wrong, if something did. */
  onDrop: () => Promise<string | undefined>;
  onClosed: () => void;
}) {
  const [open, setOpen] = useState(true);
  const [typed, setTyped] = useState("");
  return (
    <Dialog.Root open={open} onOpenChange={setOpen} onClosed={onClosed} onAction={onDrop}>
      <Dialog.Content>
        <Dialog.Title>
          Drop <span className="font-mono">{name}</span>?
        </Dialog.Title>
        <Dialog.Body>
          <Dialog.Description>{description}</Dialog.Description>
          <Field.Root>
            <Field.Label>
              Type <span className="font-mono font-semibold">{name}</span> to confirm
            </Field.Label>
            <Input
              value={typed}
              onChange={(event) => setTyped(event.target.value)}
              autoComplete="off"
            />
          </Field.Root>
        </Dialog.Body>
        <Dialog.Footer>
          <Dialog.Close>Cancel</Dialog.Close>
          <Dialog.Submit variant="danger" disabled={typed !== name}>
            {action}
          </Dialog.Submit>
        </Dialog.Footer>
      </Dialog.Content>
    </Dialog.Root>
  );
}
