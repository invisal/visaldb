#!/usr/bin/env python3
"""Compares a time series table of visaldb with a hypertable of TimescaleDB, and writes a report.

    python3 bench/timeseries.py --rows 2000000 --runs 5

Both get the same rows with the same statements, one after the other on this computer and its
disk: readings of 1,000 devices, one from each every 10 seconds, and 1,000 rows in a commit.
Then the same queries run on both, as a dashboard asks them.

TimescaleDB is measured twice: with its rows as they arrive, and after `compress_chunk`, which
stores them as columns. That is the state that it is compared in, as visaldb seals its rows by
itself while they arrive. How long compressing takes is in the report.

It needs Docker, for TimescaleDB and psql, and Rust, to build visaldb. The report goes to
bench/target/timeseries.
"""

import argparse
import random
import re
import shutil
import statistics
import subprocess
import sys
import time
from datetime import datetime, timedelta, timezone
from pathlib import Path

import benchbase
from benchbase import CACHE, POSTGRES, ROOT, Failed, commit, cpu, wait_until

# Fixed, so that only our changes change the results.
TIMESCALE = "timescale/timescaledb:2.32.3-pg17"
WORK = ROOT / "bench/target/timeseries"
DEVICES = 1000
# Seconds between two readings of a device.
STEP = 10
START = datetime(2026, 1, 1, tzinfo=timezone.utc)

COLUMNS = "device_id BIGINT, time TIMESTAMPTZ, temp REAL, humidity REAL, is_open BOOLEAN"


def stamp(seconds):
    return (START + timedelta(seconds=seconds)).strftime("%Y-%m-%d %H:%M:%S+00")


def queries(moments):
    """The name of each query and its text, for readings that end after so many moments."""
    end = moments * STEP
    day = f"time >= '{stamp(max(end - 86_400, 0))}' AND time < '{stamp(end)}'"
    hour = f"time >= '{stamp(max(end - 3_600, 0))}' AND time < '{stamp(end)}'"
    by_hour = "time_bucket('1 hour', time)"
    return [
        ("One device, one day: `count`, `avg`",
         f"SELECT count(*), avg(temp) FROM readings WHERE device_id = 7 AND {day}"),
        ("One device, a day by hour: `avg`",
         f"SELECT {by_hour} AS hour, avg(temp) FROM readings WHERE device_id = 7 AND {day} "
         "GROUP BY hour"),
        ("One device: its last time",
         "SELECT max(time) FROM readings WHERE device_id = 7"),
        ("All devices, one hour: `avg` for each",
         f"SELECT device_id, avg(temp) FROM readings WHERE {hour} GROUP BY device_id"),
        ("All devices, a day by hour: `avg`",
         f"SELECT {by_hour} AS hour, avg(temp) FROM readings WHERE {day} GROUP BY hour"),
        ("All devices, a day by hour: `count(*)`",
         f"SELECT {by_hour} AS hour, count(*) FROM readings WHERE {day} GROUP BY hour"),
        ("A day: `count(*)`", f"SELECT count(*) FROM readings WHERE {day}"),
        ("All rows: `count`, `avg`, `max`",
         "SELECT count(*), avg(temp), max(humidity) FROM readings"),
        ("All rows: first and last time",
         "SELECT min(time), max(time), count(*) FROM readings"),
        ("A day, a condition on a value: `count`",
         f"SELECT count(*) FROM readings WHERE {day} AND temp > 25"),
        ("The last row of each device",
         "SELECT DISTINCT ON (device_id) device_id, time, temp FROM readings "
         "ORDER BY device_id, time DESC"),
    ]


def write_rows(path, moments):
    """Writes one INSERT for each moment, with a row of each device. Values change slowly, with
    one digit after the point, as a sensor of a room gives them."""
    source = random.Random(1)
    temps = [source.randrange(150, 300) for _ in range(DEVICES)]
    humidities = [source.randrange(30, 70) for _ in range(DEVICES)]
    is_open = [False] * DEVICES
    with open(path, "w") as file:
        for moment in range(moments):
            at = stamp(moment * STEP)
            rows = []
            for device in range(DEVICES):
                change = source.randrange(20)
                if change < 3:
                    temps[device] += change - 1
                elif change == 3:
                    humidities[device] = min(99, max(1, humidities[device] + source.choice([-1, 1])))
                elif change == 4 and source.randrange(50) == 0:
                    is_open[device] = not is_open[device]
                rows.append(
                    f"({device},'{at}',{temps[device] / 10},{humidities[device]},"
                    f"{'true' if is_open[device] else 'false'})"
                )
            file.write(f"INSERT INTO readings VALUES {','.join(rows)};\n")


