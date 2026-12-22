import { Loader } from "@cloudflare/kumo/components/loader";
import {
  CodeIcon,
  EyeIcon,
  GitBranchIcon,
  PlusIcon,
  TableIcon,
  XIcon,
} from "@phosphor-icons/react";
import { lazy, Suspense, useState } from "react";
import { useParams } from "react-router";
import { useBranch } from "../branch";
import { type Bounds, ResizeHandle, useStoredSize } from "../components/ResizeHandle";
import { type Tab, useWorkspace, useWorkspaceState, WorkspaceContext } from "../workspace";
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

const SIDEBAR: Bounds = { min: 200, max: 560, initial: 288 };

/** A database: its tables and branches on the left, and the tabs that are open on the right. */
function Workspace({ database }: { database: string }) {
  const [state, dispatch] = useWorkspaceState(database);
  const [panel, setPanel] = useState<Panel>("tables");
  const [width, setWidth] = useStoredSize("visaldb.sidebar", SIDEBAR);
  const activeTable = state.tabs.find((tab) => tab.id === state.active && tab.kind === "table");

  return (
    <WorkspaceContext.Provider value={dispatch}>
      <div className="flex min-h-0 flex-1">
        <aside
          aria-label="Database"
          className="relative flex shrink-0 flex-col border-kumo-hairline border-r"
          style={{ width }}
        >
          <PanelTabs value={panel} onChange={setPanel} />
          <div className="min-h-0 flex-1 overflow-auto">
            {panel === "tables" ? (
              <TablesPanel active={activeTable?.kind === "table" ? activeTable.table : null} />
            ) : (
              <BranchesPanel />
            )}
          </div>
          <ResizeHandle
            axis="x"
            label="Resize the sidebar"
            size={width}
            bounds={SIDEBAR}
            onChange={setWidth}
          />
        </aside>
        <section className="flex min-w-0 flex-1 flex-col">
          <TabBar tabs={state.tabs} active={state.active} onBranch={() => setPanel("branches")} />
          <div className="min-h-0 flex-1">
            {state.tabs.length === 0 && <NoTabs />}
            {/* All stay, hidden but for one, so that a result or a page of rows is kept. */}
            {state.tabs.map((tab) => (
              <div
                key={tab.id}
                className={tab.id === state.active ? "flex h-full flex-col" : "hidden"}
              >
                {tab.kind === "query" ? (
                  <Suspense fallback={<Loader className="m-6" />}>
                    <QueryTab tab={tab} />
                  </Suspense>
                ) : (
                  <TableTab tab={tab} />
                )}
              </div>
            ))}
          </div>
        </section>
      </div>
    </WorkspaceContext.Provider>
  );
}

/** Tables, then branches: our own tabs, a line under the one that is shown. */
function PanelTabs({ value, onChange }: { value: Panel; onChange: (panel: Panel) => void }) {
  const tabs: [Panel, string][] = [
    ["tables", "Tables"],
    ["branches", "Branches"],
  ];
  return (
    <div role="tablist" className="flex shrink-0 gap-4 border-kumo-hairline border-b px-4">
      {tabs.map(([each, label]) => (
        <button
          key={each}
          type="button"
          role="tab"
          aria-selected={value === each}
          onClick={() => onChange(each)}
          className={`-mb-px border-b-2 py-2.5 font-medium ${
            value === each
              ? "border-kumo-brand text-kumo-default"
              : "border-transparent text-kumo-subtle hover:text-kumo-default"
          }`}
        >
          {label}
        </button>
      ))}
    </div>
  );
}

/** The open tabs, as in an editor: each can be closed, and + opens a query. */
function TabBar({
  tabs,
  active,
  onBranch,
}: {
  tabs: Tab[];
  active: string | null;
  /** Shows the branches, to choose another. */
  onBranch: () => void;
}) {
  const dispatch = useWorkspace();
  const branch = useBranch();
  const kinds = useTables().data;
  return (
    <div
      role="tablist"
      className="flex shrink-0 items-stretch overflow-x-auto border-kumo-hairline border-b"
    >
      {tabs.map((tab) => {
        const isActive = tab.id === active;
        const isView =
          tab.kind === "table" && kinds?.find((t) => t.name === tab.table)?.kind === "view";
        const Icon = tab.kind === "query" ? CodeIcon : isView ? EyeIcon : TableIcon;
        const title = tab.kind === "query" ? tab.title : tab.table;
        return (
          <div
            key={tab.id}
            className={`group flex shrink-0 items-center border-kumo-hairline border-r ${
              isActive ? "bg-kumo-base" : "text-kumo-subtle hover:bg-kumo-tint"
            }`}
          >
            <button
              type="button"
              role="tab"
              aria-selected={isActive}
              onClick={() => dispatch({ type: "activate", id: tab.id })}
              // The middle button closes, as in a browser.
              onAuxClick={(event) => {
                if (event.button === 1) {
                  dispatch({ type: "close", id: tab.id });
                }
              }}
              className={`flex items-center gap-2 py-2.5 pl-3 ${
                tab.kind === "table" ? "font-mono" : ""
              } ${isActive ? "text-kumo-default" : ""}`}
            >
              <Icon className="shrink-0" />
              <span className="max-w-48 truncate">{title}</span>
            </button>
            <button
              type="button"
              aria-label={`Close ${title}`}
              onClick={() => dispatch({ type: "close", id: tab.id })}
              className={`mx-1.5 rounded p-0.5 hover:bg-kumo-tint ${
                isActive ? "" : "opacity-0 group-hover:opacity-100 focus:opacity-100"
              }`}
            >
              <XIcon size={12} />
            </button>
          </div>
        );
      })}
      <button
        type="button"
        aria-label="New query"
        title="New query"
        onClick={() => dispatch({ type: "newQuery" })}
        className="flex shrink-0 items-center px-3 text-kumo-subtle hover:bg-kumo-tint hover:text-kumo-default"
      >
        <PlusIcon />
      </button>
      {/* Every tab reads this branch. */}
      <button
        type="button"
        title="The branch of every tab. Choose another under Branches."
        onClick={onBranch}
        className="ml-auto flex shrink-0 items-center gap-1.5 px-4 font-mono text-kumo-subtle hover:text-kumo-default"
      >
        <GitBranchIcon className="shrink-0" />
        {branch}
      </button>
    </div>
  );
}

function NoTabs() {
  const dispatch = useWorkspace();
  return (
    <div className="flex h-full flex-col items-center justify-center gap-2 text-kumo-subtle">
      <span>Nothing is open.</span>
      <button
        type="button"
        className="text-kumo-link hover:underline"
        onClick={() => dispatch({ type: "newQuery" })}
      >
        New query
      </button>
      <span>or choose a table on the left.</span>
    </div>
  );
}
