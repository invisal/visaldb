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
import { Loading } from "./components/Loading";
import { Layout } from "./Layout";
import { Connections } from "./pages/Connections";
import { Database } from "./pages/Database";
import { Databases } from "./pages/Databases";
import { Insights } from "./pages/Insights";
import { Login } from "./pages/Login";
import { Overview } from "./pages/Overview";
import { Users } from "./pages/Users";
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
    hydrateFallbackElement: <Loading className="grid h-dvh place-items-center" />,
    children: [
      { index: true, element: <Overview /> },
      { path: "insights", element: <Insights /> },
      { path: "databases", element: <Databases /> },
      { path: "connections", element: <Connections /> },
      { path: "users", element: <Users /> },
      { path: "databases/:name", element: <Database /> },
      { path: "databases/:name/*", element: <ToDatabase /> },
    ],
  },
]);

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
