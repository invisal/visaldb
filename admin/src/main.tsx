import { Loader } from "@cloudflare/kumo/components/loader";
import { TooltipProvider } from "@cloudflare/kumo/components/tooltip";
import { QueryCache, QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import {
  createBrowserRouter,
  Navigate,
  RouterProvider,
  useLocation,
  useParams,
} from "react-router";
import { isUnauthorized } from "./api";
import { Layout } from "./Layout";
import { Connections } from "./pages/Connections";
import { Dashboard } from "./pages/Dashboard";
import { Database } from "./pages/Database";
import { Login } from "./pages/Login";
import { startTheme } from "./theme";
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

/** The pages a database had before its tabs, such as `/databases/shop/sql`: to the database,
 * with the branch that was chosen. */
function ToDatabase() {
  const { search } = useLocation();
  const { name = "" } = useParams();
  return <Navigate to={{ pathname: `/databases/${encodeURIComponent(name)}`, search }} replace />;
}

const router = createBrowserRouter([
  { path: "/login", element: <Login /> },
  {
    element: <Layout />,
    // While the code of a page that comes later is on its way.
    hydrateFallbackElement: <Waiting />,
    children: [
      { index: true, element: <Dashboard /> },
      { path: "connections", element: <Connections /> },
      { path: "databases/:name", element: <Database /> },
      { path: "databases/:name/*", element: <ToDatabase /> },
    ],
  },
]);

startTheme();

const root = document.getElementById("root");
if (!root) {
  throw new Error("index.html has no #root");
}
createRoot(root).render(
  <StrictMode>
    <QueryClientProvider client={queryClient}>
      <TooltipProvider>
        <RouterProvider router={router} />
      </TooltipProvider>
    </QueryClientProvider>
  </StrictMode>,
);
