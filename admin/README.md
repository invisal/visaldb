# Admin pages

The pages that the server shows in a browser, at http://127.0.0.1:5480 by default. A
single-page app: React, React Router in the browser only, Tailwind, our design system
[`@visaldb/design`](https://www.npmjs.com/package/@visaldb/design) and TanStack Query. It only talks to the API of the server under `/api`, which `cli/src/serve/web.rs` serves.

```sh
pnpm install
pnpm dev      # at http://localhost:5173, with /api sent to a running server
pnpm check    # types and Biome
pnpm format
pnpm build    # into dist/
```

`pnpm dev` sends `/api` to `http://127.0.0.1:5480`; `VISALDB_ADMIN=http://127.0.0.1:5481 pnpm dev`
sends it to another server. Start one with a login, such as `VISALDB_PASSWORD=secret visaldb serve ./data`, whose user is
postgres.

Every request to `/api` must carry the header `X-VisalDB`, which `src/api.ts` adds.

## The design

Components, colors and sizes come from `@visaldb/design`, which has its own repository; its example
at `/database` is what these pages follow. Icons are from `@fluentui/react-icons`: 20px in
navigation, 16px in buttons. Those of tables, time series and queues are our own, in
`src/components/TableIcon.tsx`. `src/components` has only what the design system does not, such as
`Notice`, `Status` and `Segmented`, made with its colors.

pnpm refuses versions that are very new, so `pnpm-workspace.yaml` names the version of the design
system that may be used at once. Change it there too when you upgrade right after publishing.

## Changing rows

The Data view of a table is the `DataGrid` of the design system. If the table has a primary key,
cells can be changed, and rows added and deleted. Nothing is sent then: `src/staging.ts` keeps the
changes beside the rows, and the grid colors them. "Review and save" shows the SQL, in one
transaction, and runs it only when that is confirmed. The server does not turn text into a date or
a number, so `toSql` casts every value that is not text or a plain number to the type of its column.

## In the binary

`cargo build --features admin-ui` in `cli` puts `admin/dist` in the binary, so run `pnpm build`
first. Without the feature, which is the default, the server shows a page that says how to
build them, and building and testing the server needs no Node. CI and releases build with it.

## The API

All under `/api`, with the header `X-VisalDB`, and the cookie of a login if the server has users.

|                                               |                                                                                                                                                                                                                                                           |
| --------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `POST /login`, `POST /logout`, `GET /me`      | `{ user, password }`; who is logged in, whether that is an admin, and whether the server has users                                                                                                                                                        |
| `POST /me/password`                           | `{ current, password }`: a user changes their own password. This login stays, the others of the user end. Not for a user of the config, which `in_config` of `/me` says                                                                                   |
| `GET /roles`, `POST /roles`                   | Admins only, as are `/server`, `/usage`, `/load`, `/samples`, and creating and dropping databases. `{ name, password, admin, all_databases, databases: [{ name, level }] }`, with `reader`, `editor` or `null` as levels                                  |
| `PUT /roles/{name}`, `DELETE /roles/{name}`   | Replaces everything the user may do. Without `password`, that stays                                                                                                                                                                                       |
| `GET /server`                                 | `{ version, listen, tls, users, retention_seconds, settings_file, changed, storage }`: `storage` has `kind`, `flush`, and the path, or the bucket. `changed` has what the config says for each setting that is not as it says                             |
| `GET /usage`                                  | `{ memory_cache, disk_cache, disk }`: how full they are                                                                                                                                                                                                   |
| `PUT /settings/{name}`                        | `{ value }`: `"1GB"` for `memory_cache` or `disk_cache`, `"30s"` for `flush_interval`. Admins only. It changes at once, and the server keeps it in `settings_file` of `/server`, which counts over its config. `DELETE` goes back to what the config says |
| `GET /load?since=`                            | `{ cpu, memory, minutes }`: now, and each minute of the last day from `since` on. `null` if not on Linux                                                                                                                                                  |
| `GET /databases`                              | `{ storage, databases: [{ name, sessions }] }`: `storage` is `file`, `files` or `s3`, and only `s3` can go back in time                                                                                                                                   |
| `GET /samples`                                | What a new database can start with. The server downloads it from GitHub, and checks it                                                                                                                                                                    |
| `POST /databases`, `DELETE /databases/{name}` | `{ name, sample? }`; the same as CREATE and DROP DATABASE. `sample` is the ID of one, whose data is then in it                                                                                                                                            |
| `POST /databases/{name}/query`                | `{ sql, branch?, count? }`, any number of statements. With `count`, they show in the load. Returns `{ results, notices, error, rolled_back }`                                                                                                             |

Each query request is a session of its own: a transaction left open is rolled back, and
settings are refused. A result has `command`, `columns` (`name`, `type`), at most 1000 `rows`,
`row_count`, `truncated` and `changes`. Integers that JavaScript cannot hold exactly, decimals,
dates and the like are text, as PostgreSQL shows them. `error` has the `code` of PostgreSQL, the
`message`, and which `statement` failed; the statements after it did not run.
