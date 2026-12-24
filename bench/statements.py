#!/usr/bin/env python3
"""Times one kind of statement after the other on visaldb, PostgreSQL and SQLite, and writes a
report.

    python3 bench/statements.py --terminals 8 --seconds 1 --rounds 3

benchbase.py says how fast whole transactions are. This says which statements are slow. All run
on this computer and its disk, one database after the other, with prepared statements. visaldb
and PostgreSQL are servers, with pgbench as the client. SQLite is a library, so nothing goes to a
server and back: src/bin/sqlite.rs calls it.

PostgreSQL has its default isolation level, read committed, as most people use it. visaldb is
always serializable, which promises more, and so is SQLite.

It needs Docker, for PostgreSQL and pgbench, and Rust, for the others. The report goes to
bench/target/statements.
"""

import argparse
import re
import shutil
import statistics
import subprocess
import sys

import benchbase
from benchbase import CACHE, POSTGRES, ROOT, Failed, commit, cpu, wait_until

WORK = ROOT / "bench/target/statements"
SQLITE = ROOT / "bench/target/release/sqlite"
# How often the small statements run in each transaction, so that BEGIN and COMMIT hardly matter.
REPEAT = 10
CUSTOMERS = 100_000
ORDERS = 20_000
LINES = 10
DOCUMENTS = 2_000

# A small shop. SERIES(n, 5) has the numbers 1 to 5 in the column n.
TABLES = f"""
CREATE TABLE customers (
    area integer NOT NULL, id integer NOT NULL, name varchar(20) NOT NULL,
    email varchar(40) NOT NULL, street varchar(40) NOT NULL, city varchar(20) NOT NULL,
    balance numeric(12, 2) NOT NULL, payments integer NOT NULL, since timestamp NOT NULL,
    data varchar(500) NOT NULL, PRIMARY KEY (area, id)
);
CREATE TABLE orders (
    id integer PRIMARY KEY, customer integer NOT NULL, day integer NOT NULL,
    status varchar(10) NOT NULL, total numeric(10, 2) NOT NULL
);
CREATE TABLE lines (
    order_id integer NOT NULL, number integer NOT NULL, item integer NOT NULL,
    quantity integer NOT NULL, amount numeric(8, 2) NOT NULL, info varchar(24) NOT NULL,
    PRIMARY KEY (order_id, number)
);
CREATE TABLE documents (
    id integer PRIMARY KEY, version integer NOT NULL, data jsonb NOT NULL, body text NOT NULL
);
CREATE TABLE history (id BIGINT PRIMARY KEY, customer integer NOT NULL, info varchar(24) NOT NULL);
CREATE TABLE events (id BIGINT PRIMARY KEY, customer integer NOT NULL, kind varchar(24) NOT NULL);
CREATE TABLE visits (customer integer PRIMARY KEY, visits integer NOT NULL);
INSERT INTO customers SELECT id % 10, id, 'name' || (id % ({CUSTOMERS} / 5)),
    'user' || id || '@example.com', 'A street, number ' || id, 'City ' || (id % 100), 10, 0,
    TIMESTAMP '2026-01-01 00:00:00', '{"some data " * 30}'
    FROM SERIES(id, {CUSTOMERS});
INSERT INTO orders SELECT o, 1 + o % ({ORDERS} / 10), (o * 37) % 365, 'status' || (o % 4), o % 1000
    FROM SERIES(o, {ORDERS});
INSERT INTO lines SELECT o, n, (o * 7 + n * 13) % 1000, n, n * 1.5, 'information of a line'
    FROM SERIES(o, {ORDERS}), SERIES(n, {LINES});
INSERT INTO documents SELECT d, 1, ('{{"kind": "k' || (d % 10) || '", "tags": ["a", "b"], "size": '
    || d || '}}')::jsonb, d || '{"A long text. " * 700}'
    FROM SERIES(d, {DOCUMENTS});
CREATE UNIQUE INDEX customers_by_email ON customers (email);
CREATE INDEX customers_by_name ON customers (area, name);
CREATE INDEX orders_by_customer ON orders (customer, day);
CREATE INDEX events_by_customer ON events (customer);
CREATE INDEX events_by_kind ON events (kind, customer);
"""

# The highest random ID in a statement, or that each has a new one, or that it has none.
ANY_CUSTOMER, ANY_ORDER, ANY_DOCUMENT, NEW, NONE = CUSTOMERS, ORDERS, DOCUMENTS, 0, None

