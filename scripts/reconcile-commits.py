#!/usr/bin/env python3
"""List the `commit_failed` events of the router log, for charging them by hand.

A commit billing never took (after the router's background retries) is logged once as
`commit_failed` and its hold is released: the user got the answer and was not charged.
This reads router JSON logs (a file or stdin, e.g. the output of `aws logs filter-log-events
--filter-pattern commit_failed` saved as lines, or the plain log stream) and prints:

  default   one TSV row per request: request_id, owner, actor, provider, model, tokens, outcome
  --sql     a query for billing's database that keeps only the requests that still have no
            row in usage_records (a commit that went through later is not charged twice)

Needs only the standard library. Lines that are not JSON, or are not commit_failed, are skipped.
"""
import argparse
import json
import sys

FIELDS = [
    "request_id",
    "owner",
    "actor",
    "provider",
    "model",
    "input_tokens",
    "output_tokens",
    "cache_read_tokens",
    "cache_write_tokens",
    "reasoning_tokens",
    "outcome",
    "usage_estimated",
]


def events(lines):
    seen = set()
    for line in lines:
        line = line.strip()
        if not line.startswith("{"):
            continue
        try:
            record = json.loads(line)
        except json.JSONDecodeError:
            continue
        fields = record.get("fields", record)
        if fields.get("event") != "commit_failed":
            continue
        request_id = fields.get("request_id")
        if not request_id or request_id in seen:
            continue
        seen.add(request_id)
        yield fields


def sql_literal(value):
    return "'" + str(value).replace("'", "''") + "'"


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("log", nargs="?", help="log file (default: stdin)")
    parser.add_argument("--sql", action="store_true", help="print the usage_records check")
    args = parser.parse_args()
    source = open(args.log, encoding="utf-8") if args.log else sys.stdin
    with source:
        found = list(events(source))

    if args.sql:
        if not found:
            print("-- no commit_failed events")
            return
        values = ",\n    ".join(f"({sql_literal(e['request_id'])})" for e in found)
        print(
            "SELECT v.request_id\n"
            "FROM (VALUES\n    " + values + "\n) AS v (request_id)\n"
            "LEFT JOIN usage_records u ON u.request_id = v.request_id\n"
            "WHERE u.id IS NULL;"
        )
        return

    print("\t".join(FIELDS))
    for e in found:
        print("\t".join(str(e.get(f, "")) for f in FIELDS))


if __name__ == "__main__":
    main()