def psql(server, text=None, file=None, limit=3600):
    """Runs statements from a text or a file, and returns what psql printed."""
    command = [
        "docker", "run", "--rm", "-i", "--network", "host", "-e", "PGPASSWORD=password", POSTGRES,
        "psql", "-v", "ON_ERROR_STOP=1", "-qAt", "-d", "postgres",
        "-h", "127.0.0.1", "-p", str(server.port), "-U", "admin",
    ]
    source = open(file) if file else None
    try:
        done = subprocess.run(
            command, stdin=source, input=None if file else text, capture_output=True, text=True,
            timeout=limit,
        )
    except subprocess.TimeoutExpired:
        raise Failed(f"no answer after {limit} seconds") from None
    finally:
        if source:
            source.close()
    if done.returncode != 0:
        raise Failed(done.stderr.strip()[-300:])
    return done.stdout


def times(server, sql, runs):
    """Returns the milliseconds of the first run of a query, and the median of those after it."""
    text = "\\o /dev/null\n\\timing on\n" + f"{sql};\n" * (runs + 1)
    found = [float(time) for time in re.findall(r"^Time: ([\d.]+) ms", psql(server, text), re.M)]
    if len(found) != runs + 1:
        raise Failed(f"{len(found)} times for {runs + 1} runs")
    return found[0], statistics.median(found[1:])


def is_log(path):
    """Whether a file of visaldb is of its log, by the directory that it is in."""
    return any(part in ("log", ".log") for part in path.parts[:-1])


def size_of(directory, is_wanted=lambda path: True):
    files = (path for path in directory.rglob("*") if path.is_file() and is_wanted(path))
    return sum(path.stat().st_size for path in files)


class Visaldb(benchbase.Visaldb):
    def create(self):
        psql(self, f"CREATE TIMESERIES TABLE readings ({COLUMNS}, SERIES (device_id, time));")

    def settle(self):
        """Waits until what is in the log is in segments too, which the server does by itself."""
        data = Path(self.process.args[2]).parent / "data"
        sizes = []
        end = time.monotonic() + 120
        while time.monotonic() < end:
            time.sleep(3)
            sizes.append(size_of(data))
            if len(sizes) >= 3 and len(set(sizes[-3:])) == 1:
                return
        raise Failed("the files of visaldb still change")

    def size(self):
        """The bytes of the rows, without the log, as for TimescaleDB."""
        data = Path(self.process.args[2]).parent / "data"
        return size_of(data, lambda path: not is_log(path.relative_to(data)))

    def log_bytes(self):
        """The bytes of the log of changes, which is kept to restore to any commit."""
        data = Path(self.process.args[2]).parent / "data"
        return size_of(data, lambda path: is_log(path.relative_to(data)))


class Timescale(benchbase.Postgres):
    name = "TimescaleDB"
    image = TIMESCALE
    # Its own settings would give it a part of all memory. Both get the same cache.
    environment = ["-e", "NO_TS_TUNE=true", "-e", "TIMESCALEDB_TELEMETRY=off"]

    def create(self):
        psql(self, f"""
            CREATE EXTENSION IF NOT EXISTS timescaledb;
            CREATE TABLE readings ({COLUMNS});
            SELECT create_hypertable('readings', by_range('time', INTERVAL '1 day'));
            ALTER TABLE readings SET (
                timescaledb.compress, timescaledb.compress_segmentby = 'device_id',
                timescaledb.compress_orderby = 'time'
            );
        """)
        self.start = self.position()

    def position(self):
        return int(psql(self, "SELECT pg_wal_lsn_diff(pg_current_wal_lsn(), '0/0');"))

    def log_bytes(self):
        """The bytes of log that it wrote since the table was created. It keeps them only
        until the next checkpoint, or for as long as an archive is set up to."""
        return self.position() - self.start

    def settle(self):
        psql(self, "VACUUM ANALYZE readings;\nCHECKPOINT;")

    def size(self):
        return int(psql(self, "SELECT hypertable_size('readings');"))

    def compress(self):
        psql(self, "SELECT compress_chunk(chunk) FROM show_chunks('readings') AS chunk;")


def measure(server, moments, runs):
    """Returns the bytes of the table, and the two times of each query."""
    server.settle()
    found = {"size": server.size(), "log": server.log_bytes()}
    for name, sql in queries(moments):
        try:
            found[name] = times(server, sql, runs)
        except Failed as error:
            found[name] = error
            print(f"  {name}: {error}", flush=True)
    return found


def run(database, rows_file, moments, options):
    """Returns what was measured, by the name of each state of the database."""
    directory = WORK / database.name.lower()
    directory.mkdir(parents=True)
    server = database(directory)
    results = {}
    try:
        wait_until(server.is_ready, database.name)
        server.create()
        started = time.monotonic()
        psql(server, file=rows_file, limit=options.load_seconds)
        loading = time.monotonic() - started
        results[database.name] = measure(server, moments, options.runs)
        results[database.name]["rate"] = moments * DEVICES / loading
        count = int(psql(server, "SELECT count(*) FROM readings;"))
        if count != moments * DEVICES:
            raise Failed(f"{count} rows, not {moments * DEVICES}")
        if database is Timescale:
            started = time.monotonic()
            server.compress()
            compressing = time.monotonic() - started
            results[COMPRESSED] = measure(server, moments, options.runs)
            results[COMPRESSED]["compressing"] = compressing
    finally:
        server.stop()
        shutil.rmtree(directory / "data", ignore_errors=True)
    return results


