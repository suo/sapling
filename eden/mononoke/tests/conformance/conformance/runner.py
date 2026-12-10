# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""Run state and the scenario loop."""

from __future__ import annotations

import dataclasses
import datetime
import fnmatch
import re
import secrets
import shutil
import subprocess
import time
import traceback
from pathlib import Path

from .auth import ANONYMOUS, Identity, secret_strings
from .config import Target
from .errors import HarnessError, ScenarioFailure, Skip
from .images import ImageSpec
from .ledger import Entry, Ledger
from .podman import Container, Engine, Result
from .registry import ALL_CLIENTS, FIXTURES, SCENARIOS, Context, Scenario

PASS, FAIL, ERROR, SKIP, XFAIL, XPASS = (
    "pass",
    "fail",
    "error",
    "skip",
    "xfail",
    "xpass",
)


@dataclasses.dataclass
class ClientEnv:
    alias: str
    kind: str
    image: str
    version: str
    details: dict[str, str] = dataclasses.field(default_factory=dict)


@dataclasses.dataclass
class Repo:
    name: str
    kind: str
    urls: list[str]  # one per git endpoint
    lfs_url: str = ""
    sl_url: str = ""

    @property
    def url(self) -> str:
        return self.urls[0]


@dataclasses.dataclass
class Outcome:
    scenario: str
    client: str
    status: str
    message: str = ""
    seconds: float = 0.0
    notes: list[str] = dataclasses.field(default_factory=list)
    log: str = ""
    doc: str = ""
    ledger: Entry | None = None

    @property
    def id(self) -> str:
        return f"{self.scenario}[{self.client}]"


