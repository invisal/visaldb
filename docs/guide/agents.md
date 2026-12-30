# Agents

An agent, such as Claude, can use the server with MCP, the protocol that agents speak to tools.
The server answers it itself, at `/mcp` on the address of the admin pages, so there is nothing
else to install or run.

## Connect an agent

1. Open the admin pages, and **Users**.
2. Press **Connect an agent**. Choose a name for its user, what it may do, and where.
3. Copy what the page shows, and paste it where the agent is.

For Claude Code, that is one command in a terminal:

```sh
claude mcp add --transport http visaldb http://localhost:5480/mcp \
  --header "Authorization: Bearer vdb_..."
```

For other agents, it is the URL and the header, as their config for MCP wants them:

```json
{
  "mcpServers": {
    "visaldb": {
      "type": "http",
      "url": "http://localhost:5480/mcp",
      "headers": { "Authorization": "Bearer vdb_..." }
    }
  }
}
```

The token is shown once. The server only keeps what checks it, as for a password.

## What an agent may do

An agent is a user, with a role of its own. It may do what the role may do, and nothing else.

| Level | What the agent can do |
|---|---|
| Reader | Read, with `query`, `schema`, `reference`, `insights` and `status` |
| Editor | Also change data and tables with `execute`, and make branches |
| Admin | Everything, such as users, databases and `restore` |

- **Change it later** with **Edit** on the Users page, or with `GRANT` and `REVOKE`. The token
  stays the same.
- **Stop it** with **Remove token**, or by dropping its user. It counts at once.
- **Replace a token** that was lost, or seen by someone else, with **New token**. The one from
  before stops working.

Nobody knows the password of a user that was made for an agent, so it cannot log in with a
PostgreSQL client. A user that you made yourself can get a token as well, with **New token**.

## The tools

| Tool | What it does |
|---|---|
| `query` | Runs statements that only read. It refuses any other, whatever the role may do |
| `execute` | Runs statements that change something |
| `schema` | Shows how the tables, indexes, views and triggers were created |
| `branch` | Makes a branch, a copy of another one, as it is now or as it was at a time |
| `restore` | Puts a branch back to an earlier time, and keeps what it replaces as a branch |
| `reference` | The [SQL reference](../sql.md) of the version that runs, by topic |
| `insights` | The statements that took the most time in the last hours, with their calls and the rows they read |
| `status` | The version, the databases, what the agent is in each, and for an admin the last refused logins |

- `execute` needs no database for statements about databases and users, such as
  `CREATE DATABASE`.
- `query` and `execute` take a `branch`. The agent is told to try a change that could go wrong
  on a branch first, and only then on `main`.
- A result has at most 200 rows for an agent, and says so when there were more.
- All statements of one call together may take 60 seconds.
- There is no tool that drops a database. An admin agent can still run `DROP DATABASE` with
  `execute`.

## What to know

| Case | What happens |
|---|---|
| The server has no users | An agent needs no token, and may do everything. It only works at `localhost` or an address, as the admin pages do |
| The admin pages use a certificate that the server made | Agents refuse it. Give the server one that clients can check, with `"tls"` in its config |
| The agent runs somewhere else, such as claude.ai | The address of the admin pages has to be reachable from there. Signing in with OAuth is not there yet, so only clients that can send a header work |
| The admin pages are off | So is MCP |