COMPRESSED = "TimescaleDB, compressed"
STATES = ["visaldb", "TimescaleDB", COMPRESSED]


def milliseconds(found):
    if found is None:
        return ""
    if isinstance(found, Failed):
        return "failed"
    return f"{found[1]:,.1f}" if found[1] < 100 else f"{found[1]:,.0f}"


def report(results, moments, options):
    rows = moments * DEVICES
    version = TIMESCALE.split(":")[1]
    lines = [
        f"### Time series: visaldb `{commit()}` and TimescaleDB {version}",
        "",
        f"{cpu()}. {rows:,} rows of {DEVICES:,} devices, one from each every {STEP} seconds, "
        f"{DEVICES:,} rows in a commit, through psql on the same computer. Both wait for the "
        f"disk at each commit, and have {CACHE} for pages. TimescaleDB has a hypertable with "
        "chunks of a day, and is measured again after `compress_chunk` by device and time.",
        "",
        "| | " + " | ".join(STATES) + " |",
        "|---|" + "--:|" * len(STATES),
    ]

    def line(name, show):
        cells = [show(results[state]) if state in results else "" for state in STATES]
        lines.append(f"| {name} | " + " | ".join(cells) + " |")

    line("Rows added in a second", lambda found: f"{found['rate']:,.0f}" if "rate" in found else "")
    line(
        "Seconds to compress",
        lambda found: f"{found['compressing']:,.1f}" if "compressing" in found else "",
    )
    line("Bytes for each row, without the log", lambda found: f"{found['size'] / rows:,.2f}")
    line("MB in all, without the log", lambda found: f"{found['size'] / 1e6:,.1f}")
    line("Bytes of log written for each row", lambda found: f"{found['log'] / rows:,.1f}")
    lines += ["", "Milliseconds for each query, the median of "
              f"{options.runs} runs after the first one. Lower is better.", "",
              "| Query | " + " | ".join(STATES) + " | visaldb to compressed |",
              "|---|" + "--:|" * (len(STATES) + 1)]
    for name, _ in queries(moments):
        cells = [milliseconds(results.get(state, {}).get(name)) for state in STATES]
        ours, theirs = (results.get(state, {}).get(name) for state in ["visaldb", COMPRESSED])
        ratio = ""
        if isinstance(ours, tuple) and isinstance(theirs, tuple) and ours[1] > 0:
            ratio = f"{theirs[1] / ours[1]:.2f}x"
        lines.append(f"| {name} | " + " | ".join(cells) + f" | {ratio} |")
    lines += [
        "",
        "`2.00x` is twice as fast as TimescaleDB with compressed chunks. The times are what "
        "psql measures, with the way to the server and back. PostgreSQL can use several CPUs "
        "for one query, and visaldb uses one. The rows are made up, and compress better than "
        "real ones. visaldb keeps its log to restore to any commit, and PostgreSQL keeps its "
        "own only until the next checkpoint, unless an archive is set up.",
        "",
        "<details><summary>The queries</summary>",
        "",
    ]
    lines += [f"- {name}: `{sql}`" for name, sql in queries(moments)]
    lines += ["", "</details>"]
    return "\n".join(lines) + "\n"


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--rows", type=int, default=2_000_000)
    parser.add_argument("--runs", type=int, default=5, help="runs of each query after the first")
    parser.add_argument("--load-seconds", type=int, default=3600, help="limit for adding the rows")
    parser.add_argument("--only", help="visaldb or timescaledb")
    options = parser.parse_args()
    moments = max(options.rows // DEVICES, 1)

    subprocess.run(["cargo", "build", "--locked", "--release"], cwd=ROOT / "cli", check=True)
    shutil.rmtree(WORK, ignore_errors=True)
    WORK.mkdir(parents=True)
    rows_file = WORK / "rows.sql"
    print(f"Writing {moments * DEVICES:,} rows...", flush=True)
    write_rows(rows_file, moments)
    results = {}
    failed = False
    for database in [Visaldb, Timescale]:
        if options.only and options.only != database.name.lower():
            continue
        print(f"{database.name}...", flush=True)
        try:
            results.update(run(database, rows_file, moments, options))
        except Failed as error:
            failed = True
            print(f"  failed: {error}", flush=True)
        # Each time, so that it is there if the next one hangs.
        (WORK / "report.md").write_text(report(results, moments, options))
    rows_file.unlink()
    print("\n" + (WORK / "report.md").read_text())
    has_failed = lambda found: any(isinstance(each, Failed) for each in found.values())
    return int(failed or any(has_failed(found) for found in results.values()))


if __name__ == "__main__":
    sys.exit(main())
