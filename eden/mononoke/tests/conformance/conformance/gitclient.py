# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""Client-side helpers: workspaces, git, and raw HTTP via curl."""

from __future__ import annotations

import dataclasses
import shlex
from pathlib import Path
from typing import Callable

from .auth import Identity, Scheme, _curl_quote
from .errors import ScenarioFailure
from .podman import Container, Result

CA_PATH = "/secrets/ca.crt"

# git subcommands that talk to the server.
NETWORK_COMMANDS = frozenset({"clone", "fetch", "push", "pull", "ls-remote", "lfs"})

GITCONFIG = """\
[user]
	name = Conformance Tester
	email = conformance@example.com
[init]
	defaultBranch = main
[advice]
	detachedHead = false
[gc]
	auto = 0
[maintenance]
	auto = false
[fetch]
	unpackLimit = 1
[protocol "file"]
	allow = always
"""


class Workspace:
    """A scratch directory in one container, also visible on the host."""

    def __init__(self, container: Container, slug: str):
        self.container = container
        self.root = f"{Container.WORK}/{slug}"
        self._counter = 0
        self.host().mkdir(parents=True, exist_ok=True)

    def path(self, *parts: str) -> str:
        return "/".join([self.root, *parts])

    def host(self, *parts: str) -> Path:
        return self.container.host_path(self.path(*parts))

    def write(self, rel: str, content: str | bytes, mode: int = 0o644) -> str:
        host = self.host(rel)
        host.parent.mkdir(parents=True, exist_ok=True)
        data = content.encode() if isinstance(content, str) else content
        host.write_bytes(data)
        host.chmod(mode)
        return self.path(rel)

    def read(self, rel: str) -> bytes:
        return self.host(rel).read_bytes()

    def fresh(self, stem: str) -> str:
        """A relative name not used before in this workspace."""
        self._counter += 1
        return f"{stem}-{self._counter}"


@dataclasses.dataclass
class HttpResponse:
    status: int  # 0 when no HTTP response arrived
    version: str
    headers: list[tuple[str, str]]
    body: bytes
    curl_rc: int
    curl_err: str

    def header(self, name: str) -> list[str]:
        return [v for k, v in self.headers if k.lower() == name.lower()]

    def describe(self) -> str:
        if self.status == 0:
            return (
                f"no HTTP response (curl exit {self.curl_rc}: {self.curl_err.strip()})"
            )
        return f"HTTP {self.status}"


def parse_header_blocks(raw: bytes) -> list[tuple[str, str]]:
    """Headers of the last response in a curl -D dump."""
    blocks = [b for b in raw.replace(b"\r\n", b"\n").split(b"\n\n") if b.strip()]
    if not blocks:
        return []
    headers = []
    for line in blocks[-1].split(b"\n")[1:]:
        key, sep, value = line.decode("latin-1").partition(":")
        if sep:
            headers.append((key.strip(), value.strip()))
    return headers


