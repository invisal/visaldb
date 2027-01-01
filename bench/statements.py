#!/usr/bin/env python3
"""Times one kind of statement after the other on visaldb and PostgreSQL, and writes a report.

    python3 bench/statements.py --terminals 8 --seconds 1 --rounds 3

benchbase.py says how fast whole transactions are. This says which statements are slow. Both
run on this computer and its disk, one after the other, with prepared statements and pgbench as
the client. timeseries.py compares time series tables with TimescaleDB.

With --against mysql, sqlite or turso, the same statements run on that database in place of
PostgreSQL, and the report is one of its own. others.py says how.

With --memory, it shows instead how much memory each statement of visaldb needs, and how many rows
it reads. That needs no Docker, and takes a few seconds. Add --plans to see why.

PostgreSQL has its default isolation level, read committed, as most people use it. visaldb is
always serializable, which promises more.

It needs Docker, for PostgreSQL and pgbench, and Rust, to build visaldb. The report goes to
bench/target/statements, and with --against to bench/target/statements-mysql and so on.
"""

import argparse
import re
import shutil
import statistics
import subprocess
import sys
from pathlib import Path

import benchbase
from benchbase import CACHE, POSTGRES, ROOT, Failed, commit, cpu, wait_until

WORK = ROOT / "bench/target/statements"
# How often the small statements run in each transaction, so that BEGIN and COMMIT hardly matter.
REPEAT = 10
CUSTOMERS = 100_000
ORDERS = 20_000
LINES = 10
DOCUMENTS = 2_000
TEAMS = 200
USERS = 10_000
TICKETS = 100_000
# `:name` in a statement is one of these.
NAMES = CUSTOMERS // 5

# When the ticket `t` was created: later for a higher number. Without functions for dates, as
# visaldb has none.
CREATED = (
    "CAST('2026-' || right('0' || (1 + {t} / 10000), 2) || '-' "
    "|| right('0' || (1 + {t} % 10000 / 400), 2) || ' ' || right('0' || ({t} % 400 / 20), 2) "
    "|| ':' || right('0' || ({t} % 20), 2) || ':00' AS timestamp)"
)

