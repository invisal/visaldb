/*
 * The pages of the site that are text, in two sections, each with its own sidebar.
 *
 * Docs is for those who use visaldb. Its pages are the files of ../../docs, which are also read
 * on GitHub, so the site has no copy of them. A file of docs that is not listed here is not on
 * the site, and a link to it goes to GitHub.
 *
 * Internal is a guide to how visaldb is built, written for the site, in ../internal.
 */

export const repository = "https://github.com/invisal/visaldb";

const contents = [
  {
    label: "Docs",
    /** Where its pages are on the site, where its files are from src, and in the repository. */
    path: "/docs",
    files: "../../docs/",
    directory: "docs/",
    groups: [
      {
        label: "Start",
        pages: [
          ["guide/getting-started.md", "Getting started"],
          ["sql.md", "SQL"],
          ["clients.md", "Tools for PostgreSQL"],
        ],
      },
      {
        label: "Time series",
        pages: [
          ["guide/timeseries/README.md", "Time series tables"],
          ["guide/timeseries/sensors.md", "Sensors"],
          ["guide/timeseries/server-metrics.md", "Server metrics"],
          ["guide/timeseries/api-requests.md", "API requests"],
          ["guide/timeseries/product-events.md", "Product events"],
          ["guide/timeseries/usage-billing.md", "Usage for billing"],
          ["guide/timeseries/vehicles.md", "Vehicles"],
        ],
      },
    ],
  },
  {
    label: "Internal",
    path: "/internal",
    files: "../internal/",
    directory: "site/internal/",
    groups: [
      {
        label: "Foundation",
        pages: [
          ["README.mdx", "Introduction"],
          ["key-value-store.mdx", "Key-value store"],
          ["page.mdx", "Page"],
          ["leaf-page.mdx", "Leaf page"],
          ["internal-page.mdx", "Internal page"],
          ["copy-on-write.mdx", "Copy on write"],
          ["split.mdx", "Page split"],
          ["transaction.mdx", "Transaction"],
          ["concurrent-writes.mdx", "Concurrent writes"],
        ],
      },
      {
        label: "Storage",
        pages: [
          ["log.mdx", "Log"],
          ["segment.mdx", "Segment"],
          ["object-storage.mdx", "Object storage"],
          ["cache.mdx", "Cache"],
          ["point-in-time-recovery.mdx", "Point in time recovery"],
          ["garbage-collection.mdx", "Garbage collection"],
        ],
      },
      {
        label: "Relational database",
        pages: [
          ["table.mdx", "Table"],
          ["key-encoding.mdx", "Key encoding"],
          ["row-encoding.mdx", "Row encoding"],
          ["indexes.mdx", "Index"],
          ["catalog.mdx", "Catalog"],
          ["query.mdx", "Query"],
        ],
      },
      {
        label: "Full text search",
        pages: [
          ["text-to-terms.mdx", "From a text to terms"],
          ["search-index.mdx", "What the index stores"],
          ["search-query.mdx", "How a query uses it"],
          ["ranking.mdx", "Ranking"],
        ],
      },
      {
        label: "Time series",
        pages: [
          ["time-series.mdx", "Time series table"],
          ["column-compression.mdx", "Column compression"],
          ["seal.mdx", "Seal"],
          ["reading-blocks.mdx", "Reading"],
          ["keep.mdx", "Keep"],
        ],
      },
      {
        label: "Query execution",
        pages: [
          ["execution-model.mdx", "Execution model"],
          ["scan.mdx", "Scan"],
          ["counting.mdx", "Count"],
          ["join.mdx", "Join"],
          ["sort-and-limit.mdx", "Sort"],
          ["group.mdx", "Group"],
          ["hops.mdx", "Hop from group to group"],
          ["subqueries.mdx", "Subquery"],
          ["update.mdx", "Update and delete"],
        ],
      },
      {
        label: "Query optimizer",
        pages: [
          ["why-optimize.mdx", "Why optimize"],
          ["constant-folding.mdx", "Constant folding"],
          ["pushdown.mdx", "Predicate pushdown"],
          ["projection.mdx", "Projection pushdown"],
          ["cost.mdx", "Cost-based optimization"],
          ["ranges.mdx", "Index selection"],
          ["order.mdx", "Sort elimination"],
          ["join-order.mdx", "Join order"],
        ],
      },
    ],
  },
] as const;

export const sections = contents.map((section) => ({
  label: section.label,
  groups: section.groups.map((group) => ({
    label: group.label,
    pages: group.pages.map(([file, label]) => ({
      label,
      section: section.label,
      /** What import.meta.glob calls the file. */
      file: section.files + file,
      /** The file on GitHub. Links in a page are relative to it. */
      source: `${repository}/blob/master/${section.directory}${file}`,
      /** `guide/timeseries/README.md` is at `/docs/guide/timeseries`. */
      path: `${section.path}/${file}`.replace(/(\/README)?\.mdx?$/, ""),
    })),
  })),
}));

export const pages = sections.flatMap((section) => section.groups.flatMap((group) => group.pages));

/** The links in the header of every page: each section, at its first page. */
export const places = sections.map((section) => ({
  label: section.label,
  to: section.groups[0].pages[0].path,
}));
