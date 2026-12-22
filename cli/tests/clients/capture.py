"""Turns a log of PostgreSQL (log_statement=all) into fixture entries for cli/tests/clients.

Usage: capture.py LOG FIXTURE OID=name...   Appends the statements that are new to FIXTURE.
"""
import json, re, sys

log, fixture, *oids = sys.argv[1:]
names = dict(each.split('=') for each in oids)
text = open(log).read()
start = re.compile(r'^\d{4}-\d\d-\d\d [\d:.]+ UTC \[[^\]]*\] ', re.M)
pieces = start.split(text)
found = []
for piece in pieces:
    if not piece.startswith('LOG:  statement: '):
        continue
    sql = piece[len('LOG:  statement: '):].rstrip('\n')
    if sql.startswith('SET application_name'):
        continue
    for oid, name in names.items():
        sql = re.sub(r"'%s'" % oid, "'{oid:%s}'" % name, sql)
        sql = re.sub(r"\b%s\b" % oid, "{oid:%s}" % name, sql)
    found.append(sql)
entries = json.load(open(fixture))
known = {each['sql'] for each in entries}
added = 0
for sql in found:
    if sql not in known:
        known.add(sql)
        entries.append({'sql': sql, 'params': []})
        added += 1
json.dump(entries, open(fixture, 'w'), indent=1)
print(f'{added} new of {len(found)}')
