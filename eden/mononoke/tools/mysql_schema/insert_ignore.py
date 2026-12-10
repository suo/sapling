# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""`INSERT IGNORE` and values that are too long for their column.

MySQL stores such a value cut short when the statement has `IGNORE`, strict
mode or not. `mononoke_queries!` therefore checks the values of an
`INSERT IGNORE` against the widths of the columns before it sends one to a
stock MySQL server (`common/rust/sql_ext/src/oss/widths.rs`). It can only do
that for a statement written the plain way, which this checks for every
query: `{insert_or_ignore} INTO table [(columns)] VALUES {values}`, or
`VALUES ({a}, {b})` with one parameter per string column. Keep the rules
here and in the Rust file in step.
"""

import re

import schema_lib

STATEMENT_RE = re.compile(
    r"\s*(?:\{insert_or_ignore\}|INSERT\s+IGNORE)\s+INTO\s+`?(\w+)`?\s*(?:\(([^)]*)\))?\s*VALUES\s*(.*?)\s*$",
    re.I | re.S,
)
IGNORE_RE = re.compile(r"\{insert_or_ignore\}|\b(INSERT|UPDATE)\s+IGNORE\b", re.I)


def why_unchecked(query, tables):
    """None if the values of this `INSERT IGNORE` get checked, else why not.

    `tables` is {table: [columns, ...]} with one list of (column, limit, unit)
    per table of that name.
    """
    m = STATEMENT_RE.match(query["mysql"])
    if not m:
        return "not written as INSERT IGNORE INTO table [(columns)] VALUES ..."
    table, column_list, values = m.groups()
    names = [c.strip(" `\n\t") for c in column_list.split(",")] if column_list else None
    columns = None
    for candidate in tables.get(table, []):
        by_name = {c[0]: c for c in candidate}
        if names is None:
            columns = candidate
        elif all(name in by_name for name in names):
            columns = [by_name[name] for name in names]
        if columns is not None:
            break
    if columns is None:
        return f"table `{table}` with these columns is not in the MySQL schema"
    if values == "{values}":
        rows = [p for p in query["params"] if p["kind"] == "values"]
        if len(rows) != 1 or len(rows[0]["columns"]) != len(columns):
            return "the rows do not have one field per column"
        return None
    if not (values.startswith("(") and values.endswith(")")):
        return "VALUES is neither {values} nor one row of parameters"
    items = [item.strip() for item in values[1:-1].split(",")]
    if len(items) != len(columns):
        return "VALUES does not have one item per column"
    for item, (column, limit, _unit) in zip(items, columns):
        if limit is not None and not re.fullmatch(r"\{\w+\}", item):
            return f"string column `{column}` gets `{item}`, not a parameter"
    return None


def check(queries):
    """(summary line, failures) for the `INSERT IGNORE` statements."""
    tables = {}
    for f in schema_lib.load_schema_files():
        for table, columns in schema_lib.table_columns(f.statements()).items():
            tables.setdefault(table, []).append(columns)
    failures = []
    count = 0
    for q in queries:
        if not IGNORE_RE.search(q["mysql"]):
            continue
        count += 1
        reason = why_unchecked(q, tables)
        if reason:
            failures.append(
                f"{q['file']}:{q['name']}: an INSERT IGNORE whose values are not checked against "
                f"the column widths ({reason}); MySQL would store a value that is too long cut short"
            )
    return f"{count} INSERT IGNORE statements, values checked against the column widths", failures
