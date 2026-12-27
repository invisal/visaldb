#!/usr/bin/env python3
"""Compares a time series table of visaldb with a hypertable of TimescaleDB, and writes a report.

    python3 bench/timeseries.py --dataset generated --rows 2000000 --runs 5
    python3 bench/timeseries.py --dataset sensors
    python3 bench/timeseries.py --dataset taxi

Both get the same rows with the same statements, one after the other on this computer and its
disk, 1,000 rows in a commit, in the order of their times. Then the same queries run on both, as
a dashboard asks them.

The rows are one of:

    generated  Readings of 1,000 devices, one from each every 10 seconds. As many as --rows says.
    sensors    2.2 million real readings of 54 sensors in a lab, over five weeks in 2004: the
               Intel Berkeley Research Lab data. Values with noise, gaps and broken sensors.
    taxi       2.9 million real taxi trips of New York in January 2024, by the zone where they
               began. Events at any time, and prices.

The real ones are downloaded once, to bench/target/datasets, and their hash is checked. They are
not in the repository. taxi is a Parquet file, and to read it, pyarrow is installed into
bench/target/venv.

TimescaleDB is measured twice: with its rows as they arrive, and after `compress_chunk`, which
stores them as columns. That is the state that it is compared in, as visaldb seals its rows by
itself while they arrive. How long compressing takes is in the report.

It needs Docker, for TimescaleDB and psql, and Rust, to build visaldb. The report goes to
bench/target/timeseries.
"""

import argparse
import gzip
import hashlib
import os
import random
import re
import shutil
import statistics
import subprocess
import sys
import time
import urllib.request
import venv
from datetime import datetime, timedelta, timezone
from pathlib import Path

import benchbase
from benchbase import CACHE, POSTGRES, ROOT, Failed, commit, cpu, wait_until

# Fixed, so that only our changes change the results.
TIMESCALE = "timescale/timescaledb:2.32.3-pg17"
WORK = ROOT / "bench/target/timeseries"
# Kept between runs, other than the rest of what is written here.
DATASETS = ROOT / "bench/target/datasets"
VENV = ROOT / "bench/target/venv"
# Rows in one INSERT, which is one commit.
BATCH = 1000


def stamp(time):
    return time.strftime("%Y-%m-%d %H:%M:%S") + "+00"


class Dataset:
    """Some rows, and what to ask of them. A row is a tuple with a value for each column, and
    None for NULL. The first column says what a row belongs to, and the second is its time."""

    # The names of the first column and of the value that the queries use.
    series = "device_id"
    value = "temp"
    one = "device"
    # The queries ask for the last `short` and the last `long` of the rows, by the hour.
    short, long = timedelta(hours=1), timedelta(days=1)
    short_name, long_name = "one hour", "one day"

    def __init__(self, options):
        self.options = options

    def columns(self):
        """As they are written in CREATE TABLE."""
        raise NotImplementedError

    def rows(self):
        """All rows, in the order of their times."""
        raise NotImplementedError

    def write(self, path):
        """Writes one INSERT for every `BATCH` rows. Returns how many rows there are, the series
        of one of the last rows, and the time after the last row."""
        count, batch, last = 0, [], None
        with open(path, "w") as file:
            def flush():
                if batch:
                    file.write(f"INSERT INTO readings VALUES {','.join(batch)};\n")
                    batch.clear()

            for row in self.rows():
                batch.append("(" + ",".join(map(literal, row)) + ")")
                count += 1
                last = row
                if len(batch) == BATCH:
                    flush()
            flush()
        self.count = count
        self.example = last[0]
        self.end = last[1].replace(microsecond=0) + timedelta(seconds=1)
        return count

    def describe(self):
        raise NotImplementedError

    def queries(self):
        """The name of each query and its text."""
        series, value, one = self.series, self.value, self.one
        long = f"time >= '{stamp(self.end - self.long)}' AND time < '{stamp(self.end)}'"
        short = f"time >= '{stamp(self.end - self.short)}' AND time < '{stamp(self.end)}'"
        by_hour = "time_bucket('1 hour', time)"
        is_one = f"{series} = {literal(self.example)}"
        return [
            (f"One {one}, {self.long_name}: `count`, `avg`",
             f"SELECT count(*), avg({value}) FROM readings WHERE {is_one} AND {long}"),
            (f"One {one}, {self.long_name} by hour: `avg`",
             f"SELECT {by_hour} AS hour, avg({value}) FROM readings WHERE {is_one} AND {long} "
             "GROUP BY hour"),
            (f"One {one}: its last time",
             f"SELECT max(time) FROM readings WHERE {is_one}"),
            (f"All {one}s, {self.short_name}: `avg` for each",
             f"SELECT {series}, avg({value}) FROM readings WHERE {short} GROUP BY {series}"),
            (f"All {one}s, {self.long_name} by hour: `avg`",
             f"SELECT {by_hour} AS hour, avg({value}) FROM readings WHERE {long} GROUP BY hour"),
            (f"All {one}s, {self.long_name} by hour: `count(*)`",
             f"SELECT {by_hour} AS hour, count(*) FROM readings WHERE {long} GROUP BY hour"),
            (f"{self.long_name.capitalize()}: `count(*)`",
             f"SELECT count(*) FROM readings WHERE {long}"),
            ("All rows: `count`, `avg`, `max`",
             f"SELECT count(*), avg({value}), max({value}) FROM readings"),
            ("All rows: first and last time",
             "SELECT min(time), max(time), count(*) FROM readings"),
            (f"{self.long_name.capitalize()}, a condition on a value: `count`",
             f"SELECT count(*) FROM readings WHERE {long} AND {value} > {self.limit}"),
            (f"The last row of each {one}",
             f"SELECT DISTINCT ON ({series}) {series}, time, {value} FROM readings "
             f"ORDER BY {series}, time DESC"),
        ]


