#!/usr/bin/env python3
# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""Checks on Prometheus text exposition files scraped from Mononoke.

    promcheck.py validate SCRAPE...
        Parse each file strictly and fail on anything malformed.

    promcheck.py moved BEFORE AFTER PATTERN...
        Fail unless, for each regular expression PATTERN, the sum of the
        samples whose name matches it is larger in AFTER than in BEFORE.

    promcheck.py names --scrape SCRAPE... --used FILE... [--expected-on-error LIST]
                       [--deployment-specific LIST --without KIND...]
        Fail unless every metric named in the dashboards and rule files
        given with --used is present in one of the scrapes. Names in the
        first LIST, one at the start of each line, are reported but not
        required: series that a server only creates when it first hits that
        error. The second LIST names, after each metric, the kind of
        deployment that exports it; the metrics of a KIND given with
        --without are reported but not required.

Only the Python standard library is used.
"""

import argparse
import math
import re
import sys

NAME = re.compile(r"[a-zA-Z_:][a-zA-Z0-9_:]*\Z")
LABEL_NAME = re.compile(r"[a-zA-Z_][a-zA-Z0-9_]*\Z")
TYPES = ("counter", "gauge", "summary", "histogram", "untyped")
SUFFIXES = {
    "summary": ("", "_sum", "_count"),
    "histogram": ("_bucket", "_sum", "_count"),
}
# Metric names as they appear in PromQL expressions of dashboards and rules.
USED_NAME = re.compile(r"\b((?:mononoke|process)_[a-zA-Z0-9_]+)\b")


class FormatError(Exception):
    pass


def parse_value(text):
    if text in ("+Inf", "Inf"):
        return math.inf
    if text == "-Inf":
        return -math.inf
    if text == "NaN":
        return math.nan
    try:
        return float(text)
    except ValueError:
        raise FormatError(f"bad sample value {text!r}")


def parse_labels(text):
    """Parse '{a="b",c="d"}' at the start of text; return (labels, rest)."""
    labels = []
    pos = 1
    while True:
        if pos >= len(text):
            raise FormatError("unterminated labels")
        if text[pos] == "}":
            return labels, text[pos + 1 :]
        eq = text.find('="', pos)
        if eq < 0:
            raise FormatError("label without a quoted value")
        name = text[pos:eq]
        if not LABEL_NAME.match(name):
            raise FormatError(f"bad label name {name!r}")
        pos = eq + 2
        value = []
        while True:
            if pos >= len(text):
                raise FormatError("unterminated label value")
            c = text[pos]
            if c == "\\":
                escaped = text[pos + 1 : pos + 2]
                if escaped not in ("\\", '"', "n"):
                    raise FormatError(f"bad escape \\{escaped}")
                value.append("\n" if escaped == "n" else escaped)
                pos += 2
            elif c == '"':
                pos += 1
                break
            else:
                value.append(c)
                pos += 1
        labels.append((name, "".join(value)))
        if text[pos : pos + 1] == ",":
            pos += 1


def parse(text):
    """Parse an exposition strictly.

    Returns (samples, types): samples maps (name, labels) to a value, with
    labels a tuple of (name, value) pairs; types maps a family to its type.
    """
    if text and not text.endswith("\n"):
        raise FormatError("last line is not terminated")
    samples = {}
    types = {}
    helps = set()
    closed = set()
    current = None
    buckets = {}
    for number, line in enumerate(text.split("\n")[:-1], 1):
        try:
            if not line:
                raise FormatError("empty line")
            if line.startswith("#"):
                parts = line.split(" ", 3)
                if len(parts) < 3 or parts[0] != "#" or parts[1] not in ("HELP", "TYPE"):
                    raise FormatError("unknown comment")
                keyword, name = parts[1], parts[2]
                rest = parts[3] if len(parts) > 3 else ""
                if not NAME.match(name):
                    raise FormatError(f"bad metric name {name!r}")
                if keyword == "HELP":
                    if name in helps:
                        raise FormatError(f"second HELP for {name}")
                    helps.add(name)
                else:
                    if rest not in TYPES:
                        raise FormatError(f"bad type {rest!r}")
                    if name in types:
                        raise FormatError(f"second TYPE for {name}")
                    types[name] = rest
                if current != name:
                    if current is not None:
                        closed.add(current)
                    if name in closed:
                        raise FormatError(f"family {name} is split up")
                    current = name
                continue

            match = re.match(r"[^{ ]+", line)
            name = match.group(0) if match else ""
            if not NAME.match(name):
                raise FormatError(f"bad metric name {name!r}")
            rest = line[len(name) :]
            labels = []
            if rest.startswith("{"):
                labels, rest = parse_labels(rest)
            if not rest.startswith(" ") or " " in rest[1:]:
                raise FormatError("expected one value after the series")
            value = parse_value(rest[1:])
            if len({label for label, _ in labels}) != len(labels):
                raise FormatError("duplicate label name")
            key = (name, tuple(labels))
            if key in samples:
                raise FormatError("duplicate series")
            samples[key] = value

            if current is None or current not in types:
                raise FormatError("sample before its TYPE")
            kind = types[current]
            if not name.startswith(current):
                raise FormatError(f"sample is outside family {current}")
            suffix = name[len(current) :]
            if suffix not in SUFFIXES.get(kind, ("",)):
                raise FormatError(f"not a {kind} sample of {current}")
            if kind == "counter" and not value >= 0:
                raise FormatError("negative counter")
            if kind == "histogram":
                series = (current, tuple(l for l in labels if l[0] != "le"))
                seen = buckets.setdefault(series, [])
                if suffix == "_bucket":
                    le = [v for label, v in labels if label == "le"]
                    if not le:
                        raise FormatError("bucket without le")
                    bound = parse_value(le[0])
                    if seen and not bound > seen[-1][0]:
                        raise FormatError("buckets out of order")
                    if seen and value < seen[-1][1]:
                        raise FormatError("bucket counts decrease")
                    seen.append((bound, value))
                elif suffix == "_count":
                    if not seen or seen[-1][0] != math.inf:
                        raise FormatError("no +Inf bucket before the count")
                    if seen[-1][1] != value:
                        raise FormatError("count differs from the +Inf bucket")
        except FormatError as e:
            raise FormatError(f"line {number}: {e}: {line}") from None
    for family in types:
        if family not in helps:
            raise FormatError(f"no HELP for {family}")
    return samples, types


def load(path):
    with open(path, encoding="utf-8") as f:
        try:
            return parse(f.read())
        except FormatError as e:
            raise FormatError(f"{path}: {e}") from None


def total(samples, pattern):
    regex = re.compile(pattern)
    values = [value for (name, _), value in samples.items() if regex.fullmatch(name)]
    return sum(values), len(values)


def cmd_validate(args):
    for path in args.scrape:
        samples, types = load(path)
        kinds = {}
        for kind in types.values():
            kinds[kind] = kinds.get(kind, 0) + 1
        summary = ", ".join(f"{count} {kind}" for kind, count in sorted(kinds.items()))
        print(f"{path}: ok: {len(samples)} samples in {len(types)} families ({summary})")
    return 0


def cmd_moved(args):
    before, _ = load(args.before)
    after, _ = load(args.after)
    failed = False
    for pattern in args.pattern:
        old, _ = total(before, pattern)
        new, series = total(after, pattern)
        moved = new > old
        failed |= not moved
        print(f"{'ok  ' if moved else 'FAIL'} {pattern}: {old:g} -> {new:g} ({series} series)")
    return 1 if failed else 0


def cmd_names(args):
    exported = set()
    for path in args.scrape:
        samples, types = load(path)
        exported.update(name for name, _ in samples)
        exported.update(types)
    on_error = set()
    if args.expected_on_error:
        with open(args.expected_on_error, encoding="utf-8") as f:
            on_error = {
                line.split()[0] for line in f if line.strip() and not line.startswith("#")
            }
    elsewhere = {}
    if args.deployment_specific:
        with open(args.deployment_specific, encoding="utf-8") as f:
            for line in f:
                if line.strip() and not line.startswith("#"):
                    name, kind = line.split()[:2]
                    if kind in args.without:
                        elsewhere[name] = kind
    missing = False
    for path in args.used:
        with open(path, encoding="utf-8") as f:
            used = sorted(set(USED_NAME.findall(f.read())))
        absent = [name for name in used if name not in exported]
        unknown = [name for name in absent if name not in on_error and name not in elsewhere]
        other = [name for name in absent if name in elsewhere]
        missing |= bool(unknown)
        print(
            f"{path}: {len(used)} metric names: {len(used) - len(absent)} in the scrapes, "
            f"{len(absent) - len(unknown) - len(other)} only exported after an error, "
            f"{len(other)} only exported by another kind of deployment, {len(unknown)} unknown"
        )
        for name in absent:
            if name in unknown:
                kind = "unknown"
            elif name in elsewhere:
                kind = f"not exported here, needs {elsewhere[name]}"
            else:
                kind = "not observed, created on first error"
            print(f"  {kind}: {name}")
    return 1 if missing else 0


def main():
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    commands = parser.add_subparsers(dest="command", required=True)
    validate = commands.add_parser("validate")
    validate.add_argument("scrape", nargs="+")
    validate.set_defaults(func=cmd_validate)
    moved = commands.add_parser("moved")
    moved.add_argument("before")
    moved.add_argument("after")
    moved.add_argument("pattern", nargs="+")
    moved.set_defaults(func=cmd_moved)
    names = commands.add_parser("names")
    names.add_argument("--scrape", nargs="+", required=True)
    names.add_argument("--used", nargs="+", required=True)
    names.add_argument("--expected-on-error")
    names.add_argument("--deployment-specific")
    names.add_argument("--without", nargs="*", default=[])
    names.set_defaults(func=cmd_names)
    args = parser.parse_args()
    try:
        return args.func(args)
    except FormatError as e:
        print(f"error: {e}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
