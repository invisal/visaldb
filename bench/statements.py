#!/usr/bin/env python3
"""Times one kind of statement after the other on visaldb and on PostgreSQL, and writes a report.

    python3 bench/statements.py --terminals 8 --seconds 2 --rounds 3

benchbase.py says how fast whole transactions are. This says which statements are slow. Both
databases run as servers on this computer and its disk, with the same client, which is pgbench
with prepared statements. It needs Docker, for PostgreSQL and pgbench, and Rust, to build visaldb.
The report goes to bench/target/statements.
"""

import argparse
import re
import shutil
import statistics
import subprocess
import sys

import benchbase
from benchbase import CACHE, POSTGRES, ROOT, Failed, Postgres, Visaldb, commit, cpu, wait_until

WORK = ROOT / "bench/target/statements"
# How often a statement runs in each transaction, so that BEGIN and COMMIT hardly matter.
REPEAT = 10
CUSTOMERS = 100_000
ORDERS = 20_000
LINES = 10

# Rows as wide as those of tpcc, which is where most of these statements are from.
TABLES = f"""
CREATE TABLE customers (
    area integer NOT NULL, id integer NOT NULL, name varchar(20) NOT NULL,
    street varchar(40) NOT NULL, city varchar(20) NOT NULL, phone varchar(20) NOT NULL,
    balance numeric(12, 2) NOT NULL, payments integer NOT NULL, since timestamp NOT NULL,
    data varchar(500) NOT NULL, PRIMARY KEY (area, id)
);
CREATE TABLE lines (
    order_id integer NOT NULL, number integer NOT NULL, item integer NOT NULL,
    quantity integer NOT NULL, amount numeric(8, 2) NOT NULL, info varchar(24) NOT NULL,
    PRIMARY KEY (order_id, number)
);
CREATE TABLE history (id bigint PRIMARY KEY, customer integer NOT NULL, info varchar(24) NOT NULL);
INSERT INTO customers SELECT id % 10, id, 'name' || id % ({CUSTOMERS} / 5), 'A street, number ' || id,
    'City ' || id % 100, '555-' || id, 10, 0, TIMESTAMP '2026-01-01 00:00:00', '{"some data " * 30}'
    FROM generate_series(1, {CUSTOMERS}) AS all_customers (id);
INSERT INTO lines SELECT o, n, (o * 7 + n * 13) % 1000, n, n * 1.5, 'information of a line'
    FROM generate_series(1, {ORDERS}) AS orders (o), generate_series(1, {LINES}) AS numbers (n);
CREATE INDEX customers_by_name ON customers (area, name);
"""

CUSTOMER = f"\\set id random(1, {CUSTOMERS})\n\\set area :id % 10\n"
ORDER = f"\\set id random(1, {ORDERS})\n"
# Never the same for two clients, or in two runs.
NEW = "\\set n :n + 1\n\\set id (:run * 1000 + :client_id) * 1000000000 + :n\n"
UPDATE = (
    "UPDATE customers SET balance = balance - 1.5, payments = payments + 1 "
    "WHERE area = :area AND id = :id;"
)
INSERT = "INSERT INTO history VALUES (:id, 5, 'information of a row');"

# The name, what comes before each statement, and the statement.
IN_TRANSACTION = [
    ("SELECT 1", "", "SELECT 1;"),
    ("SELECT a row by key, 2 columns", CUSTOMER,
     "SELECT name, balance FROM customers WHERE area = :area AND id = :id;"),
    ("SELECT a row by key, all columns", CUSTOMER,
     "SELECT * FROM customers WHERE area = :area AND id = :id;"),
    ("SELECT 5 rows by an index, sorted", CUSTOMER + f"\\set name :id % ({CUSTOMERS} / 5)\n",
     "SELECT * FROM customers WHERE area = :area AND name = 'name' || :name ORDER BY id;"),
    ("SELECT 10 rows by part of the key", ORDER,
     "SELECT item, quantity, amount FROM lines WHERE order_id = :id;"),
    ("SELECT sum of 10 rows", ORDER, "SELECT sum(amount) FROM lines WHERE order_id = :id;"),
    ("SELECT join, 200 rows with 200", ORDER,
     "SELECT count(DISTINCT l.item) FROM lines l JOIN customers c "
     "ON c.area = l.item % 10 AND c.id = l.item "
     "WHERE l.order_id >= :id AND l.order_id < :id + 20 AND c.payments < 10;"),
    ("INSERT a row", NEW, INSERT),
    ("UPDATE a row by key", CUSTOMER, UPDATE),
    ("SELECT FOR UPDATE, then UPDATE", CUSTOMER,
     "SELECT balance FROM customers WHERE area = :area AND id = :id FOR UPDATE;\n" + UPDATE),
    ("DELETE a row, INSERT it again", ORDER,
     "DELETE FROM lines WHERE order_id = :id AND number = 3;\n"
     "INSERT INTO lines VALUES (:id, 3, 5, 3, 4.5, 'information of a line');"),
]
# Each is a transaction of its own.
ALONE = [
    ("SELECT sum of all rows", "", "SELECT sum(amount), count(*) FROM lines;"),
    ("SELECT GROUP BY, all rows", "",
     "SELECT number, sum(quantity), avg(amount) FROM lines GROUP BY number ORDER BY number;"),
    ("BEGIN, SELECT a row, COMMIT", CUSTOMER,
     "BEGIN;\nSELECT name, balance FROM customers WHERE area = :area AND id = :id;\nCOMMIT;"),
    ("INSERT a row, with its commit", NEW, INSERT),
    ("UPDATE a row, with its commit", CUSTOMER, UPDATE),
]


