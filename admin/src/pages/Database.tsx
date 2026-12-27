import {
  Add16Regular,
  Branch16Regular,
  Code16Regular,
  Eye16Regular,
  Table16Regular,
} from "@fluentui/react-icons";
import {
  Breadcrumb,
  BreadcrumbItem,
  Button,
  LayoutContent,
  Sidebar,
  Tab,
  TabList,
  TabPanel,
  Tabs,
  useSidebar,
} from "@visaldb/design";
import { lazy, Suspense, useState } from "react";
import { Link, useParams } from "react-router";
import { useBranch } from "../branch";
import { Loading } from "../components/Loading";
import { Segmented } from "../components/Segmented";
import { PageHeader } from "../Layout";
import { useWorkspace, useWorkspaceState, WorkspaceContext } from "../workspace";
import { BranchesPanel } from "./Branches";
import { TableTab } from "./Table";
import { TablesPanel, useTables } from "./Tables";

// CodeMirror is most of the code, so it comes only when a query is shown.
const QueryTab = lazy(async () => ({ default: (await import("./Sql")).QueryTab }));

/** Another database starts with its own tabs. */
export function Database() {
  const { name = "" } = useParams();
  return <Workspace key={name} database={name} />;
}

type Panel = "tables" | "branches";

const PANELS = [
  { value: "tables", label: "Tables" },
  { value: "branches", label: "Branches" },
] as const;

/** A database: its tables and branches on the left, and the tabs that are open on the right. */
function Workspace({ database }: { database: string }) {
  const [state, dispatch] = useWorkspaceState(database);
  const [panel, setPanel] = useState<Panel>("tables");
  const { setOpen } = useSidebar();
  const branch = useBranch();
  const kinds = useTables().data;
  const active = state.tabs.find((tab) => tab.id === state.active);

  const iconOf = (table: string) =>
    kinds?.find((each) => each.name === table)?.kind === "view" ? (
      <Eye16Regular />
    ) : (
      <Table16Regular />
    );

  return (
    <WorkspaceContext.Provider value={dispatch}>
      <Sidebar collapse="hidden" level={1} aria-label="Database">
        <Segmented label="Show" options={PANELS} value={panel} onChange={setPanel} />
        {panel === "tables" ? (
          <TablesPanel active={active?.kind === "table" ? active.table : null} />
        ) : (
          <BranchesPanel />
        )}
      </Sidebar>
      <LayoutContent>
        <PageHeader>
          <Breadcrumb>
            <BreadcrumbItem render={<Link to="/databases" />}>Databases</BreadcrumbItem>
            <BreadcrumbItem>{database}</BreadcrumbItem>
          </Breadcrumb>
        </PageHeader>
        <Tabs
          value={state.active}
          onValueChange={(id) => {
            if (typeof id === "string") {
              dispatch({ type: "activate", id });
            }
          }}
        >
          <TabList
            aria-label="Open tabs"
            trailing={
              <>
                <Button
                  variant="ghost"
                  size="icon-sm"
                  aria-label="New query"
                  title="New query"
                  onClick={() => dispatch({ type: "newQuery" })}
                >
                  <Add16Regular />
                </Button>
                {/* Every tab reads this branch. */}
                <Button
                  variant="ghost"
                  size="sm"
                  className="ml-auto"
                  title="The branch of every tab. Choose another under Branches."
                  onClick={() => {
                    setPanel("branches");
                    setOpen(true);
                  }}
                >
                  <Branch16Regular />
                  {branch}
                </Button>
              </>
            }
          >
            {state.tabs.map((tab) => (
              <Tab
                key={tab.id}
                value={tab.id}
                icon={tab.kind === "query" ? <Code16Regular /> : iconOf(tab.table)}
                label={tab.kind === "query" ? tab.title : tab.table}
                onClose={() => dispatch({ type: "close", id: tab.id })}
              />
            ))}
          </TabList>
          {/* All stay, hidden but for one, so that a result or a page of rows is kept. */}
          {state.tabs.map((tab) => (
            <TabPanel key={tab.id} value={tab.id} keepMounted>
              {tab.kind === "query" ? (
                <Suspense fallback={<Loading className="p-4" />}>
                  <QueryTab tab={tab} />
                </Suspense>
              ) : (
                // Another branch has other rows: the page and what was typed do not go along.
                <TableTab key={branch} tab={tab} />
              )}
            </TabPanel>
          ))}
          {state.tabs.length === 0 && <NoTabs />}
        </Tabs>
      </LayoutContent>
    </WorkspaceContext.Provider>
  );
}

function NoTabs() {
  const dispatch = useWorkspace();
  return (
    <div className="m-auto flex flex-col items-center gap-3 p-6 text-text-muted">
      <p>Open a table from the sidebar, or write a query.</p>
      <Button onClick={() => dispatch({ type: "newQuery" })}>
        <Add16Regular />
        New query
      </Button>
    </div>
  );
}
