#!/usr/bin/env python3
"""Compares full-text search of visaldb with that of PostgreSQL, and writes a report.

    python3 bench/search.py --rows 100000 --runs 5

Both get the same documents with the same statements, one after the other on this computer and
its disk, 1,000 rows in a commit. Both have the same index:

    CREATE INDEX docs_body ON docs USING gin (to_tsvector('english', body))

Nine of ten documents are added before the index is made, and the rest after it, so that making
an index and adding to one are both measured. Then the same queries run on both, and their
answers are compared: a query that gives other rows than PostgreSQL does is marked.

The documents are generated: 20 to 100 words each, from about 3,500 English words. Few words are in
most documents and most words are in few, as in real text (Zipf). They are not real sentences,
so nothing here says how good the results of a search are.

It needs Docker, for PostgreSQL and psql, and Rust, to build visaldb. The report goes to
bench/target/search.
"""

import argparse
import hashlib
import random
import shutil
import subprocess
import sys
import time

import benchbase
import timeseries
from benchbase import CACHE, POSTGRES, ROOT, Failed, commit, cpu, wait_until
from timeseries import milliseconds, psql, times

WORK = ROOT / "bench/target/search"
# Rows in one INSERT, which is one commit.
BATCH = 1000
INDEX = "CREATE INDEX docs_body ON docs USING gin (to_tsvector('english', body));"
DOCUMENT = "to_tsvector('english', body)"


def vocabulary():
    """English words, in an order that is the same each time. The first are the most common."""
    lines = (ROOT / "src/search/stems.txt").read_text().splitlines()
    words = sorted({line.split()[0] for line in lines if line.split()[0].isalpha()})
    words = [word for word in words if 3 <= len(word) <= 12]
    random.Random(1).shuffle(words)
    return words[:5000]


