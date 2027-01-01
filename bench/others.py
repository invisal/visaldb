"""The statements of statements.py on MySQL, SQLite and Turso, each next to visaldb.

    python3 bench/statements.py --against sqlite --terminals 8 --seconds 1 --rounds 3

pgbench cannot be the client here: MySQL has another protocol, and SQLite and Turso have no
server. So the client of both sides is `compare`, a program in Rust that does what pgbench does.

- MySQL is a server, so visaldb is its server too, and both are asked through their protocol.
- SQLite and Turso run inside the process that uses them. So does visaldb then, as a library,
  and the times are without a server and a network. They are far lower than with PostgreSQL.

The statements are written for PostgreSQL and visaldb. Where a database has other words for the
same, `Sqlite.translate` and `MySql.translate` write it that way. Where it has nothing for it,
the report says so.

It needs Rust, and for MySQL also Docker.
"""

import re
import shutil
import statistics
import subprocess

import benchbase
import statements
from benchbase import CACHE, ROOT, Failed, free_port, wait_until
from statements import CREATED, NAMES, NEW, NONE, TABLES, Missing

BENCH = ROOT / "bench"
MYSQL = "mysql:8.4"
BUILD = ["cargo", "build", "--locked", "--release", "--bin", "compare", "--features"]
# Turso changes the allocator of the whole program, so it has a build of its own.
BUILDS = {"compare": BENCH / "target", "turso": BENCH / "target/turso"}

# generate_series is not everywhere, so the rows come from a table of numbers.
SERIES = re.compile(r"generate_series\(1, (\d+)\) AS (\w+) \((\w+)\)")
JSON = re.compile(r"\(('\{\"kind\".*?)\)::jsonb", re.S)
WRITES = re.compile(r"\b(INSERT|UPDATE|DELETE)\b")
LOADED = ["customers", "orders", "lines", "documents", "users", "tickets", "comments"]


def numbers():
    """A table with the numbers that the tables are made of."""
    highest = max(int(found[1]) for found in SERIES.finditer(TABLES))
    rows = [f"({n})" for n in range(1, highest + 1)]
    inserts = [
        f"INSERT INTO numbers VALUES {', '.join(rows[start:start + 1000])};\n"
        for start in range(0, highest, 1000)
    ]
    return "CREATE TABLE numbers (n integer PRIMARY KEY);\n" + "".join(inserts)


def with_numbers(sql):
    return SERIES.sub(r"(SELECT n AS \3 FROM numbers WHERE n <= \1) AS \2", sql)


class Inside:
    """visaldb in the process of the client, as SQLite and Turso are."""

    name = "visaldb"
    database = "visaldb"
    build = "compare"
    begin = "BEGIN"
    analyze = ""

    def __init__(self, directory):
        (directory / "data").mkdir()
        self.place = str(directory / "data")

    def translate(self, sql):
        return sql

    def setup(self):
        return TABLES

    def version(self):
        return ""

    def is_ready(self):
        return True

    def memory(self):
        return None

    def stop(self):
        pass


class Server(statements.Visaldb):
    """The server of visaldb, asked by the same client as MySQL."""

    database = "wire"
    build = "compare"
    begin = "BEGIN"

    def __init__(self, directory):
        super().__init__(directory)
        self.place = f"host=127.0.0.1 port={self.port} user=admin password=password dbname=postgres"

    translate = Inside.translate
    setup = Inside.setup
    version = Inside.version


class Sqlite(Inside):
    name = "SQLite"
    database = "sqlite"
    # Not the one that waits until it writes: then two that read first could never both go on.
    begin_to_write = "BEGIN IMMEDIATE"
    analyze = "ANALYZE;\n"
    how = (
        "Both run in the process of the client, without a server and a network, and both wait "
        f"for the disk at each commit. visaldb has {CACHE} for pages. SQLite has a WAL and "
        f"synchronous = FULL, and {CACHE} for each connection, as they cannot share them. It "
        "does not count its memory, as that makes many clients that read slower than one. Only "
        "one of its clients can write at a time."
    )

    def __init__(self, directory):
        self.place = str(directory / "data.db")

    def translate(self, sql):
        for row in ["t", ":id"]:
            text = CREATED.format(t=row).removeprefix("CAST(").removesuffix(" AS timestamp)")
            text = re.sub(r"right\(('0' \|\| \([^()]*\)), 2\)", r"substr(\1, -2)", text)
            sql = sql.replace(CREATED.format(t=row), f"({text})")
        sql = JSON.sub(r"jsonb(\1)", with_numbers(sql))
        for postgres, sqlite in [
            ("TIMESTAMP '", "'"), ("data jsonb", "data blob"),
            # Only a key with this type is the number of the row.
            ("bigserial PRIMARY KEY", "INTEGER PRIMARY KEY"),
            ("BIGINT PRIMARY KEY", "INTEGER PRIMARY KEY"),
            (" ILIKE ", " LIKE "), ("now()", "datetime('now')"), (" FOR UPDATE", ""),
            ("CAST(created_at AS date)", "date(created_at)"),
        ]:
            sql = sql.replace(postgres, sqlite)
        if WRITES.search(sql):
            sql = sql.replace("BEGIN;", f"{self.begin_to_write};")
        return sql

    def setup(self):
        return numbers() + self.translate(TABLES) + "DROP TABLE numbers;\n" + self.analyze


