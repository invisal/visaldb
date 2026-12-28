#!/usr/bin/env python3
"""Runs the benchmarks of BenchBase on visaldb and on PostgreSQL, and writes a report.

    python3 bench/benchbase.py --benchmarks tpcc,ycsb --terminals 8 --seconds 60

It needs Docker, for BenchBase and PostgreSQL, and Rust, to build visaldb. Both databases run one
after the other on this computer and its disk, with the same transactions and page cache, and
each benchmark starts with an empty database. The report and the output of everything go to
bench/target/benchbase.
"""

import argparse
import json
import os
import re
import shutil
import socket
import subprocess
import sys
import time
import xml.etree.ElementTree as xml
from pathlib import Path

# Fixed, so that only our changes change the results.
BENCHBASE = (
    "benchbase.azurecr.io/benchbase-postgres"
    "@sha256:67dae04fc7201a1599548a2822eddc10a500da0c155a8b70b8c255f81320033a"
)
POSTGRES = "postgres:17.6"
CACHE = "256MB"
# tpcc with one warehouse for all clients: how well they get on when all want the same rows.
HOT = "tpcc-hot"

ROOT = Path(__file__).resolve().parent.parent
# Not in /tmp, which is often in memory. There a commit costs almost nothing.
WORK = ROOT / "bench/target/benchbase"
# The profile of the binaries that are distributed, as the release profile is slower: it has
# no link-time optimization (see docs/lessons/033-the-binary-nobody-measured.md).
BUILD = ["cargo", "build", "--locked", "--profile", "dist"]
SERVER = ROOT / "cli/target/dist/visaldb"


class Failed(Exception):
    """A benchmark did not run to its end."""


def free_port():
    with socket.socket() as found:
        found.bind(("127.0.0.1", 0))
        return found.getsockname()[1]


def wait_until(is_ready, what):
    end = time.monotonic() + 60
    while not is_ready():
        if time.monotonic() > end:
            raise Failed(f"{what} did not start")
        time.sleep(0.2)


class Visaldb:
    name = "visaldb"

    def __init__(self, directory):
        self.port = free_port()
        config = directory / "visaldb.json"
        config.write_text(json.dumps({
            "listen": f"127.0.0.1:{self.port}",
            "memory_cache": CACHE,
            "files": str(directory / "data"),
            "dangerous_allow_no_password": True,
            "admin": False,
        }))
        self.log = open(directory / "server.txt", "w")
        self.process = subprocess.Popen(
            [SERVER, "serve", config], stdout=self.log, stderr=subprocess.STDOUT
        )

    def is_ready(self):
        if self.process.poll() is not None:
            raise Failed("visaldb stopped")
        with socket.socket() as client:
            return client.connect_ex(("127.0.0.1", self.port)) == 0

    def stop(self):
        self.process.terminate()
        self.process.wait()
        self.log.close()


class Postgres:
    name = "PostgreSQL"
    image = POSTGRES
    # More settings of the container, as `-e` and a value each.
    environment = []

    def __init__(self, directory):
        self.port = free_port()
        self.container = f"visaldb-benchbase-{self.port}"
        self.log = directory / "server.txt"
        # The network of the host, as a forwarded port is slower. The data is in a volume, which
        # `docker rm -v` removes.
        subprocess.run([
            "docker", "run", "-d", "--name", self.container, "--network", "host",
            "-e", "POSTGRES_USER=admin", "-e", "POSTGRES_PASSWORD=password",
            "-e", "POSTGRES_DB=postgres", *self.environment, self.image,
            "-c", "listen_addresses=127.0.0.1", "-c", f"port={self.port}",
            "-c", f"shared_buffers={CACHE}",
        ], check=True, stdout=subprocess.DEVNULL)

    def is_ready(self):
        # With an address, as the server that only creates the database has none.
        ready = ["pg_isready", "-q", "-h", "127.0.0.1", "-p", str(self.port)]
        asked = subprocess.run(["docker", "exec", self.container, *ready], capture_output=True)
        return asked.returncode == 0

    def stop(self):
        with open(self.log, "w") as log:
            subprocess.run(
                ["docker", "logs", self.container], stdout=log, stderr=subprocess.STDOUT
            )
        subprocess.run(
            ["docker", "rm", "-f", "-v", self.container], check=True, stdout=subprocess.DEVNULL
        )


