import { Dialog, Field, Input, toast } from "@visaldb/design";
import { useState } from "react";
import { ApiError, changePassword, messageOf } from "../api";

/** A user gives themselves another password, and says the one of now again. */
export function PasswordDialog({ user, onClosed }: { user: string; onClosed: () => void }) {
  const [open, setOpen] = useState(true);

  const save = async (data: FormData): Promise<string | Record<string, string> | undefined> => {
    const password = String(data.get("password") ?? "");
    if (password !== String(data.get("again") ?? "")) {
      return { again: "This is not the same as the new password." };
    }
    try {
      await changePassword(String(data.get("current") ?? ""), password);
    } catch (error) {
      // Beside its field. Everything else is about the change as a whole.
      if (error instanceof ApiError && error.status === 403) {
        return { current: "This is not the current password." };
      }
      return messageOf(error);
    }
    toast("The password is changed. Other browsers have to log in again.");
  };

  return (
    <Dialog.Root open={open} onOpenChange={setOpen} onClosed={onClosed} onAction={save}>
      <Dialog.Content>
        <Dialog.Title>
          Change the password of <span className="font-mono">{user}</span>
        </Dialog.Title>
        <Dialog.Body>
          {/* For password managers, which need the name beside the passwords. */}
          <input type="text" name="username" autoComplete="username" value={user} readOnly hidden />
          <Field.Root name="current">
            <Field.Label>Current password</Field.Label>
            <Input type="password" autoComplete="current-password" required />
          </Field.Root>
          <Field.Root name="password">
            <Field.Label>New password</Field.Label>
            <Input type="password" autoComplete="new-password" required />
          </Field.Root>
          <Field.Root name="again">
            <Field.Label>New password again</Field.Label>
            <Input type="password" autoComplete="new-password" required />
          </Field.Root>
        </Dialog.Body>
        <Dialog.Footer>
          <Dialog.Close>Cancel</Dialog.Close>
          <Dialog.Submit variant="primary">Change password</Dialog.Submit>
        </Dialog.Footer>
      </Dialog.Content>
    </Dialog.Root>
  );
}