class Git:
    """git (and curl) in one client container, acting as one identity."""

    def __init__(
        self,
        container: Container,
        alias: str,
        ws: Workspace,
        scheme: Scheme,
        identity: Identity,
        *,
        origins: list[str],
        has_ca: bool,
        record: Callable[[Result, str], None],
        timeout: int,
        resolve_identity: Callable[[str], Identity],
        extra_config: str = "",
    ):
        self.container = container
        self.alias = alias
        self.ws = ws
        self.scheme = scheme
        self.identity = identity
        self.origins = origins
        self.has_ca = has_ca
        self.record = record
        self.timeout = timeout
        self.resolve_identity = resolve_identity
        self.extra_config = extra_config
        self._home: str | None = None
        self._homes = 0

    def _derive(self, identity: Identity, extra_config: str) -> "Git":
        return Git(
            self.container,
            self.alias,
            self.ws,
            self.scheme,
            identity,
            origins=self.origins,
            has_ca=self.has_ca,
            record=self.record,
            timeout=self.timeout,
            resolve_identity=self.resolve_identity,
            extra_config=extra_config,
        )

    def as_user(self, who: str | Identity) -> "Git":
        """The same client with another identity (and its own HOME)."""
        ident = who if isinstance(who, Identity) else self.resolve_identity(who)
        return self._derive(ident, self.extra_config)

    def with_config(self, config: str) -> "Git":
        """The same client and identity with extra ~/.gitconfig content."""
        return self._derive(self.identity, self.extra_config + config)

    @property
    def home(self) -> str:
        if self._home is None:
            rel = self.ws.fresh(f"home-{self.identity.name}")
            config = GITCONFIG
            if self.has_ca:
                config += f"[http]\n\tsslCAInfo = {CA_PATH}\n"
            config += self.scheme.git_config(self.identity, self.origins)
            config += self.extra_config
            self.ws.write(f"{rel}/.gitconfig", config, 0o600)
            creds = self.scheme.git_credentials(self.identity, self.origins)
            if creds:
                self.ws.write(f"{rel}/.git-credentials", creds, 0o600)
            self._home = self.ws.path(rel)
        return self._home

    def env(self) -> dict[str, str]:
        return {
            "HOME": self.home,
            "GIT_CONFIG_NOSYSTEM": "1",
            "GIT_TERMINAL_PROMPT": "0",
            "GIT_ASKPASS": "/bin/false",
            "LC_ALL": "C.UTF-8",
            "TZ": "UTC",
        }

    def sh(
        self,
        argv: list[str],
        *,
        cwd: str | None = None,
        env: dict[str, str] | None = None,
        input: bytes | None = None,
        timeout: int | None = None,
        check: bool = True,
        what: str = "",
    ) -> Result:
        """Run any command in this client's environment."""
        res = self.container.exec(
            argv,
            cwd=cwd or self.ws.root,
            env={**self.env(), **(env or {})},
            input=input,
            timeout=timeout or self.timeout,
        )
        self.record(res, self.identity.name)
        if check and not res.ok:
            raise self._failure(res, argv, what)
        return res

    def _failure(self, res: Result, argv: list[str], what: str) -> ScenarioFailure:
        label = what or " ".join(shlex.quote(a) for a in argv[:6])
        reason = "timed out" if res.timed_out else f"exit {res.rc}"
        return ScenarioFailure(
            f"[{self.alias}] {label}: {reason}: {_tail(res.err or res.out)}"
        )

    def __call__(
        self, *args: str, check: bool = True, what: str = "", **kwargs
    ) -> Result:
        argv = ["git", *args]
        env = dict(kwargs.pop("env", None) or {})
        trace = None
        if NETWORK_COMMANDS.intersection(args) and "GIT_TRACE_CURL" not in env:
            # Keep the HTTP exchange of a command that fails or hangs: its
            # own output rarely says where it stopped.
            trace = self.ws.fresh("trace-auto") + ".log"
            env.update(GIT_TRACE_CURL=self.ws.path(trace), GIT_TRACE_CURL_NO_DATA="1")
        res = self.sh(argv, env=env, check=False, **kwargs)
        if trace and res.ok:
            self.ws.host(trace).unlink(missing_ok=True)
        if check and not res.ok:
            raise self._failure(res, argv, what)
        return res

    # -- common operations ------------------------------------------------

    def fsck_report(self, repo: str) -> tuple[int, list[str]]:
        """Exit status and complaints of `git fsck --strict`."""
        res = self(
            "-C",
            repo,
            "fsck",
            "--strict",
            "--no-dangling",
            "--no-progress",
            check=False,
        )
        complaints = [
            line
            for line in (res.out + res.err).splitlines()
            if line.strip() and not line.startswith(("Checking ", "notice:"))
        ]
        return res.rc, complaints

    def fsck(self, repo: str, known: list[str] | None = None) -> None:
        """Fail unless `git fsck --strict` is clean.

        `known` lists complaints the source repository itself has (old
        public histories are not all strict-clean); anything else fails.
        """
        rc, complaints = self.fsck_report(repo)
        new = [line for line in complaints if line not in (known or [])]
        if new or (rc != 0 and not complaints):
            raise ScenarioFailure(
                f"[{self.alias}] git fsck --strict on {repo}: exit {rc}: "
                + _tail("\n".join(new))
            )

    def clone(
        self, url: str, dest: str, *opts: str, fsck: bool = True, **kwargs
    ) -> str:
        """Clone into the workspace; every clone is checked with fsck."""
        path = self.ws.path(dest)
        self(
            "clone",
            "--quiet",
            *opts,
            url,
            path,
            what=f"git clone {' '.join(opts)}",
            **kwargs,
        )
        if fsck:
            self.fsck(path)
        return path

    def ls_remote(self, url: str, *patterns: str) -> dict[str, str]:
        res = self("ls-remote", url, *patterns, what="git ls-remote")
        refs = {}
        for line in res.out.splitlines():
            oid, _, name = line.partition("\t")
            if name:
                refs[name] = oid
        return refs

    def refs(self, repo: str, *patterns: str) -> dict[str, str]:
        res = self(
            "-C", repo, "for-each-ref", "--format=%(refname) %(objectname)", *patterns
        )
        return dict(line.split(" ", 1) for line in res.out.splitlines())

    def rev_parse(self, repo: str, rev: str) -> str:
        return self("-C", repo, "rev-parse", "--verify", rev).out.strip()

    def objects(self, repo: str, revs: list[str] | None = None) -> set[str]:
        """IDs of every object reachable from `revs` (default: every ref).

        A rev starting with "^" excludes what is reachable from it.
        """
        base = ["-C", repo, "rev-list", "--objects", "--no-object-names"]
        if revs is None:
            return set(self(*base, "--all").out.split())
        res = self(*base, "--stdin", input=("\n".join(revs) + "\n").encode())
        return set(res.out.split())

    def count_objects(self, repo: str) -> int:
        """Objects stored in the repository, reachable or not."""
        out = self("-C", repo, "count-objects", "-v").out
        fields = dict(line.split(": ", 1) for line in out.splitlines())
        return int(fields["count"]) + int(fields["in-pack"])

    def commit_file(self, repo: str, path: str, content: str, message: str) -> str:
        host = self.container.host_path(f"{repo}/{path}")
        host.parent.mkdir(parents=True, exist_ok=True)
        host.write_text(content)
        self("-C", repo, "add", "--", path)
        self("-C", repo, "commit", "--quiet", "-m", message)
        return self.rev_parse(repo, "HEAD")

    def traced(self, kind: str) -> tuple[dict[str, str], Callable[[], str]]:
        """Environment that traces `kind` (curl|packet) and a reader for it."""
        rel = self.ws.fresh(f"trace-{kind}") + ".log"
        var = {"curl": "GIT_TRACE_CURL", "packet": "GIT_TRACE_PACKET"}[kind]
        env = {var: self.ws.path(rel), "GIT_TRACE_CURL_NO_DATA": "1"}

        def read() -> str:
            host = self.ws.host(rel)
            return host.read_text(errors="replace") if host.exists() else ""

        return env, read

    # -- raw HTTP -----------------------------------------------------------

    def curl(
        self,
        url: str,
        *,
        method: str = "GET",
        headers: list[str] | None = None,
        data: str | None = None,
        http: str | None = None,
        max_time: int = 120,
    ) -> HttpResponse:
        """One HTTP request from inside the client container.

        `data` is a container path whose bytes are the request body.
        """
        stem = self.ws.fresh("curl")
        lines = list(self.scheme.curl_config(self.identity))
        lines += [f"header = {_curl_quote(h)}" for h in (headers or [])]
        if self.has_ca:
            lines.append(f"cacert = {_curl_quote(CA_PATH)}")
        config = self.ws.write(f"{stem}.cfg", "\n".join(lines) + "\n", 0o600)
        argv = [
            "curl",
            "--silent",
            "--show-error",
            "--config",
            config,
            "--request",
            method,
            "--max-time",
            str(max_time),
            "--output",
            self.ws.path(f"{stem}.body"),
            "--dump-header",
            self.ws.path(f"{stem}.hdr"),
            "--write-out",
            "%{http_code} %{http_version}",
        ]
        if http:
            argv.append({"1.1": "--http1.1", "2": "--http2"}[http])
        if data:
            argv += ["--data-binary", f"@{data}"]
        argv.append(url)
        res = self.sh(argv, check=False, timeout=max_time + 30)
        code, _, version = res.out.strip().partition(" ")
        body_path, hdr_path = self.ws.host(f"{stem}.body"), self.ws.host(f"{stem}.hdr")
        return HttpResponse(
            status=int(code) if code.isdigit() else 0,
            version=version,
            headers=(
                parse_header_blocks(hdr_path.read_bytes()) if hdr_path.exists() else []
            ),
            body=body_path.read_bytes() if body_path.exists() else b"",
            curl_rc=res.rc,
            curl_err=res.err,
        )


def _tail(text: str, limit: int = 1500) -> str:
    text = text.strip()
    return text if len(text) <= limit else "..." + text[-limit:]