def benchbase_name(benchmark):
    return "tpcc" if benchmark == HOT else benchmark


def scale_of(benchmark, options):
    """How much data. For tpcc that is warehouses: one for each client, so that they seldom want
    the same rows, and the result is about speed."""
    if benchmark == HOT:
        return 1
    return options.scale * options.terminals if benchmark == "tpcc" else options.scale


def benchbase_config(benchmark, port, seconds, options):
    """The sample of BenchBase, with our address, clients and time. The mix stays as it is."""
    path = f"/benchbase/config/postgres/sample_{benchbase_name(benchmark)}_config.xml"
    sample = subprocess.run(
        ["docker", "run", "--rm", "--entrypoint", "cat", BENCHBASE, path],
        capture_output=True, text=True,
    )
    if sample.returncode != 0:
        raise Failed(f"BenchBase has no benchmark {benchmark}")
    root = xml.fromstring(sample.stdout)
    url = root.find("url")
    url.text = re.sub(r"//[^?]*", f"//127.0.0.1:{port}/postgres", url.text, count=1)
    root.find("scalefactor").text = str(scale_of(benchmark, options))
    root.find("terminals").text = str(options.terminals)
    # The default of PostgreSQL, as most people use it. visaldb is always serializable.
    root.find("isolation").text = "TRANSACTION_READ_COMMITTED"
    work = root.find("works/work")
    work.find("time").text = str(seconds)
    work.find("rate").text = "unlimited"
    return xml.tostring(root, encoding="unicode")


def benchbase(directory, name, benchmark, port, seconds, limit, steps, options):
    """Runs BenchBase, whose files go to `name` in the directory. Returns where that is."""
    results = directory / name
    results.mkdir()
    (results / "config.xml").write_text(benchbase_config(benchmark, port, seconds, options))
    container = f"visaldb-benchbase-client-{port}"
    output = results / "output.txt"
    with open(output, "w") as file:
        try:
            code = subprocess.run([
                "docker", "run", "--rm", "--name", container, "--network", "host",
                "--user", f"{os.getuid()}:{os.getgid()}", "-v", f"{results}:/files",
                BENCHBASE, "-b", benchbase_name(benchmark), "-c", "/files/config.xml",
                "-d", "/files", "-jh", "/files/counts.json", *(f"--{step}=true" for step in steps),
            ], stdout=file, stderr=subprocess.STDOUT, timeout=limit).returncode
        except subprocess.TimeoutExpired:
            subprocess.run(["docker", "rm", "-f", container], capture_output=True)
            raise Failed(f"{name} did not end after {limit} seconds") from None
    if code != 0:
        errors = re.findall(r"PSQLException: (.*)", output.read_text())
        reason = errors[0] if errors else f"see {output.relative_to(ROOT)}"
        raise Failed(f"{name} failed: {reason}")
    return results


def run(benchmark, database, options):
    """Returns what one benchmark measured on one database."""
    directory = WORK / f"{benchmark}-{database.name.lower()}"
    directory.mkdir(parents=True)
    server = database(directory)
    try:
        wait_until(server.is_ready, database.name)
        start = (directory, "load", benchmark, server.port, 1, options.load_seconds)
        benchbase(*start, ["create", "load"], options)
        # A run of its own: BenchBase has a warmup, but counts it in some of the numbers.
        for name, seconds in [("warmup", options.warmup), ("measure", options.seconds)]:
            if seconds > 0:
                part = (directory, name, benchmark, server.port, seconds, seconds + 60)
                results = benchbase(*part, ["execute"], options)
    finally:
        server.stop()
    return measured(results)


def measured(results):
    summary = json.loads(next(results.glob("*.summary.json")).read_text())
    counts = json.loads((results / "counts.json").read_text())
    count = {name: each["NUM_SAMPLES"] for name, each in counts.items()}
    seconds = summary["Elapsed Time (nanoseconds)"] / 1e9
    latency = summary["Latency Distribution"]
    orders = [
        number for name, number in counts["completed"]["HISTOGRAM"].items() if ".NewOrder/" in name
    ]
    if count["completed"] == 0:
        raise Failed("no transaction worked")
    return {
        "rate": count["completed"] / seconds,
        # The main transaction of tpcc. None for other benchmarks.
        "orders": sum(orders) / seconds if orders else None,
        "median": latency["Median Latency (microseconds)"] / 1000,
        "p95": latency["95th Percentile Latency (microseconds)"] / 1000,
        "p99": latency["99th Percentile Latency (microseconds)"] / 1000,
        # What BenchBase calls rejected: a conflict, after which it tries again.
        "conflicts": count["rejected"] / seconds,
        "errors": count["unexpected"],
    }


