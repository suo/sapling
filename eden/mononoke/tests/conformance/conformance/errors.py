# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

from pathlib import Path


class ScenarioFailure(Exception):
    """The system under test did not behave as required."""


class Skip(Exception):
    """The scenario cannot run with the inputs given; the reason says why."""


class HarnessError(Exception):
    """The harness itself could not do its job (bad input, broken tooling)."""


def require_outside_repository(path: Path, what: str) -> None:
    """Refuse a work directory that lies inside a git or Sapling repository.

    Clients started with such a directory as their working directory can
    adopt the enclosing repository and change it.
    """
    resolved = path.resolve()
    for parent in (resolved, *resolved.parents):
        for marker in (".git", ".sl", ".hg"):
            if (parent / marker).exists():
                raise HarnessError(
                    f"{what} {resolved} is inside the repository at {parent}; "
                    "choose a directory outside any repository"
                )