class Run:
    def __init__(
        self,
        target: Target,
        envs: list[ClientEnv],
        engine: Engine,
        outdir: Path,
        *,
        name_prefix: str = "conformance-",
        keep_work: bool = False,
        network: str = "host",
        client_env: dict[str, str] | None = None,
    ):
        self.target = target
        self.envs = envs
        self.engine = engine
        self.outdir = outdir
        self.name_prefix = name_prefix
        self.keep_work = keep_work
        self.network = network
        self.client_env = client_env or {}
        self.runid = secrets.token_hex(3)
        self.started = datetime.datetime.now(datetime.timezone.utc)
        self.repos: list[Repo] = []
        self.hook_log: list[str] = []
        self.scale: list[dict] = []
        self.server: dict = {}
        self._created: list[Repo] = []
        self._containers: dict[tuple[str, bool], Container] = {}
        self._fixtures: dict[str, tuple[bool, object]] = {}
        self._pool = {
            "git": list(target.repos_git),
            "sapling": list(target.repos_sapling),
        }
        self._index = 0
        self._wrong = Identity(
            "wrong",
            target.users["writer"].username if "writer" in target.users else "writer",
            secrets.token_hex(16),
        )
        self.secrets_dir = outdir / "secrets"
        self.work_dir = outdir / "work"
        self._prepare_secrets()
        self._secret_strings = self._collect_secrets()
        origins = [target.origin(u) for u in target.git_urls]
        if target.lfs_url:
            origins.append(target.origin(target.lfs_url))
        # Credentials are only ever configured for encrypted origins.
        self.git_origins = sorted({o for o in origins if o.startswith("https://")})
        if target.auth_scheme == "none":
            self.git_origins = sorted(set(origins))

    # -- identities and secrets ---------------------------------------------

    def _prepare_secrets(self) -> None:
        self.secrets_dir.mkdir(parents=True, exist_ok=True)
        self.secrets_dir.chmod(0o700)
        if self.target.ca_file:
            shutil.copyfile(self.target.ca_file, self.secrets_dir / "ca.crt")
        for user in self.target.users.values():
            if user.cert:
                shutil.copyfile(user.cert, self.secrets_dir / f"{user.role}.crt")
            if user.key:
                shutil.copyfile(user.key, self.secrets_dir / f"{user.role}.key")

    def identity(self, name: str) -> Identity:
        if name == "anonymous":
            return ANONYMOUS
        if name == "wrong":
            return self._wrong
        user = self.target.users.get(name)
        if user is None:
            if name == "writer" and self.target.auth_scheme == "none":
                return Identity("writer")
            raise HarnessError(f"target has no [users.{name}]")
        return Identity(
            name,
            user.username,
            user.token,
            cert=f"/secrets/{name}.crt" if user.cert else "",
            key=f"/secrets/{name}.key" if user.key else "",
        )

    def _collect_secrets(self) -> list[tuple[str, str]]:
        found = []
        for name in list(self.target.users) + ["wrong"]:
            for text in secret_strings(self.identity(name)):
                if len(text) >= 6:
                    found.append((text, f"[{name}-secret]"))
        return sorted(found, key=lambda pair: -len(pair[0]))

    def redact(self, text: str) -> str:
        for secret, label in self._secret_strings:
            text = text.replace(secret, label)
        return text

    # -- containers ---------------------------------------------------------

    def container(self, env: ClientEnv, peer: bool = False) -> Container:
        key = (env.alias, peer)
        if key not in self._containers:
            suffix = env.alias + ("-peer" if peer else "")
            self._containers[key] = Container(
                self.engine,
                f"{self.name_prefix}{self.runid}-{suffix}",
                env.image,
                self.work_dir / suffix,
                mounts=[(self.secrets_dir, "/secrets", "ro")]
                + [(host, inside, "rw") for host, inside in self.target.client_mounts],
                network=self.network,
                env=self.client_env,
            )
        container = self._containers[key]
        container.start()
        return container

    def envs_of(self, kind: str) -> list[ClientEnv]:
        return [e for e in self.envs if e.kind == kind]

    def peer_env(self, env: ClientEnv) -> ClientEnv:
        """A different client environment of the same kind, if there is one."""
        others = [e for e in self.envs_of(env.kind) if e is not env]
        return others[0] if others else env

    # -- hooks and repos ----------------------------------------------------

    def hook(self, command: str, *, timeout: int = 600, **subst: str) -> Result:
        """Run a target-supplied command on the host."""
        for key, value in subst.items():
            command = command.replace("{" + key + "}", value)
        start = time.monotonic()
        try:
            proc = subprocess.run(
                ["sh", "-c", command],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                timeout=timeout,
            )
            rc, out, err = proc.returncode, proc.stdout, proc.stderr
        except subprocess.TimeoutExpired as e:
            rc, out, err = 124, e.stdout or b"", e.stderr or b""
        res = Result(
            ["sh", "-c", command], rc, out, err, time.monotonic() - start, "host"
        )
        self.hook_log.append(
            self.redact(
                f"$ {command}  (exit {rc}, {res.seconds:.2f}s)\n"
                f"{res.out.strip()}\n{res.err.strip()}".rstrip()
            )
        )
        return res

    def alloc_repo(self, kind: str, role: str) -> Repo:
        """A fresh, empty repository on the target."""
        target = self.target
        if target.repo_create:
            name = f"{target.repo_prefix}-{self.runid}-{role}"
            res = self.hook(target.repo_create, repo=name, kind=kind)
            if not res.ok:
                raise HarnessError(
                    f"repos.create hook failed for {name} ({res.rc}): "
                    f"{(res.err or res.out).strip()[-500:]}"
                )
            created = True
        else:
            pool = self._pool[kind]
            if not pool:
                raise HarnessError(
                    f"no pre-created {kind} repository left for {role!r}: give "
                    f"more names in [repos] {kind}, or a [repos] create hook"
                )
            name = pool.pop(0)
            created = False
        repo = Repo(
            name=name,
            kind=kind,
            urls=[u.replace("{repo}", name) for u in target.git_urls],
            lfs_url=target.lfs_url.replace("{repo}", name),
            sl_url=target.sl_repo_url.replace("{repo}", name),
        )
        self.repos.append(repo)
        if created:
            self._created.append(repo)
        return repo

    # -- fixtures -----------------------------------------------------------

    def next_index(self) -> int:
        self._index += 1
        return self._index

    def fixture(self, name: str):
        if name not in self._fixtures:
            func = FIXTURES[name]
            kind = getattr(func, "kind", "git")
            envs = self.envs_of(kind)
            if not envs:
                raise HarnessError(f"fixture {name} needs a {kind} client")
            ctx = Context(self, f"fixture-{name}", envs[0], self.next_index())
            try:
                self._fixtures[name] = (True, func(ctx))
            except Exception as e:
                self._fixtures[name] = (False, e)
            finally:
                ctx.close()
                self._write_log(f"fixture-{name}", ctx.log)
        ok, value = self._fixtures[name]
        if ok:
            return value
        if isinstance(value, ScenarioFailure):
            raise ScenarioFailure(f"setup ({name}): {value}")
        if isinstance(value, Skip):
            raise Skip(f"setup ({name}): {value}")
        raise HarnessError(f"setup ({name}): {type(value).__name__}: {value}")

    def _write_log(self, name: str, lines: list[str]) -> Path:
        logs = self.outdir / "logs"
        logs.mkdir(parents=True, exist_ok=True)
        path = logs / (re.sub(r"[^A-Za-z0-9_.-]+", "-", name) + ".log")
        path.write_text("\n".join(lines) + "\n")
        return path

    # -- scenarios ----------------------------------------------------------

    def run_scenario(self, scenario: Scenario, env: ClientEnv) -> Outcome:
        client = env.alias if scenario.per_client else ALL_CLIENTS
        outcome = Outcome(scenario.name, client, PASS, doc=scenario.doc)
        try:
            missing = [m for m in map(self.target.has, scenario.requires) if m]
        except HarnessError as e:
            outcome.status, outcome.message = ERROR, str(e)
            return outcome
        if missing:
            outcome.status, outcome.message = SKIP, missing[0]
            return outcome
        ctx = Context(self, f"{scenario.name}-{client}", env, self.next_index())
        try:
            scenario.func(ctx)
        except Skip as e:
            outcome.status, outcome.message = SKIP, str(e)
        except ScenarioFailure as e:
            outcome.status, outcome.message = FAIL, self.redact(str(e))
        except HarnessError as e:
            outcome.status, outcome.message = ERROR, self.redact(str(e))
        except Exception as e:
            outcome.status = ERROR
            outcome.message = self.redact(f"{type(e).__name__}: {e}")
            ctx.log.append(self.redact(traceback.format_exc()))
        finally:
            if outcome.status in (FAIL, ERROR):
                ctx.save_traces(self.outdir / "logs")
            ctx.close()
        outcome.seconds = ctx.seconds
        outcome.notes = [self.redact(n) for n in ctx.notes]
        outcome.log = "\n".join(ctx.log)
        self._write_log(f"{outcome.scenario}--{outcome.client}", ctx.log)
        return outcome

    def cleanup(self) -> None:
        for container in self._containers.values():
            container.remove()
        if self.target.repo_delete and not self.keep_work:
            for repo in self._created:
                self.hook(self.target.repo_delete, repo=repo.name, kind=repo.kind)
        shutil.rmtree(self.secrets_dir, ignore_errors=True)
        if not self.keep_work:
            shutil.rmtree(self.work_dir, ignore_errors=True)
        if self.hook_log:
            self._write_log("hooks", self.hook_log)


