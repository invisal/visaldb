// The tabs that are open on a database: queries, and tables. Kept in the browser for each
// database, so that a reload or coming back finds them as they were.

import { createContext, useContext, useEffect, useReducer } from "react";

export type TableView = "data" | "structure";

export type Tab =
  | { kind: "query"; id: string; title: string; text: string }
  | { kind: "table"; id: string; table: string; view: TableView };

export type Workspace = { tabs: Tab[]; active: string | null };

type Action =
  | { type: "newQuery"; text?: string }
  | { type: "openTable"; table: string; view?: TableView }
  | { type: "activate"; id: string }
  | { type: "close"; id: string }
  | { type: "setText"; id: string; text: string }
  | { type: "setView"; id: string; view: TableView };

const key = (database: string) => `visaldb.tabs.${database}`;

const newId = () => Math.random().toString(36).slice(2, 10);

/** `Query 1`, or the next number after those that are open. */
function nextTitle(tabs: Tab[]): string {
  const numbers = tabs.map((tab) =>
    tab.kind === "query" ? Number(/^Query (\d+)$/.exec(tab.title)?.[1] ?? 0) : 0,
  );
  return `Query ${Math.max(0, ...numbers) + 1}`;
}

function query(tabs: Tab[], text = ""): Tab {
  return { kind: "query", id: newId(), title: nextTitle(tabs), text };
}

/** What was kept, or one query: the text of the SQL tab of before, if there was one. */
function load(database: string): Workspace {
  try {
    const kept: Workspace | null = JSON.parse(localStorage.getItem(key(database)) ?? "null");
    if (kept && Array.isArray(kept.tabs)) {
      return kept;
    }
  } catch {
    // Something else under the key: start again.
  }
  const first = query([], localStorage.getItem(`visaldb.sql.${database}`) ?? "");
  return { tabs: [first], active: first.id };
}

function reduce(state: Workspace, action: Action): Workspace {
  switch (action.type) {
    case "newQuery": {
      const tab = query(state.tabs, action.text);
      return { tabs: [...state.tabs, tab], active: tab.id };
    }
    case "openTable": {
      const open = state.tabs.find((tab) => tab.kind === "table" && tab.table === action.table);
      if (open) {
        const tabs = action.view
          ? state.tabs.map((tab) =>
              tab.id === open.id && tab.kind === "table" ? { ...tab, view: action.view } : tab,
            )
          : state.tabs;
        return { tabs: tabs as Tab[], active: open.id };
      }
      const tab: Tab = {
        kind: "table",
        id: newId(),
        table: action.table,
        view: action.view ?? "data",
      };
      return { tabs: [...state.tabs, tab], active: tab.id };
    }
    case "activate":
      return { ...state, active: action.id };
    case "close": {
      const index = state.tabs.findIndex((tab) => tab.id === action.id);
      const tabs = state.tabs.filter((tab) => tab.id !== action.id);
      if (state.active !== action.id) {
        return { ...state, tabs };
      }
      // The one beside it, as in a browser.
      const next = tabs[Math.min(index, tabs.length - 1)];
      return { tabs, active: next?.id ?? null };
    }
    case "setText":
      return {
        ...state,
        tabs: state.tabs.map((tab) =>
          tab.id === action.id && tab.kind === "query" ? { ...tab, text: action.text } : tab,
        ),
      };
    case "setView":
      return {
        ...state,
        tabs: state.tabs.map((tab) =>
          tab.id === action.id && tab.kind === "table" ? { ...tab, view: action.view } : tab,
        ),
      };
  }
}

/** The tabs of a database, kept in the browser as they change. */
export function useWorkspaceState(database: string) {
  const [state, dispatch] = useReducer(reduce, database, load);
  useEffect(() => {
    localStorage.setItem(key(database), JSON.stringify(state));
  }, [database, state]);
  return [state, dispatch] as const;
}

export type Dispatch = (action: Action) => void;

export const WorkspaceContext = createContext<Dispatch | null>(null);

/** Opens and changes tabs, from anywhere on the page of a database. */
export function useWorkspace(): Dispatch {
  const dispatch = useContext(WorkspaceContext);
  if (!dispatch) {
    throw new Error("useWorkspace outside of a database");
  }
  return dispatch;
}
