#!/usr/bin/env python3
"""Times a queue in three ways, and writes a report: a queue table of visaldb, a normal table
of visaldb, and a table of PostgreSQL that is read with FOR UPDATE SKIP LOCKED.

    python3 bench/queue.py --seconds 10 --rounds 3

Each client takes the message that waits longest, deletes it, and adds one, again and again.
So the report says how many messages go through the queue in a second. The queue has 10,000
messages before it starts, and stays that long.

All run on this computer and its disk, one after the other, with prepared statements and pgbench
as the client, as statements.py does. PostgreSQL has its default isolation level.

With --open, one more client begins a transaction, reads the queue, and does nothing more
until the end. In PostgreSQL the rows that were deleted since then cannot be removed, which is
how a queue in a table gets slow.

It needs Docker, for PostgreSQL and pgbench, and Rust, to build visaldb. The report goes to
bench/target/queue.
"""

import argparse
import re
import shutil
import statistics
import subprocess
import sys

import benchbase
from benchbase import CACHE, POSTGRES, ROOT, Failed, commit, cpu, wait_until
from statements import client, psql

WORK = ROOT / "bench/target/queue"
WAITING = 10_000
# As long as a message often is.
BODY = "a message of about fifty bytes, as a job often is"
ADD = f"INSERT INTO jobs (kind, body) VALUES ('email', '{BODY}');"

# A table that is used as a queue, as it is done without one. The index finds the next message.
TABLE = """
CREATE TABLE jobs (
    id bigserial PRIMARY KEY, visible_at timestamptz NOT NULL DEFAULT now(),
    attempts integer NOT NULL DEFAULT 0, kind text, body text
);
CREATE INDEX jobs_next ON jobs (visible_at, id);
"""
FILL = (
    f"INSERT INTO jobs (kind, body) SELECT 'email', '{BODY}' "
    f"FROM generate_series(1, {WAITING}) AS s (i);"
)
NEXT = "SELECT id FROM jobs WHERE visible_at <= now() ORDER BY visible_at, id LIMIT 1"


def in_table(lock):
    """The statements for a table, where `lock` is what the query for the next message ends
    with."""
    return {
        "each": (
            "UPDATE jobs SET visible_at = now() + interval '30 seconds', attempts = attempts + 1 "
            f"WHERE id = ({NEXT}{lock}) RETURNING id \\aset\n"
            "DELETE FROM jobs WHERE id = :id;"
        ),
        "together": f"BEGIN;\nDELETE FROM jobs WHERE id = ({NEXT}{lock});\nCOMMIT;",
    }


class Table(benchbase.Visaldb):
    name = "visaldb, normal table"
    create = TABLE
    statements = in_table("")


class Queue(benchbase.Visaldb):
    name = "visaldb, queue table"
    create = "CREATE QUEUE TABLE jobs (kind TEXT, body TEXT) LEASE 30 SECONDS;"
    statements = {
        "each": "TAKE 1 FROM jobs \\aset\nDELETE FROM jobs WHERE receipt = :receipt;",
        "together": (
            "BEGIN;\nTAKE 1 FROM jobs \\aset\nDELETE FROM jobs WHERE receipt = :receipt;\nCOMMIT;"
        ),
    }


class Postgres(benchbase.Postgres):
    name = "PostgreSQL, SKIP LOCKED"
    create = TABLE
    statements = in_table(" FOR UPDATE SKIP LOCKED")


DATABASES = [Postgres, Table, Queue]

# What a worker does with a message, and how many commits that is with the one that adds it.
WAYS = [
    ("each", "Take, done, add: 3 commits"),
    ("together", "Take and done in one transaction, then add: 2 commits"),
]


def pgbench(server, way, clients, seconds):
    """Returns the messages that went through the queue in a second, and how many statements
    or transactions had to run again."""
    # The new message is last. pgbench runs a script again from its start when a transaction
    # of it fails, and would add a message each time.
    script = f"{server.statements[way]}\n{ADD}\n"
    text = client(server, [
        "pgbench", "-n", "-M", "prepared", "-f", "/dev/stdin", "-c", str(clients),
        "-j", str(min(clients, 4)), "-T", str(seconds), "--max-tries=1000", "postgres",
    ], script)
    failed = re.search(r"number of failed transactions: (\d+)", text)
    if failed and int(failed[1]) > clients:
        raise Failed(f"{failed[1]} transactions failed")
    retried = re.search(r"total number of retries: (\d+)", text)
    rate = float(re.search(r"^tps = ([\d.]+)", text, re.M)[1])
    return rate, int(retried[1]) if retried else 0


