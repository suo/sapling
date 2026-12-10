# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""Empty `>list` parameters on a stock MySQL server.

An empty list is rendered as `x IN ()`, which SQLite evaluates to false and
MySQL rejects. `mononoke_queries!` answers for a stock MySQL server itself
when the text shows that the statement cannot return or change a row with a
list empty (`common/rust/sql_ext/src/oss/empty_list.rs`). This applies the
same rules to every query, so that the ones they do not cover get looked at:
each has to be listed in empty_list_reviewed.txt with why no caller hands it
an empty list. Keep the rules here and in the Rust file in step.
"""

import os
import re

import schema_lib

REVIEWED = os.path.join(schema_lib.HERE, "empty_list_reviewed.txt")

AGGREGATES = {
    "ANY_VALUE", "AVG", "BIT_AND", "BIT_OR", "BIT_XOR", "COUNT", "GROUP_CONCAT", "JSON_ARRAYAGG",
    "JSON_OBJECTAGG", "MAX", "MIN", "STD", "STDDEV", "SUM", "VARIANCE",
}  # fmt: skip
NOT_A_PLAIN_CONJUNCTION = {
    "CASE", "COALESCE", "EXCEPT", "EXISTS", "IF", "IFNULL", "INTERSECT", "LEFT", "OR", "OUTER",
    "RIGHT", "UNION", "WITH", "XOR",
}  # fmt: skip

TOKEN_RE = re.compile(
    r"""
      \s+ | --[^\n]* | /\*.*?\*/                       # skipped
    | (?P<quoted>'(?:\\.|''|[^'\\])*' | "(?:\\.|""|[^"\\])*" | `(?:``|[^`])*`)
    | (?P<placeholder>\{[^}]*\})
    | (?P<word>\w+)
    | (?P<other>.)
    """,
    re.S | re.X,
)


def tokens(sql):
    """Words (upper case), `{placeholders}` and punctuation, without comments
    and with every quoted string or name collapsed to `''`."""
    out = []
    for m in TOKEN_RE.finditer(sql):
        if m.group("quoted"):
            out.append("''")
        elif m.group("placeholder"):
            out.append(m.group("placeholder"))
        elif m.group("word"):
            out.append(m.group("word").upper())
        elif m.group("other"):
            out.append(m.group("other"))
    return out


def why_not(sql, empty):
    """None if `sql` returns and changes no rows when the lists named in
    `empty` have no elements; otherwise what stops the text from showing it."""
    placeholders = {"{" + name + "}" for name in empty if name}
    if not placeholders:
        return "no empty list"
    toks = tokens(sql)
    first = toks[0] if toks else ""
    if first not in ("SELECT", "UPDATE", "DELETE"):
        return "not a plain SELECT, UPDATE or DELETE"
    if toks.count("SELECT") != (1 if first == "SELECT" else 0) or toks.count("WHERE") != 1:
        return "more than one statement level"
    for tok in toks:
        if tok in NOT_A_PLAIN_CONJUNCTION:
            return tok
    for i, tok in enumerate(toks):
        if tok != "NOT":
            continue
        nxt = toks[i + 1] if i + 1 < len(toks) else ""
        if nxt == "(":
            return "NOT (...)"
        if nxt == "IN" and i + 2 < len(toks) and toks[i + 2] in placeholders:
            return "NOT IN the list"
    if first == "SELECT" and "GROUP" not in toks:
        for i, tok in enumerate(toks[:-1]):
            if tok in AGGREGATES and toks[i + 1] == "(":
                return "aggregate without GROUP BY"
    where = toks.index("WHERE")
    for i, tok in enumerate(toks):
        if i > where and tok in placeholders and toks[i - 1] == "IN":
            return None
    return "the list is not in the WHERE clause"


def check(queries):
    """(summary line, failures) for the queries that take lists."""
    reviewed = {}
    if os.path.exists(REVIEWED):
        with open(REVIEWED) as f:
            for line in f:
                line = line.split("#", 1)[0].strip()
                if line:
                    key, _, reason = line.partition(" ")
                    reviewed[key] = reason.strip()
    failures = []
    recognised = 0
    special = set()
    for q in queries:
        lists = [p["name"] for p in q["params"] if p["kind"] == "list"]
        if not lists:
            continue
        key = f"{q['file']}:{q['name']}"
        # Any one of the lists may be the empty one.
        reasons = {name: why_not(q["mysql"], [name]) for name in lists}
        reasons = {name: reason for name, reason in reasons.items() if reason}
        if not reasons:
            recognised += 1
            continue
        special.add(key)
        if not reviewed.get(key):
            detail = ", ".join(f"{name}: {reason}" for name, reason in reasons.items())
            failures.append(
                f"{key}: an empty list is not known to leave it without rows ({detail}); "
                "make its callers skip it for an empty list and record that in empty_list_reviewed.txt"
            )
    for key in sorted(set(reviewed) - special):
        failures.append(f"{key}: listed in empty_list_reviewed.txt but needs no review")
    summary = (
        f"{recognised + len(special)} queries take lists: {recognised} are answered without the "
        f"server when a list is empty, {len(special)} depend on their callers"
    )
    return summary, failures


assert why_not("SELECT a FROM t WHERE r = {r} AND a IN {ids}", ["ids"]) is None
assert why_not("DELETE FROM t WHERE a IN {ids} AND n <> 'x OR y' -- or", ["ids"]) is None
assert why_not("SELECT s, COUNT(*) FROM t WHERE a IN {ids} AND k NOT IN ('a') GROUP BY s", ["ids"]) is None
assert why_not("SELECT a FROM t WHERE a IN {ids} OR b = 1", ["ids"]) == "OR"
assert why_not("SELECT a FROM t WHERE a NOT IN {ids}", ["ids"]) == "NOT IN the list"
assert why_not("SELECT COUNT(*) FROM t WHERE a IN {ids}", ["ids"]) == "aggregate without GROUP BY"
assert why_not("SELECT a FROM t WHERE b IN (SELECT b FROM u WHERE a IN {ids})", ["ids"]) is not None
