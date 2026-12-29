#!/usr/bin/env python3
"""Breaks the code on purpose, and shows which tests notice.

    mistakes/run.py                 all of them, and writes docs/mistakes.md
    mistakes/run.py <name> ...      only these, and writes nothing
    mistakes/run.py --sql [<name> ...]   those of sql.toml, against all tests; writes nothing

The mistakes are in list.toml, for the store, and in sql.toml, for SQL, rows and types. This never changes the code itself: it copies it to
target/mistakes, and puts all mistakes in there, each behind a switch. So it builds only once.
Fails if a mistake is not noticed, unless the list says why that is so.
"""

import os
import re
import shutil
import subprocess
import sys
import tomllib
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent
COPY = ROOT / "target" / "mistakes"
TESTS = ["store::", "sql::sim::", "database::", "btree::gc::"]
AT_ONCE = 3
# Without a mistake, the tests take about a minute alone. Some mistakes let one wait forever.
TIMEOUT = 400
LIST = "list.toml"
# The other list. Its mistakes can be anywhere, so all tests run, but for the one that reads
# docs, which are not in the copy.
IS_SQL = sys.argv[1:2] == ["--sql"]
if IS_SQL:
    LIST = "sql.toml"
    COPY = ROOT / "target" / "mistakes-sql"
    TESTS = ["--skip", "the_examples_of_the_time_series_guides_run"]

SWITCH = '''
/// Whether a mistake is switched on. See mistakes/run.py.
pub(crate) fn oops(name: &str) -> bool {
    static NAME: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    NAME.get_or_init(|| std::env::var("MISTAKE").ok()).as_deref() == Some(name)
}
'''


def put_in(mistakes):
    """Writes the copy, with all mistakes in it."""
    COPY.mkdir(parents=True, exist_ok=True)
    shutil.rmtree(COPY / "src", ignore_errors=True)
    shutil.copytree(ROOT / "src", COPY / "src")
    for name in ["Cargo.toml", "Cargo.lock"]:
        shutil.copy(ROOT / name, COPY / name)
    files = {}
    for mistake in mistakes:
        files.setdefault(mistake["file"], []).append(mistake)
    problems = []
    for file, inside in files.items():
        text = (ROOT / file).read_text()
        places = []
        for mistake in inside:
            old = mistake["old"].strip("\n")
            if text.count(old) != 1:
                problems.append(f"{mistake['name']}: found {text.count(old)} times in {file}")
                continue
            new = mistake["new"].strip("\n")
            new = new.replace("OOPS", f'crate::oops("{mistake["name"]}")')
            start = text.index(old)
            places.append((start, start + len(old), new, mistake["name"]))
        places.sort()
        for one, two in zip(places, places[1:]):
            if one[1] > two[0]:
                problems.append(f"{one[3]} and {two[3]} change the same text")
        for start, end, new, _ in reversed(places):
            text = text[:start] + new + text[end:]
        (COPY / file).write_text(text)
    if problems:
        sys.exit(f"The code has changed, so {LIST} must too:\n  " + "\n  ".join(problems))
    with open(COPY / "src" / "lib.rs", "a") as lib:
        lib.write(SWITCH)


def build():
    environment = os.environ | {"CARGO_PROFILE_TEST_DEBUG": "0", "CARGO_PROFILE_TEST_LTO": "off"}
    environment["CARGO_TARGET_DIR"] = str(COPY / "target")
    command = ["cargo", "test", "--locked", "--lib", "--no-run", "-j2"]
    result = subprocess.run(command, cwd=COPY, env=environment, capture_output=True, text=True)
    if result.returncode != 0:
        sys.exit(result.stderr)
    return COPY / re.findall(r"Executable .*\((.*)\)", result.stderr)[-1]


def noticed_by(binary, name):
    """The tests that fail with this mistake."""
    environment = {key: value for key, value in os.environ.items() if key != "MISTAKE"}
    if name:
        environment["MISTAKE"] = name
    log = COPY / "output" / f"{name or 'none'}.txt"
    log.parent.mkdir(exist_ok=True)
    with open(log, "w") as output:
        process = [str(binary), *TESTS]
        try:
            code = subprocess.run(
                process, env=environment, cwd=COPY, stdout=output, stderr=output, timeout=TIMEOUT
            ).returncode
        except subprocess.TimeoutExpired:
            code = None
    text = log.read_text(errors="replace")
    if not re.search(r"^running [1-9]\d* tests", text, re.M):
        sys.exit(f"no tests ran, see {log}")
    failed = sorted(set(re.findall(r"^test (\S+)(?: - .*)? \.\.\. FAILED$", text, re.M)))
    if code is None:
        failed.append("(some test never ends)")
    elif code != 0 and not failed:
        failed.append("(the tests crash)")
    return failed


def show(tests):
    names = [test.split("::")[-1] for test in tests]
    shown = ", ".join(f"`{name}`" if name[0] != "(" else name for name in names[:4])
    return shown + (f", and {len(names) - 4} more" if len(names) > 4 else "")


def write_page(mistakes, results):
    lines = [
        "# Mistakes",
        "",
        "Tests that pass prove little if they cannot fail. So we break the code on purpose, one",
        "mistake at a time, and see which tests notice.",
        "",
        "`mistakes/run.py` makes this page from [the list](../mistakes/list.toml). Do not change it",
        "by hand. It takes a while, and does not run by itself.",
        "",
    ]
    missed = [mistake for mistake in mistakes if not results[mistake["name"]]]
    lines += [f"{len(mistakes) - len(missed)} of {len(mistakes)} are noticed.", ""]
    for part in dict.fromkeys(mistake["part"] for mistake in mistakes):
        lines += [f"## {part}", "", "| Mistake | Noticed by |", "|---|---|"]
        for mistake in mistakes:
            if mistake["part"] == part:
                found = results[mistake["name"]]
                by = show(found) if found else "**Nothing.** " + mistake.get("unnoticed", "")
                lines.append(f"| {mistake['what']} | {by.strip()} |")
        lines.append("")
    (ROOT / "docs" / "mistakes.md").write_text("\n".join(lines).rstrip() + "\n")


def main():
    mistakes = tomllib.loads((HERE / LIST).read_text())["mistake"]
    names = [mistake["name"] for mistake in mistakes]
    if len(set(names)) != len(names):
        sys.exit("two mistakes have the same name")
    chosen = sys.argv[1 + IS_SQL :] or names
    if unknown := set(chosen) - set(names):
        sys.exit(f"no such mistake: {', '.join(unknown)}")
    put_in(mistakes)
    binary = build()
    if broken := noticed_by(binary, None):
        sys.exit(f"these fail without a mistake: {', '.join(broken)}")
    results = {}

    def run(name):
        results[name] = noticed_by(binary, name)
        print(f"{name}: {show(results[name]) or 'NOTHING'}", flush=True)

    with ThreadPoolExecutor(AT_ONCE) as pool:
        list(pool.map(run, chosen))
    if chosen == names and not IS_SQL:
        write_page(mistakes, results)
    by_name = {mistake["name"]: mistake for mistake in mistakes}
    bad = [name for name in chosen if not results[name] and "unnoticed" not in by_name[name]]
    if bad:
        sys.exit(f"nothing notices: {', '.join(bad)}")


main()