UPDATE = (
    "UPDATE customers SET balance = balance - 1.5, payments = payments + 1 "
    "WHERE area = :area AND id = :id;"
)
INSERT = "INSERT INTO history VALUES (:id, 5, 'information of a row');"
INSERT_MANY = (
    "INSERT INTO history SELECT CAST(:id AS bigint) * 1000 + id, customer, 'many rows' "
    "FROM orders WHERE id <= 1000;"
)

# The title of each group, how often its statements run in a transaction, and the statements: the
# name, the ID, and the SQL, with each statement in a line. `:area` and `:name` are those of the
# customer `:id`. An UPDATE must change the row each time, as SQLite does not write it otherwise.
GROUPS = [
    ("Find a few rows", REPEAT, [
        ("SELECT 1, without a table", NONE, "SELECT 1;"),
        ("A row by key, 2 columns", ANY_CUSTOMER,
         "SELECT name, balance FROM customers WHERE area = :area AND id = :id;"),
        ("A row by key, all columns", ANY_CUSTOMER,
         "SELECT * FROM customers WHERE area = :area AND id = :id;"),
        ("A key that is not there", ANY_CUSTOMER,
         "SELECT name, balance FROM customers WHERE area = 10 AND id = :id;"),
        ("A row by a unique index", ANY_CUSTOMER,
         "SELECT id, name, balance FROM customers WHERE email = 'user' || :id || '@example.com';"),
        ("5 rows by an index, sorted", ANY_CUSTOMER,
         "SELECT * FROM customers WHERE area = :area AND name = 'name' || :name ORDER BY id;"),
        ("10 rows by part of the key", ANY_ORDER,
         "SELECT item, quantity, amount FROM lines WHERE order_id = :id;"),
        ("5 rows by a list of keys", ORDERS - 100,
         "SELECT * FROM orders WHERE id IN (:id, :id + 9, :id + 27, :id + 55, :id + 81);"),
        ("The last 10 rows", NONE, "SELECT * FROM orders ORDER BY id DESC LIMIT 10;"),
        ("The next page: 20 rows after a key", ORDERS - 100,
         "SELECT * FROM orders WHERE id > :id ORDER BY id LIMIT 20;"),
        ("A value in JSON", ANY_DOCUMENT,
         "SELECT data ->> 'kind' FROM documents WHERE id = :id;"),
        ("A text of 9 KB", ANY_DOCUMENT, "SELECT body FROM documents WHERE id = :id;"),
    ]),
    # visaldb knows how many rows are in each part of a tree, so it does not read what it only
    # counts or skips.
    ("Count and skip", 1, [
        ("COUNT(*), all 200,000 rows", NONE, "SELECT count(*) FROM lines;"),
        ("COUNT(*), 50,000 rows by a range of the key", ORDERS - 5000,
         "SELECT count(*) FROM lines WHERE order_id >= :id AND order_id < :id + 5000;"),
        ("COUNT(*), 10,000 rows by an index", ANY_CUSTOMER,
         "SELECT count(*) FROM customers WHERE area = :area AND name >= 'name';"),
        ("COUNT(*), a condition without an index", NONE,
         "SELECT count(*) FROM lines WHERE quantity = 3;"),
        ("COUNT(DISTINCT), 200,000 rows", NONE, "SELECT count(DISTINCT item) FROM lines;"),
        ("10 rows after OFFSET 100,000", NONE,
         "SELECT * FROM lines ORDER BY order_id, number LIMIT 10 OFFSET 100000;"),
    ]),
    ("Read many rows", 1, [
        ("1,000 rows by a range of the key", ORDERS - 100,
         "SELECT * FROM lines WHERE order_id >= :id AND order_id < :id + 100;"),
        ("Sum of 10 rows", ANY_ORDER, "SELECT sum(amount) FROM lines WHERE order_id = :id;"),
        ("Sum of 200,000 rows", NONE, "SELECT sum(amount) FROM lines;"),
        ("MIN and MAX of a key", NONE, "SELECT min(id), max(id) FROM orders;"),
        ("GROUP BY, 200,000 rows in 10 groups", NONE,
         "SELECT number, sum(quantity), avg(amount) FROM lines GROUP BY number ORDER BY number;"),
        ("GROUP BY, 20,000 rows in 2,000 groups", NONE,
         "SELECT customer, sum(total) FROM orders GROUP BY customer HAVING sum(total) > 9000;"),
        ("DISTINCT, 20,000 rows", NONE, "SELECT DISTINCT status FROM orders;"),
        ("The first 10 of 20,000, without an index", NONE,
         "SELECT * FROM orders ORDER BY total DESC, id LIMIT 10;"),
        ("Sort 20,000 rows, without an index", NONE,
         "SELECT id, total FROM orders ORDER BY total, id;"),
        ("LIKE 'start%', 100,000 rows with an index", NONE,
         "SELECT id FROM customers WHERE email LIKE 'user5000%';"),
        ("LIKE '%part%', 100,000 rows", NONE,
         "SELECT id FROM customers WHERE street LIKE '%number 5000%';"),
        ("row_number(), 20,000 rows", NONE,
         "SELECT id FROM (SELECT id, row_number() OVER (PARTITION BY customer ORDER BY day, id) "
         "AS n FROM orders) AS numbered WHERE n = 1;"),
    ]),
    ("Join", 1, [
        ("An order and its 10 lines", ANY_ORDER,
         "SELECT o.day, o.status, l.item, l.amount FROM orders o JOIN lines l "
         "ON l.order_id = o.id WHERE o.id = :id;"),
        ("LEFT JOIN, 10 orders of a customer", ORDERS // 10,
         "SELECT c.name, o.id, o.total FROM customers c LEFT JOIN orders o ON o.customer = c.id "
         "WHERE c.area = :area AND c.id = :id ORDER BY o.day, o.id;"),
        ("A count for each of 10 orders, in SELECT", ORDERS // 10,
         "SELECT o.id, (SELECT count(*) FROM lines l WHERE l.order_id = o.id) FROM orders o "
         "WHERE o.customer = :id;"),
        ("200 rows with 200", ORDERS - 20,
         "SELECT count(DISTINCT l.item) FROM lines l JOIN customers c "
         "ON c.area = l.item % 10 AND c.id = l.item "
         "WHERE l.order_id >= :id AND l.order_id < :id + 20 AND c.payments >= 0;"),
        ("EXISTS, for 10,000 rows", ANY_CUSTOMER,
         "SELECT count(*) FROM customers c WHERE c.area = :area AND EXISTS "
         "(SELECT 1 FROM orders o WHERE o.customer = c.id AND o.day < 100);"),
        ("IN (SELECT), 20,000 rows", NONE,
         "SELECT count(*) FROM orders WHERE id IN (SELECT order_id FROM lines WHERE item = 7);"),
        ("20,000 rows with 200,000, GROUP BY", NONE,
         "SELECT o.status, sum(l.amount) FROM orders o JOIN lines l ON l.order_id = o.id "
         "GROUP BY o.status ORDER BY o.status;"),
    ]),
    ("Write a row, without its commit", REPEAT, [
        ("INSERT", NEW, INSERT),
        ("INSERT, with 2 indexes", NEW,
         "INSERT INTO events VALUES (:id, CAST(:id AS bigint) % 1000, 'kind of an event');"),
        ("INSERT ON CONFLICT DO UPDATE", ANY_CUSTOMER,
         "INSERT INTO visits VALUES (:id, 1) "
         "ON CONFLICT (customer) DO UPDATE SET visits = visits.visits + 1;"),
        ("UPDATE", ANY_CUSTOMER, UPDATE),
        ("UPDATE of a column in an index", ANY_ORDER,
         "UPDATE orders SET day = (day + 1) % 365 WHERE id = :id;"),
        ("UPDATE next to a text of 9 KB", ANY_DOCUMENT,
         "UPDATE documents SET version = version + 1 WHERE id = :id;"),
        ("SELECT FOR UPDATE, then UPDATE", ANY_CUSTOMER,
         "SELECT balance FROM customers WHERE area = :area AND id = :id FOR UPDATE;\n" + UPDATE),
        # Not a row that is there, as two clients could take the same. PostgreSQL then inserts it
        # twice, and fails.
        ("INSERT, then DELETE", NEW, INSERT + "\nDELETE FROM history WHERE id = :id;"),
    ]),
    ("Transactions, with their commit", 1, [
        ("BEGIN, SELECT a row, COMMIT", ANY_CUSTOMER,
         "BEGIN;\nSELECT name, balance FROM customers WHERE area = :area AND id = :id;\nCOMMIT;"),
        ("INSERT a row", NEW, INSERT),
        ("UPDATE a row", ANY_CUSTOMER, UPDATE),
        ("INSERT 1,000 rows", NEW, INSERT_MANY),
        ("UPDATE 100 rows", ORDERS - 10,
         "UPDATE lines SET amount = amount + 1 WHERE order_id >= :id AND order_id < :id + 10;"),
        ("INSERT 1,000 rows, DELETE them", NEW,
         f"BEGIN;\n{INSERT_MANY}\nDELETE FROM history WHERE id > CAST(:id AS bigint) * 1000 "
         "AND id <= CAST(:id AS bigint) * 1000 + 1000;\nCOMMIT;"),
    ]),
]