def scripts():
    """The name of each kind, its script, and how many statements are in it."""
    for name, before, statement in IN_TRANSACTION:
        yield name, "BEGIN;\n" + f"{before}{statement}\n" * REPEAT + "COMMIT;\n", REPEAT
    for name, before, statement in ALONE:
        yield name, f"{before}{statement}\n", 1


def client(server, command, text):
    done = subprocess.run([
        "docker", "run", "--rm", "-i", "--network", "host", "-e", "PGPASSWORD=password", POSTGRES,
        *command, "-h", "127.0.0.1", "-p", str(server.port), "-U", "admin",
    ], input=text, capture_output=True, text=True, timeout=300)
    if done.returncode != 0:
        raise Failed(done.stderr.strip()[-300:])
    return done.stdout


def psql(server, text):
    return client(server, ["psql", "-v", "ON_ERROR_STOP=1", "-qAt", "-d", "postgres"], text)


def pgbench(server, script, clients, seconds, run):
    """Returns the transactions per second."""
    text = client(server, [
        "pgbench", "-n", "-M", "prepared", "-f", "/dev/stdin", "-c", str(clients),
        "-j", str(min(clients, 4)), "-T", str(seconds), "-D", "n=0", "-D", f"run={run}",
        "--max-tries=100", "postgres",
    ], script)
    # At most one for each client is one that had to try again when the time was over.
    failed = re.search(r"number of failed transactions: (\d+)", text)
    if failed and int(failed[1]) > clients:
        raise Failed(f"{failed[1]} transactions failed")
    return float(re.search(r"^tps = ([\d.]+)", text, re.M)[1])


def run(database, options):
    """Returns the statements per second, by the name of the kind and the number of clients."""
    directory = WORK / database.name
    directory.mkdir(parents=True)
    # The default is too little for so many reads in serializable transactions: they fail with
    # "out of shared memory".
    settings = ["max_pred_locks_per_transaction=4096"] if database is Postgres else []
    server = database(directory, *settings)
    rates = {}
    try:
        wait_until(server.is_ready, database.name)
        psql(server, TABLES)
        if database is Postgres:
            # visaldb is always serializable, and needs neither of the others.
            psql(server, "ALTER DATABASE postgres SET default_transaction_isolation = "
                 "'serializable';\nVACUUM ANALYZE;\nCHECKPOINT;")
        number = 0
        # Every kind once, and then all of them again, so that a slow moment does not hit all
        # the rounds of one kind.
        for _ in range(options.rounds):
            for name, script, count in scripts():
                for clients in [1, options.terminals]:
                    number += 1
                    found = rates.setdefault((name, clients), [])
                    if isinstance(found, Failed):
                        continue
                    try:
                        rate = pgbench(server, script, clients, options.seconds, number)
                        found.append(rate * count)
                    except Failed as error:
                        rates[name, clients] = error
                        print(f"  {name}, {clients} clients: {error}", flush=True)
    finally:
        server.stop()
        shutil.rmtree(directory / "data", ignore_errors=True)
    return {
        key: found if isinstance(found, Failed) else statistics.median(found)
        for key, found in rates.items()
    }


def report(ours, theirs, options):
    many = options.terminals
    lines = [
        f"### Statements: visaldb `{commit()}` and PostgreSQL {POSTGRES.split(':')[1]}",
        "",
        f"{cpu()}. The median of {options.rounds} rounds of {options.seconds} seconds. Both are "
        f"servers on the same computer as the clients, serializable, wait for the disk at each "
        f"commit, and have {CACHE} for pages.",
        "",
        f"| Statement | visaldb, 1 client | PostgreSQL | | visaldb, {many} clients | PostgreSQL | |",
        "|---|--:|--:|--:|--:|--:|--:|",
    ]
    for name, _, _ in scripts():
        cells = [name]
        for clients, show in [(1, microseconds), (many, per_second)]:
            pair = [ours[name, clients], theirs[name, clients]]
            cells += ["failed" if isinstance(rate, Failed) else show(rate) for rate in pair]
            works = not any(isinstance(rate, Failed) for rate in pair)
            cells.append(f"{pair[0] / pair[1]:.2f}x" if works else "")
        lines.append("| " + " | ".join(cells) + " |")
    lines += [
        "",
        f"With 1 client, how long a statement takes, with the way to the server and back. With "
        f"{many}, how many statements all clients together finish in a second. `2.00x` is twice "
        f"as fast as PostgreSQL. Statements without \"commit\" in the name run {REPEAT} times in "
        f"each transaction, so only a small part of BEGIN and COMMIT is in their time. That part "
        f"is larger for those that write.",
    ]
    return "\n".join(lines) + "\n"


def microseconds(rate):
    return f"{1e6 / rate:,.0f} µs"


def per_second(rate):
    return f"{rate:,.0f}/s"


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--terminals", type=int, default=8, help="clients at once")
    parser.add_argument("--seconds", type=int, default=2, help="for each measurement")
    parser.add_argument("--rounds", type=int, default=3)
    options = parser.parse_args()
    if options.terminals < 2:
        parser.error("--terminals must be at least 2, as 1 is always measured")

    subprocess.run(["cargo", "build", "--locked", "--release"], cwd=ROOT / "cli", check=True)
    shutil.rmtree(WORK, ignore_errors=True)
    results = []
    for database in [Visaldb, Postgres]:
        print(f"{database.name}...", flush=True)
        results.append(run(database, options))
    text = report(*results, options)
    (WORK / "report.md").write_text(text)
    print("\n" + text)
    return int(any(isinstance(rate, Failed) for rates in results for rate in rates.values()))


if __name__ == "__main__":
    sys.exit(main())
