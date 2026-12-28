# Site

The landing page at `/`, and the docs under `/docs`. A single-page app: React, React Router in
the browser only, Tailwind and our design system
[`@visaldb/design`](https://www.npmjs.com/package/@visaldb/design), whose `SiteLayout` the landing
page uses, and whose `DocLayout` and `Prose` the docs use.

```sh
pnpm install
pnpm dev      # at http://localhost:5173
pnpm check    # types and Biome
pnpm format
pnpm build    # into dist/
```

Every path has to answer with `dist/index.html`, as the browser does the routing.

## The docs

`src/pages.ts` lists the pages of both sections, and their order. Each section has its own
sidebar.

**Docs**, under `/docs`, is for those who use visaldb. Its pages are the Markdown files of
`../docs`, which are also read on GitHub. The site has no copy of them: `vite.config.ts` makes
each a component when the site is built. To add a page, write the file in `../docs` and add it
to the list. Links between the files work in both places. A link to a file that is not in the
list, such as a lesson or a page of `../docs/internals`, goes to GitHub.

**Internal**, under `/internal`, is a guide that builds visaldb again from scratch. It is written
for the site, as MDX in `internal/`, so a page can have drawings: those of `src/illustrations`,
which are copies from the examples of the design system. `../docs/internals` stays the reference, with every byte.

## The landing page

`src/landing.tsx` began as the `/landing` example of the design system, and `pixel-banner.tsx`
and `flush-scene.ts` are copies from there. The scene of the flush has a made-up server here.

## GitHub Actions

A change that is only in this directory starts no workflow: `ci.yml` ignores `site/**`. So run
`pnpm check` and `pnpm build` yourself before you push.