# A small shop.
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
INSERT INTO customers SELECT id % 10, id, 'name' || (id % {CUSTOMERS // 5}),
    'user' || id || '@example.com', 'A street, number ' || id, 'City ' || (id % 100), 10, 0,
    TIMESTAMP '2026-01-01 00:00:00', '{"some data " * 30}'
    FROM generate_series(1, {CUSTOMERS}) AS sid (id);
INSERT INTO orders SELECT o, 1 + o % {ORDERS // 10}, (o * 37) % 365, 'status' || (o % 4), o % 1000
    FROM generate_series(1, {ORDERS}) AS so (o);
INSERT INTO lines SELECT o, n, (o * 7 + n * 13) % 1000, n, n * 1.5, 'information of a line'
    FROM generate_series(1, {ORDERS}) AS so (o), generate_series(1, {LINES}) AS sn (n);
INSERT INTO documents SELECT d, 1, ('{{"kind": "k' || (d % 10) || '", "tags": ["a", "b"], "size": '
    || d || '}}')::jsonb, d || '{"A long text. " * 700}'
    FROM generate_series(1, {DOCUMENTS}) AS sd (d);
CREATE UNIQUE INDEX customers_by_email ON customers (email);
CREATE INDEX customers_by_name ON customers (area, name);
CREATE INDEX orders_by_customer ON orders (customer, day);
CREATE INDEX events_by_customer ON events (customer);
CREATE INDEX events_by_kind ON events (kind, customer);
"""

# A help desk that many teams use, for what the pages of an app ask all day. Of 100 tickets, 90
# are closed, 6 open, 3 wait and 1 is new. One of 50 is deleted, which only sets a column.
TABLES += f"""
CREATE TABLE users (
    id bigserial PRIMARY KEY, team integer NOT NULL, name varchar(40) NOT NULL,
    email varchar(60) NOT NULL, created_at timestamp NOT NULL
);
CREATE TABLE tickets (
    id bigserial PRIMARY KEY, team integer NOT NULL, author bigint NOT NULL, assignee bigint,
    status varchar(10) NOT NULL, title varchar(100) NOT NULL, body text NOT NULL,
    created_at timestamp NOT NULL, updated_at timestamp NOT NULL, deleted_at timestamp
);
CREATE TABLE comments (
    id bigserial PRIMARY KEY, ticket bigint NOT NULL, author bigint NOT NULL,
    body text NOT NULL, created_at timestamp NOT NULL
);
CREATE TABLE drafts (
    id bigserial PRIMARY KEY, ticket bigint NOT NULL, author bigint NOT NULL,
    body text NOT NULL, created_at timestamp NOT NULL
);
INSERT INTO users (team, name, email, created_at)
    SELECT u % {TEAMS}, 'User ' || u, 'User' || u || '@Example.com', TIMESTAMP '2026-01-01'
    FROM generate_series(1, {USERS}) AS su (u);
INSERT INTO tickets (team, author, assignee, status, title, body, created_at, updated_at,
    deleted_at)
    SELECT t % {TEAMS}, 1 + t * 7 % {USERS}, CASE WHEN t % 3 = 0 THEN NULL ELSE 1 + t % 500 END,
    CASE WHEN t / {TEAMS} % 100 < 90 THEN 'closed' WHEN t / {TEAMS} % 100 < 96 THEN 'open'
    WHEN t / {TEAMS} % 100 < 99 THEN 'waiting' ELSE 'new' END,
    'Problem ' || (t * 31 % 1000) || ' with the printer', '{"It does not print. " * 15}',
    {CREATED.format(t="t")}, TIMESTAMP '2026-12-01', CASE WHEN t / {TEAMS} % 50 = 7 THEN
    TIMESTAMP '2026-12-02' ELSE NULL END
    FROM generate_series(1, {TICKETS}) AS st (t);
INSERT INTO comments (ticket, author, body, created_at)
    SELECT 1 + c * 7 % {TICKETS}, 1 + c % {USERS}, '{"Did you turn it on? " * 5}', TIMESTAMP '2026-12-01'
    FROM generate_series(1, {2 * TICKETS}) AS sc (c);
CREATE UNIQUE INDEX users_by_email ON users (lower(email));
CREATE INDEX tickets_by_team ON tickets (team, created_at);
CREATE INDEX tickets_by_status ON tickets (status);
CREATE INDEX tickets_by_author ON tickets (author);
CREATE INDEX comments_by_ticket ON comments (ticket, created_at);
CREATE INDEX drafts_by_ticket ON drafts (ticket);
"""

# The highest random ID in a statement, or that each has a new one, or that it has none.
ANY_CUSTOMER, ANY_ORDER, ANY_DOCUMENT, NEW, NONE = CUSTOMERS, ORDERS, DOCUMENTS, 0, None
ANY_TEAM, ANY_USER, ANY_TICKET = TEAMS - 1, USERS, TICKETS - 1

UPDATE = (
    "UPDATE customers SET balance = balance - 1.5, payments = payments + 1 "
    "WHERE area = :area AND id = :id;"
)
INSERT = "INSERT INTO history VALUES (:id, 5, 'information of a row');"
INSERT_MANY = (
    "INSERT INTO history SELECT CAST(:id AS bigint) * 1000 + id, customer, 'many rows' "
    "FROM orders WHERE id <= 1000;"
)

TICKET_COLUMNS = "t.id, t.title, t.status, t.created_at"
COMMENTS_OF_20 = ", ".join(f":id + {n * 11}" for n in range(20))

# The groups are by how a statement gets its rows, as that says what is slow. The title of each
# group, how often its statements run in a transaction, and the statements: the name, the ID, and
# the SQL, with each statement in a line. `:area` and `:name` are those of the customer `:id`.
GROUPS = [
    ("Lookup", REPEAT, [
        ("SELECT 1, without a table", NONE, "SELECT 1;"),
        ("SELECT 2 columns of a row by key", ANY_CUSTOMER,
         "SELECT name, balance FROM customers WHERE area = :area AND id = :id;"),
        ("SELECT * of a row by key", ANY_CUSTOMER,
         "SELECT * FROM customers WHERE area = :area AND id = :id;"),
        ("SELECT by a key that is not there", ANY_CUSTOMER,
         "SELECT name, balance FROM customers WHERE area = 10 AND id = :id;"),
        ("SELECT a value in JSON (->>) by key", ANY_DOCUMENT,
         "SELECT data ->> 'kind' FROM documents WHERE id = :id;"),
        ("SELECT a text of 9 KB by key", ANY_DOCUMENT,
         "SELECT body FROM documents WHERE id = :id;"),
        ("WHERE key IN (5 keys)", ORDERS - 100,
         "SELECT * FROM orders WHERE id IN (:id, :id + 9, :id + 27, :id + 55, :id + 81);"),
        ("WHERE a column with a unique index = a value", ANY_CUSTOMER,
         "SELECT id, name, balance FROM customers WHERE email = 'user' || :id || '@example.com';"),
        ("WHERE lower(column) = a value, with an index on it", ANY_USER,
         "SELECT id, team, name FROM users WHERE lower(email) = 'user' || :id || '@example.com';"),
    ]),
    ("Scan with the key: a few rows", REPEAT, [
        ("WHERE first column of the key = a value, 10 rows", ANY_ORDER,
         "SELECT item, quantity, amount FROM lines WHERE order_id = :id;"),
        ("SUM, WHERE first column of the key = a value, 10 rows", ANY_ORDER,
         "SELECT sum(amount) FROM lines WHERE order_id = :id;"),
        ("ORDER BY key DESC LIMIT 10", NONE, "SELECT * FROM orders ORDER BY id DESC LIMIT 10;"),
        ("WHERE key > a value ORDER BY key LIMIT 20", ORDERS - 100,
         "SELECT * FROM orders WHERE id > :id ORDER BY id LIMIT 20;"),
        ("MIN and MAX of the key", NONE, "SELECT min(id), max(id) FROM orders;"),
    ]),
    ("Scan with the key: many rows", 1, [
        ("WHERE key in a range, 1,000 rows", ORDERS - 100,
         "SELECT * FROM lines WHERE order_id >= :id AND order_id < :id + 100;"),
        ("COUNT(*), WHERE key in a range, 50,000 rows", ORDERS - 5000,
         "SELECT count(*) FROM lines WHERE order_id >= :id AND order_id < :id + 5000;"),
    ]),
    ("Scan with an index: a few rows", REPEAT, [
        ("WHERE by an index, ORDER BY another column, 5 rows", ANY_CUSTOMER,
         "SELECT * FROM customers WHERE area = :area AND name = 'name' || :name ORDER BY id;"),
        ("WHERE by an index, ORDER BY DESC LIMIT 20", ANY_TEAM,
         f"SELECT {TICKET_COLUMNS} FROM tickets t WHERE t.team = :id AND t.deleted_at IS NULL "
         "ORDER BY t.created_at DESC, t.id DESC LIMIT 20;"),
        ("WHERE by an index and before a row, ORDER BY DESC LIMIT 20", ANY_TICKET,
         f"SELECT {TICKET_COLUMNS} FROM tickets t WHERE t.team = :id % {TEAMS} "
         f"AND (t.created_at < {CREATED.format(t=':id')} "
         f"OR t.created_at = {CREATED.format(t=':id')} AND t.id < :id) "
         "ORDER BY t.created_at DESC, t.id DESC LIMIT 20;"),
        ("WHERE by an index, ORDER BY DESC LIMIT 20 OFFSET 100", ANY_TEAM,
         f"SELECT {TICKET_COLUMNS} FROM tickets t WHERE t.team = :id AND t.deleted_at IS NULL "
         "ORDER BY t.created_at DESC, t.id DESC LIMIT 20 OFFSET 100;"),
        ("WHERE indexed column IN (20 values), ORDER BY, 40 rows", TICKETS - 300,
         f"SELECT * FROM comments WHERE ticket IN ({COMMENTS_OF_20}) ORDER BY ticket, created_at;"),
        ("COUNT(*), WHERE by an index AND a column IS NULL, 500 rows", ANY_TEAM,
         "SELECT count(*) FROM tickets WHERE team = :id AND deleted_at IS NULL;"),
        ("GROUP BY, WHERE by an index, 500 rows in 4 groups", ANY_TEAM,
         "SELECT status, count(*) FROM tickets WHERE team = :id GROUP BY status;"),
        ("ILIKE '%part%', WHERE by an index, 500 rows", ANY_TEAM,
         "SELECT id, title FROM tickets WHERE team = :id AND title ILIKE '%problem 12%' "
         "ORDER BY created_at DESC LIMIT 20;"),
        ("LIKE 'start%' with an index, 11 of 100,000 rows", NONE,
         "SELECT id FROM customers WHERE email LIKE 'user5000%';"),
    ]),
    ("Scan with an index: many rows", 1, [
        ("COUNT(*), WHERE by a range of an index, 10,000 rows", ANY_CUSTOMER,
         "SELECT count(*) FROM customers WHERE area = :area AND name >= 'name';"),
        ("COUNT(*), WHERE indexed column = a value, 6,000 rows", NONE,
         "SELECT count(*) FROM tickets WHERE status = 'open';"),
    ]),
    # visaldb knows how many rows are in each part of a tree, so it does not read what it only
    # counts or skips.
    ("Full scan", 1, [
        ("COUNT(*) of all 200,000 rows", NONE, "SELECT count(*) FROM lines;"),
        ("ORDER BY key LIMIT 10 OFFSET 100,000", NONE,
         "SELECT * FROM lines ORDER BY order_id, number LIMIT 10 OFFSET 100000;"),
        ("COUNT(*), WHERE a column without an index, 200,000 rows", NONE,
         "SELECT count(*) FROM lines WHERE quantity = 3;"),
        ("SUM of 200,000 rows", NONE, "SELECT sum(amount) FROM lines;"),
        ("COUNT(DISTINCT) of 200,000 rows", NONE, "SELECT count(DISTINCT item) FROM lines;"),
        ("LIKE '%part%', 100,000 rows", NONE,
         "SELECT id FROM customers WHERE street LIKE '%number 5000%';"),
    ]),
    ("Sort", 1, [
        ("ORDER BY without an index, LIMIT 10 of 20,000 rows", NONE,
         "SELECT * FROM orders ORDER BY total DESC, id LIMIT 10;"),
        ("ORDER BY without an index, 20,000 rows", NONE,
         "SELECT id, total FROM orders ORDER BY total, id;"),
        ("row_number() OVER (PARTITION BY, ORDER BY), 20,000 rows", NONE,
         "SELECT id FROM (SELECT id, row_number() OVER (PARTITION BY customer ORDER BY day, id) "
         "AS n FROM orders) AS numbered WHERE n = 1;"),
    ]),
    # The last five have an index in the order of their groups.
    ("Group by", 1, [
        ("DISTINCT without an index, 20,000 rows in 4 groups", NONE,
         "SELECT DISTINCT status FROM orders;"),
        ("GROUP BY without an index, 200,000 rows in 10 groups", NONE,
         "SELECT number, sum(quantity), avg(amount) FROM lines GROUP BY number ORDER BY number;"),
        ("GROUP BY with HAVING, 20,000 rows in 2,000 groups", NONE,
         "SELECT customer, sum(total) FROM orders GROUP BY customer HAVING sum(total) > 9000;"),
        ("DISTINCT of an indexed column, 100,000 rows in 4 groups", NONE,
         "SELECT DISTINCT status FROM tickets;"),
        ("GROUP BY an indexed column, COUNT(*), 100,000 rows in 4 groups", NONE,
         "SELECT status, count(*) FROM tickets GROUP BY status;"),
        ("GROUP BY an indexed column, MAX of its next column, 200 groups", NONE,
         "SELECT team, max(created_at) FROM tickets GROUP BY team;"),
        ("GROUP BY an indexed column, ORDER BY COUNT(*) DESC LIMIT 10", NONE,
         "SELECT team, count(*) FROM tickets GROUP BY team ORDER BY count(*) DESC, team LIMIT 10;"),
        ("GROUP BY CAST(timestamp AS date), WHERE a month, 10,000 rows", NONE,
         "SELECT CAST(created_at AS date), count(*) FROM tickets WHERE created_at >= '2026-05-01' "
         "AND created_at < '2026-06-01' GROUP BY CAST(created_at AS date) ORDER BY 1;"),
    ]),
    ("Join: a few rows", REPEAT, [
        ("JOIN by key, a row with its 10 rows", ANY_ORDER,
         "SELECT o.day, o.status, l.item, l.amount FROM orders o JOIN lines l "
         "ON l.order_id = o.id WHERE o.id = :id;"),
        ("LEFT JOIN by an index, a row with 10 rows, ORDER BY", ORDERS // 10,
         "SELECT c.name, o.id, o.total FROM customers c LEFT JOIN orders o ON o.customer = c.id "
         "WHERE c.area = :area AND c.id = :id ORDER BY o.day, o.id;"),
        ("COUNT(*) in a subquery in SELECT, for 10 rows", ORDERS // 10,
         "SELECT o.id, (SELECT count(*) FROM lines l WHERE l.order_id = o.id) FROM orders o "
         "WHERE o.customer = :id;"),
        ("JOIN and LEFT JOIN by key, ORDER BY key DESC LIMIT 20", NONE,
         f"SELECT {TICKET_COLUMNS}, a.name, b.name FROM tickets t JOIN users a ON a.id = t.author "
         "LEFT JOIN users b ON b.id = t.assignee WHERE t.status = 'open' "
         "ORDER BY t.id DESC LIMIT 20;"),
        ("JOIN by key, ORDER BY an index DESC LIMIT 20", ANY_TEAM,
         f"SELECT {TICKET_COLUMNS}, a.name FROM tickets t JOIN users a ON a.id = t.author "
         "WHERE t.team = :id ORDER BY t.created_at DESC LIMIT 20;"),
        ("LEFT JOIN, GROUP BY, COUNT, ORDER BY key DESC LIMIT 20 of 500", ANY_TEAM,
         "SELECT t.id, t.title, count(c.id) FROM tickets t LEFT JOIN comments c "
         "ON c.ticket = t.id WHERE t.team = :id GROUP BY t.id ORDER BY t.id DESC LIMIT 20;"),
    ]),
    ("Join: many rows", 1, [
        ("JOIN by key, 200 rows with 200", ORDERS - 20,
         "SELECT count(DISTINCT l.item) FROM lines l JOIN customers c "
         "ON c.area = l.item % 10 AND c.id = l.item "
         "WHERE l.order_id >= :id AND l.order_id < :id + 20 AND c.payments >= 0;"),
        ("NOT EXISTS (subquery by an index), for 500 rows", ANY_TEAM,
         "SELECT count(*) FROM tickets t WHERE t.team = :id "
         "AND NOT EXISTS (SELECT 1 FROM comments c WHERE c.ticket = t.id);"),
        ("EXISTS (subquery by an index), for 10,000 rows", ANY_CUSTOMER,
         "SELECT count(*) FROM customers c WHERE c.area = :area AND EXISTS "
         "(SELECT 1 FROM orders o WHERE o.customer = c.id AND o.day < 100);"),
        ("IN (SELECT without an index), 20,000 rows", NONE,
         "SELECT count(*) FROM orders WHERE id IN (SELECT order_id FROM lines WHERE item = 7);"),
        ("JOIN by key with GROUP BY, 20,000 rows with 200,000", NONE,
         "SELECT o.status, sum(l.amount) FROM orders o JOIN lines l ON l.order_id = o.id "
         "GROUP BY o.status ORDER BY o.status;"),
        ("JOIN by an index, GROUP BY, ORDER BY COUNT(*) DESC LIMIT 10", NONE,
         "SELECT u.name, count(*) FROM tickets t JOIN users u ON u.id = t.author "
         "GROUP BY u.id, u.name ORDER BY count(*) DESC, u.id LIMIT 10;"),
    ]),
    # The drafts, and the body of a ticket, are read by nothing above, as more runs of the faster
    # database would then leave it with other rows to read.
    ("Write a row, without its commit", REPEAT, [
        ("INSERT", NEW, INSERT),
        ("INSERT, with 2 indexes", NEW,
         "INSERT INTO events VALUES (:id, CAST(:id AS bigint) % 1000, 'kind of an event');"),
        ("INSERT ... RETURNING id", ANY_TICKET,
         "INSERT INTO drafts (ticket, author, body, created_at) "
         "VALUES (:id, 5, 'Now it works', now()) RETURNING id;"),
        ("INSERT of 10 rows", ANY_TICKET,
         "INSERT INTO drafts (ticket, author, body, created_at) VALUES "
         + ", ".join(["(:id, 5, 'Now it works', now())"] * 10) + ";"),
        ("INSERT ON CONFLICT DO UPDATE", ANY_CUSTOMER,
         "INSERT INTO visits VALUES (:id, 1) "
         "ON CONFLICT (customer) DO UPDATE SET visits = visits.visits + 1;"),
        ("UPDATE of 2 columns by key", ANY_CUSTOMER, UPDATE),
        ("UPDATE of a column in an index", ANY_ORDER,
         "UPDATE orders SET day = (day + 1) % 365 WHERE id = :id;"),
        ("UPDATE of a row with a text of 9 KB", ANY_DOCUMENT,
         "UPDATE documents SET version = version + 1 WHERE id = :id;"),
        ("UPDATE ... RETURNING, of 2 columns by key", ANY_TICKET,
         "UPDATE tickets SET body = 'It prints now', updated_at = now() WHERE id = :id "
         "RETURNING id, status, updated_at;"),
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


# How both ran, for the report.
HOW = (
    f"Both wait for the disk at each commit, and have {CACHE} for pages. PostgreSQL has its "
    f"default isolation level."
)


class Missing(Failed):
    """The database has no such statement. The text says what it has not."""


class Visaldb(benchbase.Visaldb):
    def load(self):
        load_server(self)

    def rate(self, *arguments):
        return pgbench(self, *arguments)

    def memory(self):
        """The bytes that are its own. What Linux keeps of files does not count, as it can go."""
        status = Path(f"/proc/{self.process.pid}/status").read_text()
        return int(re.search(r"^RssAnon:\s+(\d+) kB", status, re.M)[1]) * 1024


class Postgres(benchbase.Postgres):
    def load(self):
        load_server(self)
        # visaldb has nothing like this to do.
        psql(self, "VACUUM ANALYZE;\nCHECKPOINT;")

    def rate(self, *arguments):
        return pgbench(self, *arguments)

    def memory(self):
        """The same for all of its processes, with what they share."""
        show = ["docker", "exec", self.container, "cat", "/sys/fs/cgroup/memory.stat"]
        found = dict(line.split() for line in output(show).splitlines())
        return int(found["anon"]) + int(found["shmem"])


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
    psql(server, TABLES)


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
            f"\\set name :id % {NAMES}\n"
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
    of clients. And the memory of the server, with the data and at the end."""
    directory = WORK / database.name
    directory.mkdir(parents=True)
    server = database(directory)
    rates = {}
    try:
        wait_until(server.is_ready, database.name)
        server.load()
        used = [server.memory()]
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
        used.append(server.memory())
    finally:
        server.stop()
        shutil.rmtree(directory / "data", ignore_errors=True)
    rates = {
        key: found if isinstance(found, Failed) else statistics.median(found)
        for key, found in rates.items()
    }
    return rates, used


def example(sql, highest):
    """The statements with values in place of the variables, in the middle of what is there."""
    number = 1_000_000_007 if highest == NEW else (highest or 2) // 2 + 1
    values = {"id": number, "area": number % 10, "name": number % NAMES}
    return re.sub(r"(?<![:\w]):(id|area|name)\b", lambda found: str(values[found[1]]), sql)


def memory(options):
    """Runs each kind once in a process that counts what it allocates and reads."""
    parts = [TABLES]
    for title, kinds in groups(options.only):
        parts.append(f"@{title}\n\n")
        parts += [f"@{name}\n{example(sql, highest)}\n" for name, highest, sql, _ in kinds]
    # The limit is so that a mistake cannot take the memory of the whole computer.
    limit = "ulimit -v 4194304 && exec"
    command = "cargo run --locked --release --quiet --bin memory --"
    subprocess.run(
        f"cargo build --locked --release --quiet --bin memory && {limit} "
        f"{command} {'plans' if options.plans else ''}",
        input="".join(parts), text=True, shell=True, cwd=ROOT / "bench", check=True,
    )


def report(results, used, options, other=f"PostgreSQL {POSTGRES.split(':')[1]}", how=HOW):
    """`results` has visaldb first. `other` is the second database with its version, and `how`
    says how both ran. `used` is empty where there is no server."""
    many = options.terminals
    lines = [
        f"### Statements: visaldb `{commit()}` and {other}",
        "",
        f"{cpu()}. The median of {options.rounds} x {options.seconds} s for each number. {how} "
        f"The last column is the speed of visaldb next to {list(results)[1]}: `2.00x` is "
        f"twice as fast, `0.50x` half as fast.",
    ]
    for clients, show, title in [
        (1, microseconds, "1 client: the time of a statement, so less is better"),
        (many, per_second, f"{many} clients: statements of all together, so more is better"),
    ]:
        lines += [
            "",
            f"**{title}**",
            "",
            "| Statement | " + " | ".join(results) + " | Speed |",
            "|---" + "|--:" * len(results) + "|:--|",
        ]
        for group, kinds in groups(options.only):
            lines.append(f"| **{group}** |" + " |" * (len(results) + 1))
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
    if not used:
        return "\n".join(lines) + "\n"
    lines += [
        "",
        "**Memory of the server, without what Linux keeps of its files**",
        "",
        "| | " + " | ".join(used) + " |",
        "|---" + "|--:" * len(used) + "|",
    ]
    for moment, bytes_used in zip(["With the data", "After all statements"], zip(*used.values())):
        cells_of = " | ".join(f"{each / 2**20:,.0f} MB" for each in bytes_used)
        lines.append(f"| {moment} | {cells_of} |")
    return "\n".join(lines) + "\n"


def cells(rates, show):
    """The rate of each database, and then how that of visaldb, the first, is next to the other."""
    for rate in rates.values():
        if isinstance(rate, Missing):
            yield str(rate)
        else:
            yield "failed" if isinstance(rate, Failed) else show(rate)
    if any(isinstance(rate, Failed) for rate in rates.values()):
        yield ""
    else:
        ours, other = rates.values()
        yield speed(ours / other)


def speed(ratio):
    # Less than 5% is not more than the noise.
    word = "Same" if 0.95 < ratio < 1.05 else "Faster" if ratio > 1 else "**Slower**"
    return f"{ratio:.2f}x {word}"


def microseconds(rate):
    time = 1e6 / rate
    return f"{time:,.0f} µs" if time >= 10 else f"{time:.1f} µs"


def per_second(rate):
    return f"{rate:,.0f}/s"


def main():
    import others
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--terminals", type=int, default=8, help="clients at once")
    parser.add_argument("--seconds", type=int, default=1, help="for each measurement")
    parser.add_argument("--rounds", type=int, default=3)
    parser.add_argument("--no-build", action="store_true", help="use the server as it is built")
    parser.add_argument("--only", default="", help="those with this in the name, such as UPDATE")
    parser.add_argument("--memory", action="store_true",
                        help="instead, show the memory and the rows read for each, only visaldb")
    parser.add_argument("--plans", action="store_true", help="with --memory: also the plans")
    parser.add_argument("--against", default="postgresql", choices=["postgresql", *others.AGAINST],
                        help="the database next to visaldb")
    options = parser.parse_args()
    if options.terminals < 2:
        parser.error("--terminals must be at least 2, as 1 is always measured")
    if not list(groups(options.only)):
        parser.error("--only fits no kind of statement")
    if options.memory:
        memory(options)
        return 0

    if options.against != "postgresql":
        return others.main(options)
    if not options.no_build:
        subprocess.run(benchbase.BUILD, cwd=ROOT / "cli", check=True)
    shutil.rmtree(WORK, ignore_errors=True)
    results, used = {}, {}
    for database in [Visaldb, Postgres]:
        print(f"{database.name}...", flush=True)
        results[database.name], used[database.name] = run(database, options)
    text = report(results, used, options)
    (WORK / "report.md").write_text(text)
    print("\n" + text)
    rates = [rate for database in results.values() for rate in database.values()]
    return int(any(isinstance(rate, Failed) for rate in rates))


if __name__ == "__main__":
    # As the module that others.py imports, so that there is only one of it.
    import statements
    sys.exit(statements.main())