def cpu():
    text = Path("/proc/cpuinfo").read_text()
    found = re.search(r"^model name\s*: (.*)", text, re.M)
    return f"{os.cpu_count()} CPUs, {found[1] if found else 'unknown'}"


def commit():
    return subprocess.run(
        ["git", "describe", "--always", "--dirty"], cwd=ROOT, capture_output=True, text=True
    ).stdout.strip()


def report(all_results, options):
    lines = [
        f"### BenchBase: visaldb `{commit()}` and PostgreSQL {POSTGRES.split(':')[1]}",
        "",
        f"{cpu()}. {options.terminals} clients on the same computer, {options.seconds} seconds "
        f"after {options.warmup} to warm up, scale {options.scale} (tpcc: "
        f"{scale_of('tpcc', options)} warehouses, {HOT}: 1). PostgreSQL has its "
        f"default isolation level, read committed, and visaldb is always serializable. Both "
        f"wait for the disk at each commit, and have {CACHE} for pages.",
        "",
        "| Benchmark | Database | Transactions/s | NewOrders/s | Median ms | 95% ms | 99% ms "
        "| Conflicts/s | Errors |",
        "|---|---|--:|--:|--:|--:|--:|--:|--:|",
    ]
    for (benchmark, database), result in all_results.items():
        if isinstance(result, Failed):
            lines.append(f"| {benchmark} | {database} | failed: {result} | | | | | | |")
            continue
        rate = f"{result['rate']:,.0f}"
        other = all_results.get((benchmark, Postgres.name))
        if database == Visaldb.name and isinstance(other, dict):
            rate += f" ({result['rate'] / other['rate']:.2f}x)"
        orders = "" if result["orders"] is None else f"{result['orders']:,.0f}"
        lines.append(
            f"| {benchmark} | {database} | {rate} | {orders} | {result['median']:.2f} "
            f"| {result['p95']:.2f} | {result['p99']:.2f} "
            f"| {result['conflicts']:,.0f} | {result['errors']:,} |"
        )
    lines += [
        "",
        "`2.00x` is twice as many transactions as PostgreSQL. The times are of all "
        "transactions, with their retries after a conflict. NewOrder is the main transaction of "
        f"tpcc. In {HOT}, all clients want the same rows: compare the NewOrders there, as a "
        "database can finish many small transactions while the NewOrders fail.",
    ]
    return "\n".join(lines) + "\n"


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--benchmarks", default=f"tpcc,{HOT},ycsb,smallbank,tatp")
    parser.add_argument("--terminals", type=int, default=8, help="clients at once")
    parser.add_argument("--seconds", type=int, default=60)
    parser.add_argument("--warmup", type=int, default=10, help="seconds that do not count")
    parser.add_argument(
        "--scale", type=int, default=1, help="how much data; for tpcc, warehouses for each client"
    )
    parser.add_argument("--load-seconds", type=int, default=600, help="limit for loading")
    parser.add_argument("--no-build", action="store_true", help="use the server as it is built")
    options = parser.parse_args()

    if not options.no_build:
        subprocess.run(BUILD, cwd=ROOT / "cli", check=True)
    shutil.rmtree(WORK, ignore_errors=True)
    WORK.mkdir(parents=True)
    results = {}
    for benchmark in filter(None, map(str.strip, options.benchmarks.split(","))):
        for database in [Visaldb, Postgres]:
            print(f"{benchmark} on {database.name}...", flush=True)
            try:
                result = run(benchmark, database, options)
                print(f"  {result['rate']:,.0f} transactions/s", flush=True)
            except Failed as error:
                result = error
                print(f"  failed: {error}", flush=True)
            results[benchmark, database.name] = result
            # Each time, so that it is there if a later one hangs.
            (WORK / "report.md").write_text(report(results, options))
    print("\n" + (WORK / "report.md").read_text())
    return int(any(isinstance(result, Failed) for result in results.values()))


if __name__ == "__main__":
    sys.exit(main())
