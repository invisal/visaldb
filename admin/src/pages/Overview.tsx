import { LayoutBody, LayoutContent } from "@visaldb/design";
import { Navigate } from "react-router";
import { LoadPanel } from "../components/LoadPanel";
import { Problems } from "../components/Problems";
import { ServerPanel } from "../components/ServerPanel";
import { SettingsPanel } from "../components/SettingsPanel";
import { MainSidebar, PageHeader, useMe } from "../Layout";

/** The first page after login: how the server is doing, and how it is set up. */
export function Overview() {
  // The server only tells an admin. The first page of others is their databases.
  if (!useMe().data?.admin) {
    return <Navigate to="/databases" replace />;
  }
  return (
    <>
      <MainSidebar />
      <LayoutContent>
        <PageHeader>
          <h1 className="font-medium">Overview</h1>
        </PageHeader>
        <LayoutBody>
          <div className="flex flex-col xl:mx-auto xl:max-w-7xl xl:flex-row xl:items-start xl:gap-6 xl:p-6">
            <section aria-label="Load" className="flex min-w-0 flex-1 flex-col gap-3 p-6 xl:p-0">
              <Problems />
              <LoadPanel />
              <SettingsPanel />
            </section>
            <aside
              aria-label="Server"
              className="order-first border-line border-b xl:order-none xl:w-80 xl:shrink-0 xl:rounded-lg xl:border xl:border-line-strong xl:shadow-xs"
            >
              <ServerPanel />
            </aside>
          </div>
        </LayoutBody>
      </LayoutContent>
    </>
  );
}
