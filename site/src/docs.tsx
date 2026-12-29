import {
  DocBrand,
  DocFooter,
  DocHeader,
  DocLayout,
  DocMain,
  DocNav,
  DocNavItem,
  DocSidebar,
  DocSidebarGroup,
  DocSidebarItem,
  DocSidebarTrigger,
  Prose,
  ThemeSwitcher,
} from "@visaldb/design";
import { type ComponentProps, type ComponentType, createContext, useContext } from "react";
import { data, Link, type LoaderFunctionArgs, useLoaderData } from "react-router";
import { DocTable, DocTableCell, DocTableHead } from "./doc-table";
import { pages, places, repository, sections } from "./pages";

/* The pages of pages.ts: Markdown files, each as a page in a DocLayout. */

/** Each file is loaded when its page is opened. */
const files = import.meta.glob<{ default: ComponentType<{ components: object }> }>([
  "../../docs/{sql,clients}.md",
  "../../docs/guide/**/*.md",
  "../internal/*.mdx",
]);
const images = import.meta.glob<string>(["../../docs/**/*.{svg,png}", "../internal/*.{svg,png}"], {
  eager: true,
  query: "?url",
  import: "default",
});

type Loaded = { page: (typeof pages)[number]; Content: ComponentType<{ components: object }> };

/** Before the page shows, so the one before it stays until this one is here. */
export async function loadDoc({ request }: LoaderFunctionArgs): Promise<Loaded> {
  const path = new URL(request.url).pathname.replace(/\/$/, "");
  const page = pages.find((page) => page.path === path);
  const load = page && files[page.file];
  if (!load) throw data(null, { status: 404 });
  return { page, Content: (await load()).default };
}

/** The page being read, which its links and images are relative to. */
const Page = createContext(pages[0]);

/**
 * A link as the file has it: to a page of the site, to a file on GitHub, or to somewhere else. What
 * is not on this site opens in a new window.
 */
function DocLink({ href = "", ...props }: ComponentProps<"a">) {
  const url = new URL(href, useContext(Page).source);
  const page = pages.find((page) => page.source === url.origin + url.pathname);
  return page ? (
    <Link to={page.path + url.hash} {...props} />
  ) : (
    <a href={url.href} target="_blank" rel="noopener" {...props} />
  );
}

function DocImage({ src = "", alt, ...props }: ComponentProps<"img">) {
  const page = useContext(Page);
  // The same step from the file of the page, among the files that the site has.
  const file = new URL(src, `file:///${page.file.replaceAll("../", "up/")}`).pathname;
  const image = images[file.slice(1).replaceAll("up/", "../")];
  return <img src={image ?? src} alt={alt} className="mx-auto max-w-full" {...props} />;
}

const components = {
  a: DocLink,
  img: DocImage,
  table: DocTable,
  th: DocTableHead,
  td: DocTableCell,
};

export function Docs() {
  const { page, Content } = useLoaderData<Loaded>();
  const section = sections.find((section) => section.label === page.section);
  return (
    <DocLayout>
      <title>{`${page.label} · Visal`}</title>
      <DocHeader>
        <DocSidebarTrigger />
        <DocBrand>
          <Link to="/">Visal</Link>
        </DocBrand>
        <DocNav>
          {places.map((place) => (
            <DocNavItem
              key={place.to}
              render={<Link to={place.to} />}
              active={place.label === page.section}
            >
              {place.label}
            </DocNavItem>
          ))}
          <DocNavItem href={repository} target="_blank" rel="noopener">
            GitHub
          </DocNavItem>
        </DocNav>
        <ThemeSwitcher className="ml-auto" />
      </DocHeader>
      <DocSidebar>
        {section?.groups.map((group) => (
          <DocSidebarGroup key={group.label} label={group.label}>
            {group.pages.map((other) => (
              <DocSidebarItem
                key={other.path}
                render={<Link to={other.path} />}
                active={other.path === page.path}
              >
                {other.label}
              </DocSidebarItem>
            ))}
          </DocSidebarGroup>
        ))}
      </DocSidebar>
      {/* A container, so that a line between two parts of a page can be as wide as this. */}
      <DocMain className="@container">
        <article className="mx-auto max-w-3xl">
          {/*
            Prose has no h4, and leaves code in a heading as it is. A link to a heading stops under
            the header. A line (--- in Markdown) goes from one edge of the main part to the other,
            past its padding of 1.5rem on each side, with the same room above and below.
          */}
          <Prose className="[&>:where(h1,h2,h3,h4)]:scroll-mt-20 [&>h4]:font-semibold [&>:where(h1,h2,h3,h4)_code]:font-mono [&>hr]:my-6 [&>hr]:ml-[calc(50%-50cqw-1.5rem)] [&>hr]:w-[calc(100cqw+3rem)] [&>hr]:max-w-none [&>hr+h2]:mt-0">
            <Page value={page}>
              <Content components={components} />
            </Page>
          </Prose>
        </article>
      </DocMain>
      <DocFooter>
        <span className="mr-auto">© 2026 Visal</span>
        <a href={page.source} target="_blank" rel="noopener">
          This page on GitHub
        </a>
      </DocFooter>
    </DocLayout>
  );
}