class Visaldb(benchbase.Visaldb):
    def load(self):
        load_server(self)

    def rate(self, *arguments):
        return pgbench(self, *arguments)


class Postgres(benchbase.Postgres):
    def load(self):
        load_server(self)
        # The others have nothing like this to do.
        psql(self, "VACUUM ANALYZE;\nCHECKPOINT;")

    def rate(self, *arguments):
        return pgbench(self, *arguments)


class Sqlite:
    name = "SQLite"

    def __init__(self, directory):
        (directory / "data").mkdir()
        self.file = directory / "data/sqlite.db"

    def is_ready(self):
        return True

    def stop(self):
        pass

    def load(self):
        series = (
            r"(WITH RECURSIVE s (\1) AS (SELECT 1 UNION ALL SELECT \1 + 1 FROM s WHERE \1 < \2) "
            r"SELECT \1 FROM s)"
        )
        tables = re.sub(r"SERIES\((\w+), (\d+)\)", series, TABLES)
        # It has no type for a time. And only an INTEGER can be the key of the table itself.
        tables = tables.replace("TIMESTAMP '", "'").replace("BIGINT PRIMARY", "INTEGER PRIMARY")
        # JSON is a text.
        tables = tables.replace("::jsonb", "")
        output(["cargo", "build", "--locked", "--release", "--bin", "sqlite"], cwd=ROOT / "bench")
        output([SQLITE, self.file, "load"], tables + "ANALYZE;")

    def rate(self, kind, clients, seconds, number):
        _, highest, statements, repeat = kind
        # Whoever writes has the whole database, so there is nothing for FOR UPDATE to lock. It
        # must say so at the start, or it can fail later.
        script = "NEXT\n" + statements.replace(" FOR UPDATE;", ";") + "\n"
        if repeat > 1:
            script = f"BEGIN;\n{script * repeat}COMMIT;\n"
        if re.search("INSERT|UPDATE|DELETE", statements):
            script = script.replace("BEGIN;", "BEGIN IMMEDIATE;")
        numbers = [highest or 0, clients, seconds, number]
        return float(output([SQLITE, self.file, "run", *map(str, numbers)], script))


