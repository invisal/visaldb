import { Breadcrumbs } from "@cloudflare/kumo/components/breadcrumbs";
import { Loader } from "@cloudflare/kumo/components/loader";
import { Text } from "@cloudflare/kumo/components/text";
import { type LinkComponentProps, LinkProvider } from "@cloudflare/kumo/utils";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { forwardRef } from "react";
import { Link, Navigate, Outlet, useMatch, useNavigate } from "react-router";
import { getMe, isUnauthorized, logout } from "./api";
import { AppMenu } from "./components/AppMenu";

/** Kumo's links, such as in the breadcrumbs, go through the router rather than load the page. */
const RouterLink = forwardRef<HTMLAnchorElement, LinkComponentProps>(
  ({ href, to, ...rest }, ref) => <Link ref={ref} to={href ?? to ?? ""} {...rest} />,
);

/** Where the page is: home, then the database or the page that is open. */
function Trail() {
  const database = useMatch("/databases/:name/*")?.params.name;
  const page = useMatch("/connections") ? "Connections" : database;
  return (
    <Breadcrumbs>
      {page === undefined ? (
        <Breadcrumbs.Current>Home</Breadcrumbs.Current>
      ) : (
        <>
          <Breadcrumbs.Link href="/">Home</Breadcrumbs.Link>
          <Breadcrumbs.Separator />
          <Breadcrumbs.Current>{page}</Breadcrumbs.Current>
        </>
      )}
    </Breadcrumbs>
  );
}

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
    <LinkProvider component={RouterLink}>
      <div className="flex h-dvh flex-col bg-kumo-canvas">
        {/* No padding up and down, so that the line after the name goes from edge to edge. */}
        <header className="flex items-stretch gap-4 border-b border-kumo-hairline bg-kumo-base px-6">
          <div className="flex items-center">
            <AppMenu onLogout={me.data.has_users ? () => signOut.mutate() : null} />
          </div>
          <div className="w-px bg-kumo-hairline" />
          <Trail />
          <nav className="ml-auto flex items-center">
            <Link to="/connections" className="text-kumo-subtle hover:text-kumo-default">
              Connections
            </Link>
          </nav>
        </header>
        {/* The full width and the rest of the height: a page scrolls in it, or in its own panes. */}
        <main className="flex min-h-0 flex-1 flex-col overflow-auto">
          <Outlet />
        </main>
      </div>
    </LinkProvider>
  );
}
