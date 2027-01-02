import { LayoutBody, LayoutContent } from "@visaldb/design";
import { Navigate } from "react-router";
import { StatementsPanel } from "../components/StatementsPanel";
import { MainSidebar, PageHeader, useMe } from "../Layout";

/** What the server spends its time on. */
export function Insights() {
  // The server only tells an admin.
  if (!useMe().data?.admin) {
    return <Navigate to="/databases" replace />;
  }
  return (
    <>
      <MainSidebar />
      <LayoutContent>
        <PageHeader>
          <h1 className="font-medium">Insights</h1>
        </PageHeader>
        <LayoutBody>
          <div className="p-6">
            <StatementsPanel />
          </div>
        </LayoutBody>
      </LayoutContent>
    </>
  );
}
