import { Button } from "@cloudflare/kumo/components/button";
import { Loader } from "@cloudflare/kumo/components/loader";
import { Text } from "@cloudflare/kumo/components/text";
import { DatabaseIcon, SignOutIcon } from "@phosphor-icons/react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Navigate, Outlet, useNavigate } from "react-router";
import { getMe, isUnauthorized, logout } from "./api";

/** The pages after login: a header, and the page below it. */
export function Layout() {
  const me = useQuery({ queryKey: ["me"], queryFn: getMe });
  const queryClient = useQueryClient();
  const navigate = useNavigate();
  const signOut = useMutation({
    mutationFn: logout,
    onSuccess: () => {
      queryClient.clear();
      navigate("/login");
    },
  });

  if (me.isPending) {
    return (
      <div className="flex min-h-screen items-center justify-center">
        <Loader size="lg" />
      </div>
    );
  }
  if (isUnauthorized(me.error)) {
    return <Navigate to="/login" replace />;
  }
  if (me.isError) {
    return (
      <div className="flex min-h-screen items-center justify-center p-6">
        <Text variant="error">Cannot reach the server: {me.error.message}</Text>
      </div>
    );
  }

  return (
    <div className="min-h-screen bg-kumo-recessed">
      <header className="flex items-center justify-between border-b border-kumo-hairline bg-kumo-base px-6 py-3">
        <div className="flex items-center gap-2">
          <DatabaseIcon size={20} weight="duotone" />
          <Text variant="heading" as="h1">
            VisalDB
          </Text>
        </div>
        {me.data.has_users && (
          <div className="flex items-center gap-3">
            <Text variant="secondary" as="span">
              {me.data.user}
            </Text>
            <Button
              variant="ghost"
              size="sm"
              icon={<SignOutIcon />}
              loading={signOut.isPending}
              onClick={() => signOut.mutate()}
            >
              Log out
            </Button>
          </div>
        )}
      </header>
      <main className="mx-auto max-w-5xl p-6">
        <Outlet />
      </main>
    </div>
  );
}