def output(command, text="", **options):
    done = subprocess.run(
        command, input=text, capture_output=True, text=True, timeout=300, **options
    )
    if done.returncode != 0:
        raise Failed(done.stderr.strip()[-300:])
    return done.stdout


def client(server, command, text):
    return output([
        "docker", "run", "--rm", "-i", "--network", "host", "-e", "PGPASSWORD=password", POSTGRES,
        *command, "-h", "127.0.0.1", "-p", str(server.port), "-U", "admin",
    ], text)


def psql(server, text):
    return client(server, ["psql", "-v", "ON_ERROR_STOP=1", "-qAt", "-d", "postgres"], text)


def load_server(server):
    psql(server, re.sub(r"SERIES\((\w+), (\d+)\)", r"generate_series(1, \2) AS s\1 (\1)", TABLES))


def pgbench(server, kind, clients, seconds, number):
    """Returns the transactions per second."""
    _, highest, statements, repeat = kind
    if highest == NEW:
        # Never the same for two clients, or in two runs.
        variables = "\\set n :n + 1\n\\set id (:run * 1000 + :client_id) * 1000000000 + :n\n"
    elif highest is NONE:
        variables = ""
    else:
        variables = (
            f"\\set id random(1, {highest})\n\\set area :id % 10\n"
            f"\\set name :id % ({CUSTOMERS} / 5)\n"
        )
    script = f"{variables}{statements}\n"
    if repeat > 1:
        script = f"BEGIN;\n{script * repeat}COMMIT;\n"
    text = client(server, [
        "pgbench", "-n", "-M", "prepared", "-f", "/dev/stdin", "-c", str(clients),
        "-j", str(min(clients, 4)), "-T", str(seconds), "-D", "n=0", "-D", f"run={number}",
        "--max-tries=100", "postgres",
    ], script)
    # At most one for each client is one that had to try again when the time was over.
    failed = re.search(r"number of failed transactions: (\d+)", text)
    if failed and int(failed[1]) > clients:
        raise Failed(f"{failed[1]} transactions failed")
    return float(re.search(r"^tps = ([\d.]+)", text, re.M)[1])


def groups(only):
    """The groups, with only the kinds that have `only` in their name or that of the group."""
    for title, repeat, kinds in GROUPS:
        found = [
            (*kind, repeat) for kind in kinds if only.lower() in f"{title}: {kind[0]}".lower()
        ]
        if found:
            yield title, found


