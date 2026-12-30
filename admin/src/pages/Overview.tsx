import { LayoutBody, LayoutContent } from "@visaldb/design";
import { Navigate } from "react-router";
import { LoadPanel } from "../components/LoadPanel";
import { Problems } from "../components/Problems";
import { ServerPanel } from "../components/ServerPanel";
import { SettingsPanel } from "../components/SettingsPanel";
import { StatementsPanel } from "../components/StatementsPanel";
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
          <div className="flex min-h-full flex-col xl:flex-row">
            <section aria-label="Load" className="flex min-w-0 flex-1 flex-col gap-3 p-6">
              <Problems />
              <LoadPanel />
              <StatementsPanel />
              <SettingsPanel />
            </section>
            <aside
              aria-label="Server"
              className="order-first border-line border-b xl:order-none xl:w-80 xl:shrink-0 xl:border-b-0 xl:border-l"
            >
              <ServerPanel />
            </aside>
          </div>
        </LayoutBody>
      </LayoutContent>
    </>
  );
}