class Turso(Sqlite):
    name = "Turso"
    database = "turso"
    build = "turso"
    how = Sqlite.how.replace("SQLite has a WAL and synchronous = FULL, and", "Turso has").replace(
        " It does not count its memory, as that makes many clients that read slower than one.", ""
    )

    def version(self):
        lock = (BENCH / "Cargo.lock").read_text()
        return re.search(r'name = "turso"\nversion = "(.*)"', lock)[1]


class MySql(Inside):
    name = "MySQL"
    database = "mysql"
    how = (
        f"Both are servers, wait for the disk at each commit, and have {CACHE} for pages. The "
        "client of both is the same program, which does what pgbench does. MySQL has its default "
        "isolation level, repeatable read."
    )
    # What it has by default, and `||` for texts as everywhere else.
    mode = (
        "ONLY_FULL_GROUP_BY,STRICT_TRANS_TABLES,NO_ZERO_IN_DATE,NO_ZERO_DATE,"
        "ERROR_FOR_DIVISION_BY_ZERO,NO_ENGINE_SUBSTITUTION,PIPES_AS_CONCAT"
    )
    analyze = "ANALYZE TABLE " + ", ".join(LOADED).replace("lines", "`lines`") + ";\n"

    def __init__(self, directory):
        self.port = free_port()
        self.container = f"visaldb-statements-{self.port}"
        self.log = directory / "server.txt"
        self.place = f"mysql://root:password@127.0.0.1:{self.port}/bench"
        subprocess.run([
            "docker", "run", "-d", "--name", self.container, "--network", "host",
            "-e", "MYSQL_ROOT_PASSWORD=password", "-e", "MYSQL_DATABASE=bench", MYSQL,
            "--bind-address=127.0.0.1", f"--port={self.port}", "--mysqlx=OFF",
            f"--innodb-buffer-pool-size={CACHE.removesuffix('B')}", f"--sql-mode={self.mode}",
        ], check=True, stdout=subprocess.DEVNULL)

    def translate(self, sql):
        if "RETURNING" in sql:
            raise Missing("no RETURNING")
        sql = JSON.sub(r"CAST(\1 AS JSON)", with_numbers(sql))
        for postgres, mysql in [
            ("TIMESTAMP '", "'"), ("data jsonb", "data json"),
            ("bigserial PRIMARY KEY", "BIGINT AUTO_INCREMENT PRIMARY KEY"),
            # `/` of two integers is not an integer there.
            (" / ", " DIV "), (" AS bigint)", " AS SIGNED)"),
            ("(lower(email))", "((lower(email)))"), ("->> 'kind'", "->> '$.kind'"),
            (" ILIKE ", " LIKE "),
            ("ON CONFLICT (customer) DO UPDATE SET", "ON DUPLICATE KEY UPDATE"),
        ]:
            sql = sql.replace(postgres, mysql)
        # Its TIMESTAMP ends in 2038 and depends on the time zone. And LINES is a word of its own.
        sql = re.sub(r"\btimestamp\b", "datetime", sql)
        return re.sub(r"\blines\b", "`lines`", sql)

    def setup(self):
        return numbers() + self.translate(TABLES) + "DROP TABLE numbers;\n" + self.analyze

    def version(self):
        return MYSQL.split(":")[1]

    def is_ready(self):
        # With an address, as the server that only creates the database has none.
        ping = ["mysqladmin", "ping", "-h127.0.0.1", f"-P{self.port}", "-uroot", "-ppassword"]
        asked = subprocess.run(["docker", "exec", self.container, *ping], capture_output=True)
        return asked.returncode == 0

    memory = statements.Postgres.memory
    stop = benchbase.Postgres.stop


