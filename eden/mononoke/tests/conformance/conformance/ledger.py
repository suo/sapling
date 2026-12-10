# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""The expected-failure ledger.

One reviewed TOML file. Each `[[expected_failure]]` names a scenario and a
client, says why it fails, who owns the fix, and when the entry expires:

    [[expected_failure]]
    scenario = "git.clone.partial"
    client = "git-old"            # a client name, or "*" for every client
    reason = "filter capability not advertised yet"
    owner = "someone"
    expires = 2027-01-31
    match = "ignored the filter"  # optional: regex the failure must match

An entry only ever turns a failure into an expected failure. A listed
scenario that passes is reported so the entry gets removed, and an expired
or malformed entry fails the run.
"""

from __future__ import annotations

import dataclasses
import datetime
import re
import tomllib
from pathlib import Path

from .errors import HarnessError

FIELDS = {"scenario", "client", "reason", "owner", "expires", "match"}
REQUIRED = ("scenario", "client", "reason", "owner", "expires")


@dataclasses.dataclass
class Entry:
    scenario: str
    client: str
    reason: str
    owner: str
    expires: datetime.date
    match: str = ""
    used: bool = False

    def covers(self, scenario: str, client: str) -> bool:
        return self.scenario == scenario and self.client in ("*", client)

    def expired(self, today: datetime.date) -> bool:
        return today > self.expires

    def label(self) -> str:
        return f"{self.scenario}[{self.client}]"


class Ledger:
    def __init__(self, entries: list[Entry], path: Path | None = None):
        self.entries = entries
        self.path = path

    def find(self, scenario: str, client: str) -> Entry | None:
        exact = [e for e in self.entries if e.covers(scenario, client)]
        exact.sort(key=lambda e: e.client == "*")
        return exact[0] if exact else None

    def problems(
        self,
        today: datetime.date,
        scenarios: set[str],
        clients: set[str],
    ) -> list[str]:
        """Reasons this ledger must fail the run."""
        out = []
        seen = set()
        for e in self.entries:
            if e.expired(today):
                out.append(
                    f"ledger entry {e.label()} expired on {e.expires} (owner: {e.owner})"
                )
            if e.scenario not in scenarios:
                out.append(f"ledger entry {e.label()} names an unknown scenario")
            if e.client != "*" and e.client not in clients:
                out.append(f"ledger entry {e.label()} names an unknown client")
            if (e.scenario, e.client) in seen:
                out.append(f"ledger entry {e.label()} is listed twice")
            seen.add((e.scenario, e.client))
        return out


def load_ledger(path: Path | None) -> Ledger:
    if path is None:
        return Ledger([])
    try:
        raw = tomllib.loads(path.read_text())
    except (OSError, tomllib.TOMLDecodeError) as e:
        raise HarnessError(f"cannot read ledger {path}: {e}")
    extra = set(raw) - {"expected_failure"}
    if extra:
        raise HarnessError(f"ledger {path}: unknown keys {sorted(extra)}")
    entries = []
    for i, item in enumerate(raw.get("expected_failure", []), 1):
        where = f"ledger {path} entry {i}"
        unknown = set(item) - FIELDS
        if unknown:
            raise HarnessError(f"{where}: unknown fields {sorted(unknown)}")
        for field in REQUIRED:
            value = item.get(field)
            if value is None or (isinstance(value, str) and not value.strip()):
                raise HarnessError(f"{where}: {field} is required")
        if not isinstance(item["expires"], datetime.date):
            raise HarnessError(f"{where}: expires must be a date (YYYY-MM-DD)")
        match = item.get("match", "")
        try:
            re.compile(match)
        except re.error as e:
            raise HarnessError(f"{where}: match is not a valid regex: {e}")
        entries.append(
            Entry(
                scenario=item["scenario"],
                client=item["client"],
                reason=item["reason"],
                owner=item["owner"],
                expires=item["expires"],
                match=match,
            )
        )
    return Ledger(entries, path)
