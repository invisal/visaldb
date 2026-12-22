import { Loader } from "@cloudflare/kumo/components/loader";
import { QueryCache, QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import { createBrowserRouter, Navigate, RouterProvider, useLocation } from "react-router";
import { isUnauthorized } from "./api";
import { Layout } from "./Layout";
import { Dashboard } from "./pages/Dashboard";
import { Database } from "./pages/Database";
import { Login } from "./pages/Login";
import "./index.css";

const queryClient: QueryClient = new QueryClient({
  queryCache: new QueryCache({
    // A login that ended, such as after a restart of the server: ask who is logged in again,
    // and the layout sends the browser to the login.
    onError: (error, query) => {
      if (isUnauthorized(error) && query.queryKey[0] !== "me") {
        queryClient.invalidateQueries({ queryKey: ["me"] });
      }
    },
  }),
  defaultOptions: {
    queries: {
      retry: (count, error) => !isUnauthorized(error) && count < 2,
    },
  },
});

function Waiting() {
  return (
    <div className="flex min-h-screen items-center justify-center">
      <Loader size="lg" />
    </div>
  );
}

/** The first page of a database, with the branch that was chosen. */
function ToSql() {
  const { search } = useLocation();
  return <Navigate to={{ pathname: "sql", search }} replace />;
}

const router = createBrowserRouter([
  { path: "/login", element: <Login /> },
  {
    element: <Layout />,
    // While the code of a page that comes later is on its way.
    hydrateFallbackElement: <Waiting />,
    children: [
      { index: true, element: <Dashboard /> },
      {
        path: "databases/:name",
        element: <Database />,
        children: [
          { index: true, element: <ToSql /> },
          // CodeMirror is most of the code, so it comes only with the page that has it.
          {
            path: "sql",
            lazy: async () => ({ Component: (await import("./pages/Sql")).Sql }),
          },
        ],
      },
    ],
  },
]);

// Kumo follows data-mode, so follow the system.
const dark = window.matchMedia("(prefers-color-scheme: dark)");
const setMode = () => {
  document.documentElement.dataset.mode = dark.matches ? "dark" : "light";
};
setMode();
dark.addEventListener("change", setMode);

const root = document.getElementById("root");
if (!root) {
  throw new Error("index.html has no #root");
}
createRoot(root).render(
  <StrictMode>
    <QueryClientProvider client={queryClient}>
      <RouterProvider router={router} />
    </QueryClientProvider>
  </StrictMode>,
);