AGAINST = {"mysql": (Server, MySql), "sqlite": (Inside, Sqlite), "turso": (Inside, Turso)}


def job(side, kinds):
    """What `compare` reads: the tables, and then each kind that the database has. Returns it
    with the kinds that are in it, and why the others are not."""
    parts, found, missing = [side.setup()], [], {}
    for key, (_, highest, sql, repeat) in kinds.items():
        try:
            sql = side.translate(sql)
        except Missing as error:
            missing[key] = error
            continue
        highest = {NEW: "new", NONE: "none"}.get(highest, highest)
        begin = getattr(side, "begin_to_write", side.begin) if WRITES.search(sql) else side.begin
        parts.append(f"@{highest}\t{repeat}\t{NAMES}\t{begin}\n{sql}\n")
        found.append(key)
    return "".join(parts), found, missing


def run(database, directory, options):
    """As `statements.run`: the statements per second by the group, the name of the kind and the
    number of clients, and the memory of a server. Then the rows that a transaction returned, and
    the version of the database."""
    directory.mkdir(parents=True)
    kinds = {
        (title, kind[0]): kind for title, kinds in statements.groups(options.only) for kind in kinds
    }
    side = database(directory)
    rates, rows, used = {}, {}, []
    try:
        wait_until(side.is_ready, side.name)
        text, found, missing = job(side, kinds)
        (directory / "job.txt").write_text(text)
        program = BUILDS[side.build] / "release/compare"
        numbers = map(str, [options.terminals, options.seconds, options.rounds])
        with open(directory / "compare.txt", "w") as log:
            process = subprocess.Popen(
                [program, side.database, side.place, *numbers],
                stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=log, text=True,
            )
            process.stdin.write(text)
            process.stdin.close()
            for line in process.stdout:
                if line.startswith("loaded"):
                    used.append(side.memory())
                    version = line.split(maxsplit=1)[1:]
                    continue
                index, clients, rate = line.split(maxsplit=2)
                key = (*found[int(index)], int(clients))
                if rate.startswith("failed"):
                    rates[key] = Failed(rate.removeprefix("failed").strip())
                    print(f"  {key[1]}, {clients} clients: {rates[key]}", flush=True)
                elif not isinstance(rates.setdefault(key, []), Failed):
                    rate, rows[key] = map(float, rate.split())
                    rates[key].append(rate * kinds[key[:2]][-1])
            if process.wait() != 0 or not used:
                reason = (directory / "compare.txt").read_text().strip()[-300:]
                raise Failed(f"{side.name} did not load: {reason}")
        used.append(side.memory())
        version = side.version() or (version[0].strip() if version else "")
    finally:
        side.stop()
        for data in [directory / "data", directory / "data.db"]:
            shutil.rmtree(data, ignore_errors=True)
        for file in directory.glob("data.db*"):
            file.unlink()
    rates = {
        key: found if isinstance(found, Failed) else statistics.median(found)
        for key, found in rates.items()
    }
    for key, error in missing.items():
        rates.update({(*key, clients): error for clients in [1, options.terminals]})
    return rates, rows, used, version


def main(options):
    ours, other = AGAINST[options.against]
    work = ROOT / f"bench/target/statements-{options.against}"
    if not options.no_build:
        if ours is Server:
            subprocess.run(benchbase.BUILD, cwd=ROOT / "cli", check=True)
        for build in {ours.build, other.build}:
            target = ["--target-dir", BUILDS[build]]
            subprocess.run([*BUILD, build, *target], cwd=BENCH, check=True)
    shutil.rmtree(work, ignore_errors=True)
    results, rows, used = {}, [], {}
    for database in [ours, other]:
        print(f"{database.name}...", flush=True)
        directory = work / database.name.lower()
        results[database.name], found, used[database.name], version = run(
            database, directory, options
        )
        rows.append(found)
    # They differ a little where the ID is random. More says that the statements are not the same.
    for key in rows[0].keys() & rows[1].keys():
        here, there = rows[0][key], rows[1][key]
        if abs(here - there) > 0.1 * max(here, there):
            print(f"  {key[1]}, {key[2]} clients: {here:.1f} rows in visaldb, {there:.1f} in "
                  f"{other.name}", flush=True)
    if None in used[ours.name]:
        used = {}
    text = statements.report(results, used, options, f"{other.name} {version}", other.how)
    (work / "report.md").write_text(text)
    print("\n" + text)
    rates = [rate for database in results.values() for rate in database.values()]
    return int(any(isinstance(rate, Failed) and not isinstance(rate, Missing) for rate in rates))
