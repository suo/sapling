# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""Thin wrapper over the container engine: build, run, exec."""

from __future__ import annotations

import dataclasses
import os
import subprocess
import time
from pathlib import Path

from .errors import HarnessError

# Exit codes of coreutils `timeout`.
TIMEOUT_RC = (124, 137)


@dataclasses.dataclass
class Result:
    argv: list[str]
    rc: int
    out_bytes: bytes
    err_bytes: bytes
    seconds: float
    where: str = ""

    @property
    def out(self) -> str:
        return self.out_bytes.decode("utf-8", "replace")

    @property
    def err(self) -> str:
        return self.err_bytes.decode("utf-8", "replace")

    @property
    def ok(self) -> bool:
        return self.rc == 0

    @property
    def timed_out(self) -> bool:
        return self.rc in TIMEOUT_RC


class Engine:
    def __init__(self, binary: str = "podman"):
        self.binary = binary
        # The engine forwards proxy variables into containers; clients and
        # the reference server must talk to each other directly. Only image
        # builds, which download, keep the caller's environment.
        self.env = {k: v for k, v in os.environ.items() if "proxy" not in k.lower()}

    def run(
        self,
        args: list[str],
        *,
        input: bytes | None = None,
        timeout: float | None = None,
    ) -> Result:
        argv = [self.binary] + args
        start = time.monotonic()
        try:
            proc = subprocess.run(
                argv,
                input=input,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                timeout=timeout,
                env=self.env,
            )
        except FileNotFoundError:
            raise HarnessError(f"container engine {self.binary!r} not found")
        except subprocess.TimeoutExpired as e:
            return Result(
                argv, 124, e.stdout or b"", e.stderr or b"", time.monotonic() - start
            )
        return Result(
            argv, proc.returncode, proc.stdout, proc.stderr, time.monotonic() - start
        )

    def must(self, args: list[str], **kwargs) -> Result:
        res = self.run(args, **kwargs)
        if not res.ok:
            raise HarnessError(
                f"{self.binary} {' '.join(args[:4])}... failed ({res.rc}): "
                f"{res.err.strip()[-2000:]}"
            )
        return res

    def image_exists(self, tag: str) -> bool:
        return self.run(["image", "exists", tag]).ok

    def image_id(self, tag: str) -> str:
        res = self.run(["image", "inspect", "--format", "{{.Id}}", tag])
        return res.out.strip() if res.ok else ""

    def build(
        self,
        tag: str,
        containerfile: Path,
        context: Path,
        build_args: dict[str, str],
        *,
        network: str | None = None,
    ) -> None:
        args = ["build", "-t", tag, "-f", str(containerfile)]
        if network:
            args += ["--network", network]
        for key, value in build_args.items():
            args += ["--build-arg", f"{key}={value}"]
        args.append(str(context))
        # Inherit stdio: image builds are long and their output is the log.
        rc = subprocess.call([self.binary] + args)
        if rc != 0:
            raise HarnessError(f"building {tag} failed (exit {rc})")


class Container:
    """A long-lived container that commands are exec'd into.

    `host_work` is bind-mounted at /work, so the harness reads and writes
    scenario files directly instead of copying them through the engine.
    """

    WORK = "/work"

    def __init__(
        self,
        engine: Engine,
        name: str,
        image: str,
        host_work: Path,
        *,
        mounts: list[tuple[Path, str, str]] | None = None,
        network: str = "host",
        env: dict[str, str] | None = None,
    ):
        self.engine = engine
        self.name = name
        self.image = image
        self.host_work = host_work
        self.mounts = mounts or []
        self.network = network
        self.env = env or {}
        self.started = False

    def start(self) -> None:
        if self.started:
            return
        self.host_work.mkdir(parents=True, exist_ok=True)
        self.engine.run(["rm", "-f", self.name])
        args = [
            "run",
            "-d",
            "--name",
            self.name,
            "--network",
            self.network,
            "--security-opt",
            "label=disable",
            "-v",
            f"{self.host_work}:{self.WORK}",
        ]
        for host, inside, mode in self.mounts:
            args += ["-v", f"{host}:{inside}:{mode}"]
        for key, value in self.env.items():
            args += ["--env", f"{key}={value}"]
        args += [self.image, "sleep", "infinity"]
        self.engine.must(args)
        self.started = True

    def remove(self) -> None:
        self.engine.run(["rm", "-f", "-t", "0", self.name])
        self.started = False

    def host_path(self, inside: str) -> Path:
        """The host path of a path under /work."""
        if inside != self.WORK and not inside.startswith(self.WORK + "/"):
            raise HarnessError(f"{inside} is not under {self.WORK}")
        return self.host_work / inside[len(self.WORK) :].lstrip("/")

    def _exec_argv(
        self,
        argv: list[str],
        cwd: str,
        env: dict[str, str] | None,
        timeout: float,
        stdin: bool,
    ) -> list[str]:
        cmd = [self.engine.binary, "exec"]
        if stdin:
            cmd.append("-i")
        cmd += ["--workdir", cwd]
        for key, value in (env or {}).items():
            cmd += ["--env", f"{key}={value}"]
        # `timeout` runs inside the container so the whole process tree dies.
        cmd += [self.name, "timeout", "--kill-after=10", str(int(timeout))]
        return cmd + argv

    def exec(
        self,
        argv: list[str],
        *,
        cwd: str = WORK,
        env: dict[str, str] | None = None,
        input: bytes | None = None,
        timeout: float = 600,
    ) -> Result:
        self.start()
        cmd = self._exec_argv(argv, cwd, env, timeout, input is not None)
        start = time.monotonic()
        proc = subprocess.run(
            cmd,
            input=input,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            env=self.engine.env,
        )
        return Result(
            argv,
            proc.returncode,
            proc.stdout,
            proc.stderr,
            time.monotonic() - start,
            where=self.name,
        )

    def popen(
        self,
        argv: list[str],
        *,
        cwd: str = WORK,
        env: dict[str, str] | None = None,
        timeout: float = 600,
    ) -> subprocess.Popen:
        self.start()
        cmd = self._exec_argv(argv, cwd, env, timeout, False)
        return subprocess.Popen(
            cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=self.engine.env
        )