def select(
    envs: list[ClientEnv], only: list[str], exclude: list[str]
) -> list[tuple[Scenario, ClientEnv]]:
    """Scenario instances to run, in registration order."""
    picked = []
    for scenario in SCENARIOS.values():
        if only and not any(fnmatch.fnmatch(scenario.name, p) for p in only):
            continue
        if any(fnmatch.fnmatch(scenario.name, p) for p in exclude):
            continue
        kind_envs = [e for e in envs if e.kind == scenario.kind]
        if not scenario.per_client:
            kind_envs = kind_envs[:1]
        picked += [(scenario, env) for env in kind_envs]
    return picked


def apply_ledger(outcomes: list[Outcome], ledger: Ledger) -> None:
    for outcome in outcomes:
        entry = ledger.find(outcome.scenario, outcome.client)
        if entry is None:
            continue
        entry.used = True
        if outcome.status == FAIL:
            if entry.match and not re.search(entry.match, outcome.message):
                outcome.notes.append(
                    f"the ledger expects a failure matching {entry.match!r}; "
                    "this is a different failure"
                )
                continue
            outcome.status, outcome.ledger = XFAIL, entry
        elif outcome.status == PASS:
            outcome.status, outcome.ledger = XPASS, entry


def verdict(
    outcomes: list[Outcome], ledger_problems: list[str], strict: bool
) -> tuple[bool, list[str]]:
    """Whether the run passes, and why not."""
    reasons = list(ledger_problems)
    failed = [o.id for o in outcomes if o.status in (FAIL, ERROR)]
    if failed:
        reasons.append(f"{len(failed)} unexpected failure(s): " + ", ".join(failed))
    if strict:
        skipped = [o.id for o in outcomes if o.status == SKIP]
        if skipped:
            reasons.append(
                f"{len(skipped)} scenario(s) skipped under --strict: "
                + ", ".join(skipped)
            )
    if all(o.status == SKIP for o in outcomes):
        reasons.append("no scenario ran")
    return (not reasons, reasons)


def run_all(
    run: Run,
    instances: list[tuple[Scenario, ClientEnv]],
    progress=print,
) -> list[Outcome]:
    outcomes = []
    for scenario, env in instances:
        outcome = run.run_scenario(scenario, env)
        outcomes.append(outcome)
        line = f"{outcome.status.upper():5} {outcome.id} ({outcome.seconds:.1f}s)"
        if outcome.status != PASS and outcome.message:
            line += f"\n      {outcome.message.splitlines()[0][:300]}"
        progress(line)
    return outcomes


def envs_from_specs(specs: list[ImageSpec], wanted: list[str]) -> list[ClientEnv]:
    known = {s.alias for s in specs}
    for alias in wanted:
        if alias not in known:
            raise HarnessError(
                f"unknown client {alias!r}; known: {', '.join(sorted(known))}"
            )
    return [
        ClientEnv(s.alias, s.kind, s.tag, s.version)
        for s in specs
        if not wanted or s.alias in wanted
    ]
