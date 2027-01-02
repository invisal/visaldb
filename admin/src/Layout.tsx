import {
  Database20Filled,
  Database20Regular,
  Home20Filled,
  Home20Regular,
  Key20Regular,
  Lightbulb20Filled,
  Lightbulb20Regular,
  People20Filled,
  People20Regular,
  PlugConnected20Filled,
  PlugConnected20Regular,
  SignOut20Regular,
} from "@fluentui/react-icons";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import {
  Button,
  LayoutHeader,
  Sidebar,
  SidebarItem,
  SidebarTrigger,
  ThemeSwitcher,
  toast,
  Layout as VisalLayout,
} from "@visaldb/design";
import { type ReactNode, useState } from "react";
import { Link, Navigate, Outlet, useMatch, useNavigate } from "react-router";
import { getMe, isUnauthorized, logout } from "./api";
import { Loading } from "./components/Loading";
import { PasswordDialog } from "./components/PasswordDialog";

/** Who is logged in. The pages after the login can ask, as it is known by then. */
export const useMe = () => useQuery({ queryKey: ["me"], queryFn: getMe });

/** The pages after login. Each has its own sidebar and content, side by side in here. */
export function Layout() {
  const me = useMe();
  if (me.isPending) {
    return <Loading className="grid h-dvh place-items-center" />;
  }
  if (isUnauthorized(me.error)) {
    return <Navigate to="/login" replace />;
  }
  if (me.isError) {
    return (
      <p role="alert" className="grid h-dvh place-items-center p-6 text-danger-text">
        Cannot reach the server: {me.error.message}
      </p>
    );
  }
  return (
    <div className="h-dvh">
      <VisalLayout>
        <Outlet />
      </VisalLayout>
    </div>
  );
}

/** The sidebar of the pages about the whole server. A database has its own. */
export function MainSidebar() {
  const overview = useMatch("/") !== null;
  const insights = useMatch("/insights") !== null;
  const databases = useMatch("/databases") !== null;
  const connections = useMatch("/connections") !== null;
  const users = useMatch("/users") !== null;
  const isAdmin = useMe().data?.admin === true;
  return (
    <Sidebar collapse="hidden">
      <div className="flex h-8 shrink-0 items-center gap-2.5 px-2 font-semibold">
        <img src="/favicon.svg" alt="" className="size-5" />
        VisalDB
      </div>
      <nav aria-label="Main" className="flex flex-col gap-0.5">
        {isAdmin && (
          <SidebarItem
            render={<Link to="/" />}
            icon={<Home20Regular />}
            activeIcon={<Home20Filled />}
            label="Overview"
            active={overview}
          />
        )}
        {isAdmin && (
          <SidebarItem
            render={<Link to="/insights" />}
            icon={<Lightbulb20Regular />}
            activeIcon={<Lightbulb20Filled />}
            label="Insights"
            active={insights}
          />
        )}
        <SidebarItem
          render={<Link to="/databases" />}
          icon={<Database20Regular />}
          activeIcon={<Database20Filled />}
          label="Databases"
          active={databases}
        />
        <SidebarItem
          render={<Link to="/connections" />}
          icon={<PlugConnected20Regular />}
          activeIcon={<PlugConnected20Filled />}
          label="Connections"
          active={connections}
        />
        {isAdmin && (
          <SidebarItem
            render={<Link to="/users" />}
            icon={<People20Regular />}
            activeIcon={<People20Filled />}
            label="Users"
            active={users}
          />
        )}
      </nav>
    </Sidebar>
  );
}

/** The top of every page: what it is, then the theme, and for a user their password and logging out. */
export function PageHeader({ children }: { children: ReactNode }) {
  const me = useMe();
  const queryClient = useQueryClient();
  const navigate = useNavigate();
  const [password, setPassword] = useState(false);
  const signOut = useMutation({
    mutationFn: logout,
    onSuccess: () => {
      queryClient.clear();
      navigate("/login");
    },
    onError: (error) => toast.error(`Could not log out: ${error.message}`),
  });
  return (
    <LayoutHeader>
      <SidebarTrigger />
      {children}
      <ThemeSwitcher className="ml-auto" />
      {/* A user of the config has the password there. */}
      {me.data?.user && !me.data.in_config && (
        <Button
          variant="ghost"
          size="icon"
          aria-label="Change password"
          title="Change password"
          className="[&>svg]:size-5"
          onClick={() => setPassword(true)}
        >
          <Key20Regular />
        </Button>
      )}
      {password && me.data?.user && (
        <PasswordDialog user={me.data.user} onClosed={() => setPassword(false)} />
      )}
      {me.data?.has_users && (
        <Button
          variant="ghost"
          size="icon"
          aria-label="Log out"
          title="Log out"
          className="[&>svg]:size-5"
          disabled={signOut.isPending}
          onClick={() => signOut.mutate()}
        >
          <SignOut20Regular />
        </Button>
      )}
    </LayoutHeader>
  );
}
