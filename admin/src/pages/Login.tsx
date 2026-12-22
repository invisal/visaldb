import { Banner } from "@cloudflare/kumo/components/banner";
import { Button } from "@cloudflare/kumo/components/button";
import { Input } from "@cloudflare/kumo/components/input";
import { LayerCard } from "@cloudflare/kumo/components/layer-card";
import { Text } from "@cloudflare/kumo/components/text";
import { DatabaseIcon, WarningIcon } from "@phosphor-icons/react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { type FormEvent, useState } from "react";
import { Navigate, useNavigate } from "react-router";
import { getMe, login } from "../api";

/** The user and the password are those of the config, the same as for PostgreSQL clients. */
export function Login() {
  const [user, setUser] = useState("");
  const [password, setPassword] = useState("");
  const me = useQuery({ queryKey: ["me"], queryFn: getMe, retry: false });
  const queryClient = useQueryClient();
  const navigate = useNavigate();
  const signIn = useMutation({
    mutationFn: () => login(user, password),
    onSuccess: async () => {
      await queryClient.invalidateQueries({ queryKey: ["me"] });
      navigate("/", { replace: true });
    },
  });

  // Logged in already, or a server without users, which has no login.
  if (me.data) {
    return <Navigate to="/" replace />;
  }

  const submit = (event: FormEvent) => {
    event.preventDefault();
    signIn.mutate();
  };

  return (
    <div className="flex min-h-screen items-center justify-center bg-kumo-recessed p-6">
      <LayerCard className="w-full max-w-sm">
        <LayerCard.Secondary className="flex items-center gap-2">
          <DatabaseIcon size={18} weight="duotone" />
          <Text variant="heading" as="h1">
            VisalDB
          </Text>
        </LayerCard.Secondary>
        <LayerCard.Primary>
          <form className="flex flex-col gap-4" onSubmit={submit}>
            {signIn.isError && (
              <Banner
                variant="error"
                size="sm"
                icon={<WarningIcon weight="fill" />}
                description={signIn.error.message}
              />
            )}
            <Input
              label="User"
              name="username"
              autoComplete="username"
              value={user}
              onChange={(event) => setUser(event.target.value)}
              required
              autoFocus
            />
            <Input
              label="Password"
              name="password"
              type="password"
              autoComplete="current-password"
              value={password}
              onChange={(event) => setPassword(event.target.value)}
              required
            />
            <Button type="submit" variant="primary" loading={signIn.isPending}>
              Log in
            </Button>
          </form>
        </LayerCard.Primary>
      </LayerCard>
    </div>
  );
}
