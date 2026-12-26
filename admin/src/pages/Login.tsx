import { useQuery, useQueryClient } from "@tanstack/react-query";
import { Field, Form, Input } from "@visaldb/design";
import { Navigate, useNavigate } from "react-router";
import { getMe, login, messageOf } from "../api";

/** The user and the password are the same as for PostgreSQL clients. */
export function Login() {
  const me = useQuery({ queryKey: ["me"], queryFn: getMe, retry: false });
  const queryClient = useQueryClient();
  const navigate = useNavigate();

  // Logged in already, or a server without users, which has no login. The answer from before a
  // login ended stays beside the error.
  if (me.data && !me.isError) {
    return <Navigate to="/" replace />;
  }

  const signIn = async (data: FormData) => {
    try {
      await login(String(data.get("username")), String(data.get("password")));
    } catch (error) {
      return messageOf(error);
    }
    await queryClient.invalidateQueries({ queryKey: ["me"] });
    navigate("/", { replace: true });
  };

  return (
    <main className="grid min-h-dvh place-items-center p-6">
      <div className="flex w-full max-w-sm flex-col gap-5 rounded-xl border border-line bg-content p-6">
        <h1 className="flex items-center gap-2.5 font-semibold text-base">
          <img src="/favicon.svg" alt="" className="size-5" />
          VisalDB
        </h1>
        <Form.Root onAction={signIn}>
          <Field.Root name="username">
            <Field.Label>User</Field.Label>
            <Input autoComplete="username" required autoFocus />
          </Field.Root>
          <Field.Root name="password">
            <Field.Label>Password</Field.Label>
            <Input type="password" autoComplete="current-password" required />
          </Field.Root>
          <Form.Footer>
            <Form.Submit className="flex-1">Log in</Form.Submit>
          </Form.Footer>
        </Form.Root>
      </div>
    </main>
  );
}