class Documents:
    def __init__(self, options):
        self.count = options.rows
        self.words = vocabulary()
        # Zipf: the word at place n is 1/n as likely as the first.
        self.weights = [1 / (place + 1) for place in range(len(self.words))]

    def write(self, directory):
        """Writes the statements that add the first nine tenths, and those for the rest."""
        generator = random.Random(2)
        first = self.count * 9 // 10
        files = [directory / "first.sql", directory / "rest.sql"]
        outputs = [open(file, "w") for file in files]
        batch = []
        for number in range(1, self.count + 1):
            length = generator.randint(20, 100)
            words = generator.choices(self.words, self.weights, k=length)
            # Sentences of about ten words.
            for place in range(9, length, 10):
                words[place] += "."
            batch.append(f"({number}, '{' '.join(words)}')")
            if len(batch) == BATCH or number in (first, self.count):
                output = outputs[0] if number <= first else outputs[1]
                output.write(f"INSERT INTO docs VALUES {', '.join(batch)};\n")
                batch = []
        for output in outputs:
            output.close()
        return files

    def chosen(self):
        """A rare word, two that about 1 in 100 documents have, and two common ones."""
        last = len(self.words)
        return [self.words[place] for place in (last * 9 // 10, 500, 520, 20, 25)]

    def queries(self):
        """A name and a tsquery for each, in the syntax of `to_tsquery`."""
        rare, medium, other, common, usual = self.chosen()
        return [
            ("A rare word", rare),
            ("A word of about 1 in 100 documents", medium),
            ("A common word", common),
            ("A rare and a common word", f"{rare} & {common}"),
            ("Two words of 1 in 100, both", f"{medium} & {other}"),
            ("Two words of 1 in 100, either", f"{medium} | {other}"),
            ("Two common words, both", f"{common} & {usual}"),
            ("A word of 1 in 100, without a common one", f"{medium} & !{common}"),
            ("Two common words, one after the other", f"{common} <-> {usual}"),
            ("Words that start with three letters", f"{medium[:3]}:*"),
        ]

    def statements(self):
        """A name, a statement, and whether its answer must be the same in both."""
        found = []
        for name, query in self.queries():
            condition = f"{DOCUMENT} @@ to_tsquery('english', '{query}')"
            found.append((f"Count: {name.lower()}", f"SELECT count(*) FROM docs WHERE {condition}"))
        rare, medium, other, common, _ = self.chosen()
        for name, query in [
            ("a rare word", rare),
            ("a word of 1 in 100", medium),
            ("two words of 1 in 100, either", f"{medium} | {other}"),
            ("a common word", common),
        ]:
            wanted = f"to_tsquery('english', '{query}')"
            found.append((
                f"Best 10 by rank: {name}",
                f"SELECT id, ts_rank({DOCUMENT}, {wanted}) AS rank FROM docs "
                f"WHERE {DOCUMENT} @@ {wanted} ORDER BY rank DESC, id LIMIT 10",
            ))
        wanted = f"to_tsquery('english', '{rare}')"
        found.append((
            "Headlines of 10 documents with a rare word",
            f"SELECT id, ts_headline('english', body, {wanted}) FROM docs "
            f"WHERE {DOCUMENT} @@ {wanted} ORDER BY id LIMIT 10",
        ))
        found.append(("One document by its key", f"SELECT body FROM docs WHERE id = {self.count // 2}"))
        return found


class Visaldb(timeseries.Visaldb):
    def analyze(self):
        pass


class Postgres(benchbase.Postgres):
    # No more memory than the tools of this repository may use.
    environment = ["--memory", "4g"]

    def settle(self):
        # Also moves what was added after the index from its list of pending entries.
        psql(self, "VACUUM ANALYZE docs;\nCHECKPOINT;")

    def analyze(self):
        psql(self, "VACUUM ANALYZE docs;")


def seconds_for(server, text=None, file=None, limit=3600):
    started = time.monotonic()
    psql(server, text=text, file=file, limit=limit)
    return time.monotonic() - started


def run(database, files, documents, options):
    directory = WORK / database.name.lower()
    directory.mkdir(parents=True)
    server = database(directory)
    found = {}
    try:
        wait_until(server.is_ready, database.name)
        psql(server, "CREATE TABLE docs (id INT PRIMARY KEY, body TEXT);")
        first = documents.count * 9 // 10
        found["rate"] = first / seconds_for(server, file=files[0], limit=options.load_seconds)
        server.analyze()
        found["indexing"] = seconds_for(server, INDEX, limit=options.load_seconds)
        rest = documents.count - first
        found["rate with index"] = rest / seconds_for(
            server, file=files[1], limit=options.load_seconds
        )
        server.settle()
        sizes = psql(server, "SELECT pg_table_size('docs'), pg_relation_size('docs_body');")
        found["table"], found["index"] = (int(size) for size in sizes.strip().split("|"))
        count = int(psql(server, "SELECT count(*) FROM docs;"))
        if count != documents.count:
            raise Failed(f"{count} rows, not {documents.count}")
        for name, sql in documents.statements():
            try:
                answer = psql(server, sql + ";", limit=600)
                found[name] = times(server, sql, options.runs)
                found["answer of " + name] = answer
            except Failed as error:
                found[name] = error
                print(f"  {name}: {error}", flush=True)
    finally:
        server.stop()
        shutil.rmtree(directory / "data", ignore_errors=True)
    return found


STATES = ["visaldb", "PostgreSQL"]


def report(results, documents, options):
    lines = [
        f"### Full-text search: visaldb `{commit()}` and PostgreSQL {POSTGRES.split(':')[1]}",
        "",
        f"{cpu()}. {documents.count:,} generated documents of 20 to 100 words, from "
        f"{len(documents.words):,} "
        f"English words of which few are common. {BATCH:,} rows in a commit, through psql on "
        f"the same computer. Both wait for the disk at each commit, and have {CACHE} for pages. "
        f"Both have `{INDEX[:-1]}`, made when nine of ten documents were there.",
        "",
        "| | " + " | ".join(STATES) + " |",
        "|---|" + "--:|" * len(STATES),
    ]

    def line(name, show):
        cells = [show(results[state]) if state in results else "" for state in STATES]
        lines.append(f"| {name} | " + " | ".join(cells) + " |")

    number = lambda key, form: lambda found: form.format(found[key]) if key in found else ""
    line("Documents added in a second, without an index", number("rate", "{:,.0f}"))
    line("Seconds to make the index", number("indexing", "{:,.1f}"))
    line("Documents added in a second, with the index", number("rate with index", "{:,.0f}"))
    megabytes = lambda key: lambda found: f"{found[key] / 1e6:,.1f}" if key in found else ""
    line("MB of the table", megabytes("table"))
    line("MB of the index", megabytes("index"))
    lines += ["", "Milliseconds for each query, the median of "
              f"{options.runs} runs after the first one. Lower is better.", "",
              "| Query | Rows | " + " | ".join(STATES) + " | visaldb to PostgreSQL | Same answer |",
              "|---|--:|" + "--:|" * (len(STATES) + 1) + "---|"]
    for name, _ in documents.statements():
        cells = [milliseconds(results.get(state, {}).get(name)) for state in STATES]
        ours, theirs = (results.get(state, {}).get(name) for state in STATES)
        ratio = ""
        if isinstance(ours, tuple) and isinstance(theirs, tuple) and ours[1] > 0:
            ratio = f"{theirs[1] / ours[1]:.2f}x"
        answers = [results.get(state, {}).get("answer of " + name) for state in STATES]
        same = "" if None in answers else ("yes" if answers[0] == answers[1] else "**no**")
        rows = ""
        if answers[1] is not None and name.startswith("Count"):
            rows = f"{int(answers[1]):,}"
        lines.append(f"| {name} | {rows} | " + " | ".join(cells) + f" | {ratio} | {same} |")
    lines += [
        "",
        "`2.00x` is twice as fast as PostgreSQL, and `0.50x` is half as fast. The times are what "
        "psql measures, with the way to the server and back. PostgreSQL can use several CPUs "
        "for one query, and visaldb uses one. PostgreSQL was measured after `VACUUM ANALYZE`.",
        "",
        "<details><summary>The queries</summary>",
        "",
    ]
    lines += [f"- {name}: `{sql}`" for name, sql in documents.statements()]
    lines += ["", "</details>"]
    return "\n".join(lines) + "\n"


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--rows", type=int, default=100_000)
    parser.add_argument("--runs", type=int, default=5, help="runs of each query after the first")
    parser.add_argument("--load-seconds", type=int, default=3600, help="limit for adding the rows")
    parser.add_argument("--only", help="visaldb or postgresql")
    parser.add_argument("--no-build", action="store_true", help="the server is built already")
    options = parser.parse_args()
    documents = Documents(options)

    if not options.no_build:
        build = ["cargo", "build", "--locked", "--release", "-j2"]
        subprocess.run(build, cwd=ROOT / "cli", check=True)
    shutil.rmtree(WORK, ignore_errors=True)
    WORK.mkdir(parents=True)
    print("Writing the documents...", flush=True)
    files = documents.write(WORK)
    results = {}
    failed = False
    for database in [Visaldb, Postgres]:
        if options.only and options.only != database.name.lower():
            continue
        print(f"{database.name}...", flush=True)
        try:
            results[database.name] = run(database, files, documents, options)
        except Failed as error:
            failed = True
            print(f"  failed: {error}", flush=True)
        # Each time, so that it is there if the next one hangs.
        (WORK / "report.md").write_text(report(results, documents, options))
    for file in files:
        file.unlink()
    print("\n" + (WORK / "report.md").read_text())
    has_failed = lambda found: any(isinstance(each, Failed) for each in found.values())
    return int(failed or any(has_failed(found) for found in results.values()))


if __name__ == "__main__":
    sys.exit(main())