def run(database, options):
    """Returns the statements per second, by the group, the name of the kind and the number
    of clients."""
    directory = WORK / database.name
    directory.mkdir(parents=True)
    server = database(directory)
    rates = {}
    try:
        wait_until(server.is_ready, database.name)
        server.load()
        number = 0
        ways = [
            (title, kind, clients)
            for title, kinds in groups(options.only)
            for kind in kinds
            for clients in [1, options.terminals]
        ]
        # Every kind once, and then all of them again, so that a slow moment does not hit all
        # the rounds of one kind.
        for _ in range(options.rounds):
            for title, kind, clients in ways:
                number += 1
                found = rates.setdefault((title, kind[0], clients), [])
                if isinstance(found, Failed):
                    continue
                try:
                    rate = server.rate(kind, clients, options.seconds, number)
                    found.append(rate * kind[-1])
                except Failed as error:
                    rates[title, kind[0], clients] = error
                    print(f"  {kind[0]}, {clients} clients: {error}", flush=True)
    finally:
        server.stop()
        shutil.rmtree(directory / "data", ignore_errors=True)
    return {
        key: found if isinstance(found, Failed) else statistics.median(found)
        for key, found in rates.items()
    }


def report(results, options):
    many = options.terminals
    lines = [
        f"### Statements: visaldb `{commit()}`, PostgreSQL {POSTGRES.split(':')[1]} and SQLite",
        "",
        f"{cpu()}. The median of {options.rounds} x {options.seconds} s for each number. All "
        f"wait for the disk at each commit, and have {CACHE} for pages. PostgreSQL has its default "
        f"isolation level. SQLite is a library in the program, so nothing goes to a server and "
        f"back: `SELECT 1` shows how much that is. `2.00x` is twice as fast as PostgreSQL.",
    ]
    for clients, show, title in [
        (1, microseconds, "1 client: the time of a statement, so less is better"),
        (many, per_second, f"{many} clients: statements of all together, so more is better"),
    ]:
        lines += [
            "",
            f"**{title}**",
            "",
            "| Statement | " + " | ".join(results) + " |",
            "|---" + "|--:" * len(results) + "|",
        ]
        for group, kinds in groups(options.only):
            lines.append(f"| **{group}** |" + " |" * len(results))
            for name, *_ in kinds:
                rates = {
                    database: rate[group, name, clients] for database, rate in results.items()
                }
                lines.append(f"| {name} | " + " | ".join(cells(rates, show)) + " |")
    small = " and ".join(f'"{title}"' for title, repeat, _ in GROUPS if repeat > 1)
    lines += [
        "",
        f"The statements of {small} run {REPEAT} times in each transaction, so only a small part "
        f"of BEGIN and COMMIT is in their time. That part is larger for those that write.",
    ]
    return "\n".join(lines) + "\n"


def cells(rates, show):
    """The rate of each database, and for visaldb how that is next to PostgreSQL."""
    for database, rate in rates.items():
        if isinstance(rate, Failed):
            yield "failed"
        elif database == Visaldb.name and not isinstance(rates[Postgres.name], Failed):
            yield f"{show(rate)} ({rate / rates[Postgres.name]:.2f}x)"
        else:
            yield show(rate)


def microseconds(rate):
    time = 1e6 / rate
    return f"{time:,.0f} µs" if time >= 10 else f"{time:.1f} µs"


def per_second(rate):
    return f"{rate:,.0f}/s"


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--terminals", type=int, default=8, help="clients at once")
    parser.add_argument("--seconds", type=int, default=1, help="for each measurement")
    parser.add_argument("--rounds", type=int, default=3)
    parser.add_argument("--only", default="", help="those with this in the name, such as UPDATE")
    options = parser.parse_args()
    if options.terminals < 2:
        parser.error("--terminals must be at least 2, as 1 is always measured")
    if not list(groups(options.only)):
        parser.error("--only fits no kind of statement")

    subprocess.run(["cargo", "build", "--locked", "--release"], cwd=ROOT / "cli", check=True)
    shutil.rmtree(WORK, ignore_errors=True)
    results = {}
    for database in [Visaldb, Postgres, Sqlite]:
        print(f"{database.name}...", flush=True)
        results[database.name] = run(database, options)
    text = report(results, options)
    (WORK / "report.md").write_text(text)
    print("\n" + text)
    rates = [rate for database in results.values() for rate in database.values()]
    return int(any(isinstance(rate, Failed) for rate in rates))


if __name__ == "__main__":
    sys.exit(main())
