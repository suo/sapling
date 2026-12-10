# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""Scenario and fixture registration, and the context a scenario runs in."""

from __future__ import annotations

import dataclasses
import re
import shlex
import shutil
import time
from functools import cached_property
from pathlib import Path
from typing import TYPE_CHECKING, Callable

from .auth import SCHEMES
from .errors import HarnessError, ScenarioFailure, Skip
from .gitclient import Git, Workspace
from .podman import Result

if TYPE_CHECKING:
    from .runner import ClientEnv, Repo, Run


@dataclasses.dataclass
class Scenario:
    name: str
    func: Callable[["Context"], None]
    kind: str  # which client family runs it: "git" or "sl"
    requires: tuple[str, ...]
    per_client: bool
    doc: str


SCENARIOS: dict[str, Scenario] = {}
FIXTURES: dict[str, Callable[["Context"], object]] = {}

# The client name of scenarios that drive several client environments.
ALL_CLIENTS = "all"

# The target capability each client family needs.
KIND_CAPABILITY = {"git": "git", "sl": "sapling"}


def scenario(
    name: str,
    *,
    kind: str = "git",
    requires: tuple[str, ...] = (),
    per_client: bool = True,
):
    """Register a scenario.

    `requires` lists target capabilities (see `Target.has`); a scenario whose
    requirements the target does not meet is reported as skipped, with the
    missing input named. A scenario runs once per client environment of its
    kind unless `per_client` is false.
    """

    def register(func):
        if name in SCENARIOS:
            raise HarnessError(f"duplicate scenario {name}")
        if not isinstance(requires, tuple):
            raise HarnessError(f"scenario {name}: requires must be a tuple")
        doc = (func.__doc__ or "").strip().splitlines()
        SCENARIOS[name] = Scenario(
            name,
            func,
            kind,
            (KIND_CAPABILITY[kind], *requires),
            per_client,
            doc[0] if doc else "",
        )
        return func

    return register


def fixture(name: str):
    """Register setup shared by scenarios; it runs once per run, on demand."""

    def register(func):
        FIXTURES[name] = func
        return func

    return register


class Context:
    """What a scenario sees: its clients, the target, and assertions."""

    def __init__(self, run: "Run", name: str, env: "ClientEnv", index: int):
        self.run = run
        self.target = run.target
        self.name = name
        self.env = env
        self.index = index
        self.slug = f"{index:03d}-" + re.sub(r"[^A-Za-z0-9_.-]+", "-", name)
        self.log: list[str] = []
        self.notes: list[str] = []
        self._workspaces: list[Workspace] = []
        self._started = time.monotonic()

    # -- clients ------------------------------------------------------------

    def _git(self, env: "ClientEnv", peer: bool) -> Git:
        container = self.run.container(env, peer=peer)
        ws = Workspace(container, self.slug)
        self._workspaces.append(ws)
        return Git(
            container,
            env.alias + ("(peer)" if peer else ""),
            ws,
            SCHEMES[self.target.auth_scheme],
            self.run.identity("writer"),
            origins=self.run.git_origins,
            has_ca=self.target.ca_file is not None,
            record=self.record,
            timeout=self.target.command_timeout_s,
            resolve_identity=self.run.identity,
        )

    @cached_property
    def git(self) -> Git:
        """git in the client environment under test."""
        return self._git(self.env, peer=False)

    @cached_property
    def peer(self) -> Git:
        """git in an independent environment, for checking what the server holds.

        Another client version when one is configured, else a second
        container of the same image; never shares state with `git`.
        """
        other = self.run.peer_env(self.env)
        return self._git(other, peer=other is self.env)

    def git_in(self, env: "ClientEnv", peer: bool = False) -> Git:
        return self._git(env, peer)

    @cached_property
    def sl(self):
        from .slclient import Sl

        return Sl.create(self, self.env, peer=False)

    @cached_property
    def sl_peer(self):
        from .slclient import Sl

        return Sl.create(self, self.env, peer=True)

    def workspace(self, container) -> Workspace:
        ws = Workspace(container, self.slug)
        self._workspaces.append(ws)
        return ws

    # -- target -------------------------------------------------------------

    def fixture(self, name: str):
        return self.run.fixture(name)

    def new_repo(self, role: str, kind: str = "git") -> "Repo":
        return self.run.alloc_repo(kind, f"{role}-{self.index}")

    def unique(self, stem: str) -> str:
        """A ref-safe name no other scenario or run uses."""
        return f"{stem}-{self.run.runid}-{self.index}"

    # -- assertions ---------------------------------------------------------

    def fail(self, message: str):
        raise ScenarioFailure(message)

    def check(self, condition: bool, message: str) -> None:
        if not condition:
            raise ScenarioFailure(message)

    def equal(self, actual, expected, what: str) -> None:
        if actual != expected:
            raise ScenarioFailure(f"{what}: expected {expected!r}, got {actual!r}")

    def skip(self, reason: str):
        raise Skip(reason)

    def note(self, text: str) -> None:
        """Record something worth reading in the report."""
        self.notes.append(text)
        self.log.append(f"note: {text}")

    # -- bookkeeping --------------------------------------------------------

    def record(self, res: Result, who: str = "") -> None:
        cmd = " ".join(shlex.quote(a) for a in res.argv)
        as_who = f" as {who}" if who else ""
        lines = [f"[{res.where}{as_who}] $ {cmd}  (exit {res.rc}, {res.seconds:.2f}s)"]
        for label, text in (("stdout", res.out), ("stderr", res.err)):
            text = text.strip()
            if text:
                if len(text) > 3000:
                    text = text[:1000] + "\n  [...]\n" + text[-2000:]
                lines.append(f"  {label}: " + text.replace("\n", "\n  "))
        self.log.append(self.run.redact("\n".join(lines)))

    def save_traces(self, logs: Path, limit: int = 256 * 1024) -> None:
        """Keep the tail of each client trace, for diagnosing a failure."""
        for ws in self._workspaces:
            for trace in sorted(ws.host().glob("trace-*.log")):
                dest = logs / f"{self.slug}.{ws.container.name}.{trace.name}"
                logs.mkdir(parents=True, exist_ok=True)
                data = trace.read_bytes()[-limit:]
                dest.write_text(self.run.redact(data.decode("utf-8", "replace")))

    def close(self) -> None:
        if not self.run.keep_work:
            for ws in self._workspaces:
                shutil.rmtree(ws.host(), ignore_errors=True)

    @property
    def seconds(self) -> float:
        return time.monotonic() - self._started
