# Admin pages

The pages that the server shows in a browser, at http://127.0.0.1:5480 by default. A
single-page app: React, React Router in the browser only, Tailwind, Kumo and TanStack Query.
It only talks to the API of the server under `/api`, which `cli/src/serve/web.rs` serves.

```sh
pnpm install
pnpm dev      # at http://localhost:5173, with /api sent to a running server
pnpm check    # types and Biome
pnpm format
pnpm build    # into dist/
```

`pnpm dev` sends `/api` to `http://127.0.0.1:5480`; `VISALDB_ADMIN=http://127.0.0.1:5481 pnpm dev`
sends it to another server. Start one with a config, such as:

```json
{ "files": "data", "users": [{ "user": "app", "password": "secret" }] }
```

Every request to `/api` must carry the header `X-VisalDB`, which `src/api.ts` adds.
