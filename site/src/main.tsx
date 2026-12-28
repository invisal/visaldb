import { SiteLayout, SiteMain, SiteSection } from "@visaldb/design";
import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import {
  createBrowserRouter,
  Link,
  Outlet,
  RouterProvider,
  redirect,
  ScrollRestoration,
} from "react-router";
import { Docs, loadDoc } from "./docs";
import { Landing } from "./landing";
import { pages } from "./pages";
import "./main.css";

/** Every page, with the scroll at the top of a new one, or at the heading that a link names. */
function Root() {
  return (
    <div className="h-dvh">
      <Outlet />
      <ScrollRestoration />
    </div>
  );
}

function NotFound() {
  return (
    <div className="h-dvh">
      <SiteLayout>
        <title>Not found · Visal</title>
        <SiteMain>
          <SiteSection className="flex flex-col items-start gap-4">
            <h1 className="text-3xl font-semibold tracking-tight">There is no such page</h1>
            <Link to="/" className="underline underline-offset-4">
              To the first page
            </Link>
          </SiteSection>
        </SiteMain>
      </SiteLayout>
    </div>
  );
}

const router = createBrowserRouter([
  {
    element: <Root />,
    errorElement: <NotFound />,
    children: [
      { index: true, element: <Landing /> },
      { path: "docs", loader: () => redirect(pages[0].path) },
      { path: "docs/*", loader: loadDoc, element: <Docs /> },
      { path: "internal/*", loader: loadDoc, element: <Docs /> },
    ],
  },
]);

const root = document.getElementById("root");
if (!root) {
  throw new Error("index.html has no #root");
}
createRoot(root).render(
  <StrictMode>
    <RouterProvider router={router} />
  </StrictMode>,
);