def literal(value):
    """A value as it is written in SQL."""
    if value is None:
        return "NULL"
    if isinstance(value, bool):
        return "true" if value else "false"
    if isinstance(value, datetime):
        return f"'{value.strftime('%Y-%m-%d %H:%M:%S.%f')}+00'"
    return repr(value)


class Generated(Dataset):
    name = "generated"
    devices = 1000
    # Seconds between two readings of a device.
    step = 10
    limit = 25

    def columns(self):
        return "device_id BIGINT, time TIMESTAMPTZ, temp REAL, humidity REAL, is_open BOOLEAN"

    def describe(self):
        return (
            f"{self.count:,} made up readings of {self.devices:,} devices, one from each every "
            f"{self.step} seconds. They compress better than real ones"
        )

    def rows(self):
        """Values that change slowly, with one digit after the point, as a sensor of a room
        gives them."""
        source = random.Random(1)
        devices = range(self.devices)
        temps = [source.randrange(150, 300) for _ in devices]
        humidities = [source.randrange(30, 70) for _ in devices]
        is_open = [False] * self.devices
        start = datetime(2026, 1, 1)
        for moment in range(max(self.options.rows // self.devices, 1)):
            at = start + timedelta(seconds=moment * self.step)
            for device in devices:
                change = source.randrange(20)
                if change < 3:
                    temps[device] += change - 1
                elif change == 3:
                    step = source.choice([-1, 1])
                    humidities[device] = min(99, max(1, humidities[device] + step))
                elif change == 4 and source.randrange(50) == 0:
                    is_open[device] = not is_open[device]
                yield (
                    device, at, temps[device] / 10, float(humidities[device]), is_open[device]
                )


def download(name, url, sha256):
    """Returns the file of a dataset, which is downloaded if it is not there yet."""
    path = DATASETS / name
    if not path.exists():
        print(f"Downloading {url}...", flush=True)
        DATASETS.mkdir(parents=True, exist_ok=True)
        part = path.with_suffix(".part")
        with urllib.request.urlopen(url, timeout=60) as source, open(part, "wb") as file:
            shutil.copyfileobj(source, file)
        part.rename(path)
    found = hashlib.sha256(path.read_bytes()).hexdigest()
    if found != sha256:
        raise Failed(f"{path} is not the file that was tried here. Delete it to download again")
    return path


class Sensors(Dataset):
    """http://db.csail.mit.edu/labdata/labdata.html: date, time, epoch, sensor, temperature,
    humidity, light and voltage in each line, not in the order of the time."""

    name = "sensors"
    url = "http://db.csail.mit.edu/labdata/data.txt.gz"
    sha256 = "d99288c8f406ca6604d359ceaa0d8adfffa79e7095061a1e27dc4399f48c7225"
    one = "sensor"
    short, long = timedelta(days=1), timedelta(days=7)
    short_name, long_name = "one day", "a week"
    limit = 25

    def columns(self):
        return (
            "device_id BIGINT, time TIMESTAMPTZ, temp DOUBLE PRECISION, "
            "humidity DOUBLE PRECISION, light DOUBLE PRECISION, voltage DOUBLE PRECISION"
        )

    def describe(self):
        return (
            f"{self.count:,} real readings of 54 sensors in the Intel Berkeley Research Lab, "
            "five weeks of 2004, about one from each every 31 seconds, with gaps and broken "
            "sensors"
        )

    def rows(self):
        found = []
        with gzip.open(download("sensors.txt.gz", self.url, self.sha256), "rt") as file:
            for line in file:
                parts = line.split()
                # Some lines are cut off, and some sensors do not exist.
                if len(parts) != 8 or not 1 <= int(parts[3]) <= 54:
                    continue
                at = parts[1] if "." in parts[1] else parts[1] + ".0"
                at = datetime.strptime(f"{parts[0]} {at}", "%Y-%m-%d %H:%M:%S.%f")
                found.append((int(parts[3]), at, *map(float, parts[4:])))
        found.sort(key=lambda row: row[1])
        return found


class Taxi(Dataset):
    """https://www.nyc.gov/site/tlc/about/tlc-trip-record-data.page: the yellow taxis."""

    name = "taxi"
    url = "https://d37ci6vzurychx.cloudfront.net/trip-data/yellow_tripdata_2024-01.parquet"
    sha256 = "c4d59da7bbc8abaeeeb1727947ee93d9891a71acb42854bd80db1571b2030510"
    series = "zone"
    value = "fare"
    one = "zone"
    short, long = timedelta(days=1), timedelta(days=7)
    short_name, long_name = "one day", "a week"
    limit = 50
    month = (datetime(2024, 1, 1), datetime(2024, 2, 1))

    def columns(self):
        return (
            "zone BIGINT, time TIMESTAMPTZ, to_zone INTEGER, passengers INTEGER, "
            "distance DOUBLE PRECISION, fare DOUBLE PRECISION, tip DOUBLE PRECISION, "
            "total DOUBLE PRECISION, payment INTEGER"
        )

    def describe(self):
        return (
            f"{self.count:,} real trips of the yellow taxis of New York in January 2024, by the "
            "zone where they began: where to, passengers, distance, fare, tip, total and how "
            "it was paid"
        )

    def rows(self):
        import pyarrow.parquet

        names = [
            "PULocationID", "tpep_pickup_datetime", "DOLocationID", "passenger_count",
            "trip_distance", "fare_amount", "tip_amount", "total_amount", "payment_type",
        ]
        table = pyarrow.parquet.read_table(
            download("taxi-2024-01.parquet", self.url, self.sha256), columns=names
        )
        columns = [table.column(name).to_pylist() for name in names]
        first, end = self.month
        whole = lambda value: None if value is None else int(value)
        found = [
            (zone, at, to_zone, whole(passengers), distance, fare, tip, total, payment)
            for zone, at, to_zone, passengers, distance, fare, tip, total, payment in zip(*columns)
            # A few trips have a clock that was wrong by years.
            if first <= at < end
        ]
        found.sort(key=lambda row: row[1])
        return found


ALL = {dataset.name: dataset for dataset in [Generated, Sensors, Taxi]}


def with_pyarrow():
    """Runs this again with a Python that has pyarrow, if this one has not."""
    try:
        import pyarrow.parquet  # noqa: F401
        return
    except ImportError:
        pass
    python = VENV / "bin/python"
    if Path(sys.executable).resolve() == python.resolve() or os.environ.get("VISALDB_VENV"):
        raise Failed("pyarrow could not be installed")
    if not python.exists():
        print(f"Installing pyarrow into {VENV.relative_to(ROOT)}...", flush=True)
        venv.create(VENV, with_pip=True)
        subprocess.run([python, "-m", "pip", "install", "--quiet", "pyarrow"], check=True)
    os.execve(python, [str(python), *sys.argv], {**os.environ, "VISALDB_VENV": "1"})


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
    def create(self, dataset):
        psql(self, (
            f"CREATE TIMESERIES TABLE readings ({dataset.columns()}, "
            f"SERIES ({dataset.series}, time));"
        ))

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

    def create(self, dataset):
        psql(self, f"""
            CREATE EXTENSION IF NOT EXISTS timescaledb;
            CREATE TABLE readings ({dataset.columns()});
            SELECT create_hypertable('readings', by_range('time', INTERVAL '1 day'));
            ALTER TABLE readings SET (
                timescaledb.compress, timescaledb.compress_segmentby = '{dataset.series}',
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


def measure(server, dataset, runs):
    """Returns the bytes of the table, and the two times of each query."""
    server.settle()
    found = {"size": server.size(), "log": server.log_bytes()}
    for name, sql in dataset.queries():
        try:
            found[name] = times(server, sql, runs)
        except Failed as error:
            found[name] = error
            print(f"  {name}: {error}", flush=True)
    return found


def run(database, rows_file, dataset, options):
    """Returns what was measured, by the name of each state of the database."""
    directory = WORK / dataset.name / database.name.lower()
    directory.mkdir(parents=True)
    server = database(directory)
    results = {}
    try:
        wait_until(server.is_ready, database.name)
        server.create(dataset)
        started = time.monotonic()
        psql(server, file=rows_file, limit=options.load_seconds)
        loading = time.monotonic() - started
        results[database.name] = measure(server, dataset, options.runs)
        results[database.name]["rate"] = dataset.count / loading
        count = int(psql(server, "SELECT count(*) FROM readings;"))
        if count != dataset.count:
            raise Failed(f"{count} rows, not {dataset.count}")
        if database is Timescale:
            started = time.monotonic()
            server.compress()
            compressing = time.monotonic() - started
            results[COMPRESSED] = measure(server, dataset, options.runs)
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


def report(results, dataset, options):
    rows = dataset.count
    version = TIMESCALE.split(":")[1]
    lines = [
        f"### Time series, {dataset.name}: visaldb `{commit()}` and TimescaleDB {version}",
        "",
        f"{cpu()}. {dataset.describe()}. {BATCH:,} rows in a commit, in the order of their "
        "times, through psql on the same computer. Both wait for the "
        f"disk at each commit, and have {CACHE} for pages. TimescaleDB has a hypertable with "
        f"chunks of a day, and is measured again after `compress_chunk` by {dataset.one} and "
        "time.",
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
    for name, _ in dataset.queries():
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
        "for one query, and visaldb uses one. visaldb keeps its log to restore to any commit, and PostgreSQL keeps its "
        "own only until the next checkpoint, unless an archive is set up.",
        "",
        "<details><summary>The queries</summary>",
        "",
    ]
    lines += [f"- {name}: `{sql}`" for name, sql in dataset.queries()]
    lines += ["", "</details>"]
    return "\n".join(lines) + "\n"


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--dataset", default="generated", choices=list(ALL))
    parser.add_argument("--rows", type=int, default=2_000_000, help="of the generated ones")
    parser.add_argument("--runs", type=int, default=5, help="runs of each query after the first")
    parser.add_argument("--load-seconds", type=int, default=3600, help="limit for adding the rows")
    parser.add_argument("--only", help="visaldb or timescaledb")
    parser.add_argument("--no-build", action="store_true", help="use the server as it is built")
    options = parser.parse_args()
    if options.dataset == Taxi.name:
        with_pyarrow()
    dataset = ALL[options.dataset](options)

    if not options.no_build:
        subprocess.run(["cargo", "build", "--locked", "--release"], cwd=ROOT / "cli", check=True)
    work = WORK / dataset.name
    shutil.rmtree(work, ignore_errors=True)
    work.mkdir(parents=True)
    rows_file = work / "rows.sql"
    print(f"Writing the rows of {dataset.name}...", flush=True)
    print(f"  {dataset.write(rows_file):,} rows", flush=True)
    results = {}
    failed = False
    for database in [Visaldb, Timescale]:
        if options.only and options.only != database.name.lower():
            continue
        print(f"{database.name}...", flush=True)
        try:
            results.update(run(database, rows_file, dataset, options))
        except Failed as error:
            failed = True
            print(f"  failed: {error}", flush=True)
        # Each time, so that it is there if the next one hangs.
        (work / "report.md").write_text(report(results, dataset, options))
    rows_file.unlink()
    print("\n" + (work / "report.md").read_text())
    has_failed = lambda found: any(isinstance(each, Failed) for each in found.values())
    return int(failed or any(has_failed(found) for found in results.values()))


if __name__ == "__main__":
    sys.exit(main())
