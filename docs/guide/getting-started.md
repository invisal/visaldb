# Getting started

visaldb is one program. It is the server, it has the admin pages in it, and it also runs
statements without a server. There are no downloads yet, so you build it from the source.

## With Docker

```sh
git clone https://github.com/invisal/visaldb.git
cd visaldb
docker build -t visaldb .
docker run -d --name visaldb --stop-timeout 60 -v visaldb:/data \
  -p 127.0.0.1:5432:5432 -p 127.0.0.1:5480:5480 -e VISALDB_PASSWORD=secret visaldb
```

The first time, that makes the user `postgres`, an admin, and a database named `postgres`.
Without `VISALDB_PASSWORD` the server chooses the password, and `docker logs visaldb` shows it.

The server may wait 10 seconds for statements that run, and then writes its log into segments.
Docker kills a container after 10 seconds, which is why `--stop-timeout` says more.

## Connect

The server speaks the protocol of PostgreSQL, so any client of PostgreSQL works:

```sh
psql "host=localhost user=postgres dbname=postgres sslmode=require"
```

```sql
CREATE TABLE people (id INT PRIMARY KEY, name TEXT, age INT);
INSERT INTO people VALUES (1, 'Alice', 30), (2, 'Bopha', 27);
SELECT name FROM people WHERE age > 28;
```

The server makes its own certificate, which is why the client needs `sslmode=require`. The admin
pages are at <https://localhost:5480>, where the browser warns, as nobody vouches for that
certificate. Log in with the same user.

If a login is refused, `docker logs visaldb` says why. A client is told the same for a wrong
password and for a user that does not exist, and the log says which it is:

```
login refused from 172.17.0.1:51234: wrong password for user "app"
login refused from 172.17.0.1:51240: there is no user "ap"
```

Without psql, the server's own program does the same. In the container it finds the user and
the password by itself, so this is how an admin adds a database and a user:

```sh
docker exec visaldb visaldb query postgres://localhost "
  CREATE DATABASE shop;
  CREATE ROLE app LOGIN PASSWORD '...';
  GRANT editor ON DATABASE shop TO app"
```

From another computer, `visaldb query postgres://app@db.example.com/shop` asks for the password,
or takes it from `VISALDB_PASSWORD`. Without SQL it reads statements from you.

An agent such as Claude can use the server too: see [Agents](agents.md).

[SQL](../sql.md) lists the statements that work, and
[Tools for PostgreSQL](../clients.md) what tools such as DBeaver and psql can show.

## Without Docker

With Rust, and with Node and pnpm for the admin pages:

```sh
(cd admin && pnpm install && pnpm build)
(cd cli && cargo build --release --features admin-ui)
VISALDB_PASSWORD=secret cli/target/release/visaldb serve ./data
```

Clients connect to `127.0.0.1:5432`, and browsers to <http://127.0.0.1:5480>.
`visaldb --help` says the rest.

## In S3

A config says more than the options do, and can have the databases in S3. It is JSON:

```json
{
  "listen": "0.0.0.0:5432",
  "admin": { "listen": "0.0.0.0:5480" },
  "s3": { "bucket": "my-bucket", "region": "us-east-1", "local_path": "/data", "retention": "7d" }
}
```

The server finds the keys of S3 the usual way of AWS, such as in `AWS_ACCESS_KEY_ID` and
`AWS_SECRET_ACCESS_KEY`. For a storage that is not of AWS, `"endpoint"` says where it is. In
Docker, `local_path` has to be `/data`, and both addresses have to be at `0.0.0.0`:

```sh
docker run -d --name visaldb --stop-timeout 60 -v visaldb:/data \
  -v ./visaldb.json:/etc/visaldb.json:ro \
  -e AWS_ACCESS_KEY_ID=... -e AWS_SECRET_ACCESS_KEY=... -e VISALDB_PASSWORD=secret \
  -p 127.0.0.1:5432:5432 -p 127.0.0.1:5480:5480 visaldb serve /etc/visaldb.json
```

The config can be read-only, as here: the server never writes it. What the admin pages change,
such as the size of a cache, is in `/data/.settings.json`, and counts over the config.

It still needs the volume: the newest commits are only in the log there, until the next flush
uploads them. [Segments](../internals/03-segments.md) says how that works.

## Go back in time

A database can go back to an earlier time, in UTC, as long ago as `retention` says. That is an
hour, unless the config says more:

```sql
CREATE BRANCH look FROM main AT '2026-12-20 14:03';
RESTORE main TO '2026-12-20 14:03' KEEPING main_before;
```

The first makes a branch of that moment to look at, and the second takes `main` back to it, and
keeps what `main` was as `main_before`.