def hold_open(server):
    """Begins a transaction that has read the queue, and returns what ends it."""
    holder = subprocess.Popen([
        "docker", "run", "--rm", "-i", "--network", "host", "-e", "PGPASSWORD=password", POSTGRES,
        "psql", "-qAt", "-h", "127.0.0.1", "-p", str(server.port), "-U", "admin", "-d", "postgres",
    ], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
    holder.stdin.write(
        "BEGIN ISOLATION LEVEL REPEATABLE READ;\nSELECT count(*) FROM jobs;\n"
    )
    holder.stdin.flush()
    holder.stdout.readline()
    return holder


def run(databases, options):
    """Returns the messages in a second and the tries again for each message, by the database,
    the way and the number of clients. And the messages that each has at the end.

    All servers run from the start to the end, and one is measured at a time: each for a few
    seconds, and then the next, in another order each round. The disk is sometimes 3 times
    slower for minutes, which would otherwise be the whole difference between two of them
    (see docs/lessons/046-a-disk-that-slows-down.md and 056-the-side-that-always-runs-second.md).
    """
    servers, holders = [], []
    rates = {}
    try:
        for database in databases:
            directory = WORK / database.name.replace(",", "").replace(" ", "-")
            directory.mkdir(parents=True)
            servers.append(database(directory))
        for server in servers:
            wait_until(server.is_ready, server.name)
            psql(server, f"{server.create}\n{FILL}")
            if options.open:
                holders.append(hold_open(server))
        for number in range(options.rounds):
            print(f"Round {number + 1} of {options.rounds}...", flush=True)
            for way, _ in WAYS:
                for clients in options.clients:
                    turn = number % len(servers)
                    for server in servers[turn:] + servers[:turn]:
                        found = rates.setdefault((server.name, way, clients), [])
                        if isinstance(found, Failed):
                            continue
                        try:
                            found.append(pgbench(server, way, clients, options.seconds))
                        except Failed as error:
                            rates[server.name, way, clients] = error
                            print(f"  {server.name}, {way}, {clients}: {error}", flush=True)
        for holder in holders:
            holder.stdin.close()
            holder.wait()
        left = {
            server.name: psql(server, "SELECT count(*) FROM jobs;").strip() for server in servers
        }
    finally:
        for server in servers:
            server.stop()
    results = {server.name: {} for server in servers}
    for (name, way, clients), found in rates.items():
        results[name][way, clients] = found if isinstance(found, Failed) else (
            statistics.median(rate for rate, _ in found),
            statistics.median(retried / (rate * options.seconds) for rate, retried in found),
            min(rate for rate, _ in found),
            max(rate for rate, _ in found),
        )
    return results, left


def report(results, left, options):
    lines = [
        f"### A queue: visaldb `{commit()}` and PostgreSQL {POSTGRES.split(':')[1]}",
        "",
        f"{cpu()}. The median of {options.rounds} x {options.seconds} s for each number, and "
        f"the slowest and fastest of them below it. The servers are measured in turns. All "
        f"wait for the disk at each commit, and have {CACHE} for pages. PostgreSQL has its "
        f"default isolation level. Each client takes the message that waits longest, deletes it "
        f"and adds one. The queue has {WAITING:,} messages all the time.",
    ]
    if options.open:
        lines += [
            "",
            "**One more client has a transaction open that has read the queue, from before the "
            "first measurement to after the last.**",
        ]
    names = list(results)
    queue, table, postgres = Queue.name, Table.name, Postgres.name
    for way, title in WAYS:
        lines += [
            "",
            f"**{title}. Messages in a second, so more is better**",
            "",
            "| Clients | " + " | ".join(names) + " | Fastest of the queue table next to that of "
            "the normal one | next to that of PostgreSQL |",
            "|--:" + "|--:" * len(names) + "|:--|:--|",
        ]
        for clients in options.clients:
            found = {name: results[name][way, clients] for name in names}
            cells = [
                "failed" if isinstance(each, Failed)
                else f"{each[0]:,.0f}<br>{each[2]:,.0f} to {each[3]:,.0f}"
                for each in found.values()
            ]
            ratio = [speed(found, queue, table), speed(found, queue, postgres)]
            lines.append(f"| {clients} | " + " | ".join(cells + ratio) + " |")
        lines += [
            "",
            "How many times a statement or a transaction ran again for each message, because "
            "another client was faster. visaldb runs a statement outside a transaction again "
            "by itself, which is not counted here:",
            "",
            "| Clients | " + " | ".join(names) + " |",
            "|--:" + "|--:" * len(names) + "|",
        ]
        for clients in options.clients:
            found = [results[name][way, clients] for name in names]
            cells = ["failed" if isinstance(each, Failed) else f"{each[1]:.2f}" for each in found]
            lines.append(f"| {clients} | " + " | ".join(cells) + " |")
    lines += ["", "Messages in the queue at the end: " + ", ".join(
        f"{name} {int(count):,}" for name, count in left.items()
    ) + "."]
    return "\n".join(lines) + "\n"


def speed(found, one, other):
    if one not in found or other not in found:
        return ""
    if isinstance(found[one], Failed) or isinstance(found[other], Failed):
        return ""
    # Of the fastest of each. The disk is sometimes several times slower for a while, for
    # whoever has its turn then, so the fastest says more about the database than the median.
    ratio = found[one][3] / found[other][3]
    # Less than 5% is not more than the noise.
    word = "Same" if 0.95 < ratio < 1.05 else "Faster" if ratio > 1 else "**Slower**"
    return f"{ratio:.2f}x {word}"


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--clients", default="1,8,32", help="how many at once, for each run")
    parser.add_argument("--seconds", type=int, default=10, help="for each measurement")
    parser.add_argument("--rounds", type=int, default=3)
    parser.add_argument("--no-build", action="store_true", help="use the server as it is built")
    parser.add_argument("--only", default="", help="the databases with this in their name")
    parser.add_argument("--open", action="store_true",
                        help="with a transaction that stays open, see above")
    options = parser.parse_args()
    options.clients = [int(each) for each in options.clients.split(",")]
    databases = [each for each in DATABASES if options.only.lower() in each.name.lower()]
    if not databases:
        parser.error("--only fits no database")

    if not options.no_build:
        subprocess.run(benchbase.BUILD, cwd=ROOT / "cli", check=True)
    shutil.rmtree(WORK, ignore_errors=True)
    try:
        results, left = run(databases, options)
    finally:
        for data in WORK.glob("*/data"):
            shutil.rmtree(data, ignore_errors=True)
    text = report(results, left, options)
    (WORK / "report.md").write_text(text)
    print("\n" + text)
    rates = [rate for database in results.values() for rate in database.values()]
    return int(any(isinstance(rate, Failed) for rate in rates))


if __name__ == "__main__":
    sys.exit(main())
