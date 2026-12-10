# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""The Sapling client (`sl`) against a Mononoke SLAPI endpoint."""

from __future__ import annotations

import shlex
from typing import TYPE_CHECKING

from .auth import SCHEMES, Identity
from .errors import ScenarioFailure
from .gitclient import CA_PATH, Git, HttpResponse, Workspace, _tail
from .podman import Result

if TYPE_CHECKING:
    from .registry import Context
    from .runner import ClientEnv, Repo

# What a stock client needs to talk to Mononoke over SLAPI only. The same
# settings `monolode` generates for local deployments: pushes, bookmark
# moves and lookups go over SLAPI, and the legacy wire protocol is never
# connected.
BASE_CONFIG = {
    "ui": {
        "username": "Conformance Tester <conformance@example.com>",
        "interactive": "false",
    },
    "remotenames": {"forceto": "true"},
    "push": {"edenapi": "true"},
    "experimental": {
        "mononokepeer-lazy-connect": "true",
        "slapi-bookmark-push": "true",
        "edenapi-push-merges": "true",
    },
    "treemanifest": {"pullprefetchrevs": ""},
    "commitcloud": {"automigrate": "false"},
    # A `mononoke://` path makes the client look for an [auth] group before
    # it does anything, and abort when none matches. With token login there
    # is no certificate to name, so this group matches and names none.
    "auth": {
        "conformance.prefix": "*",
        "conformance.schemes": "https mononoke",
    },
}


def render_config(sections: dict[str, dict[str, str]]) -> str:
    out = []
    for section, values in sections.items():
        out.append(f"[{section}]")
        out += [f"{key} = {value}" for key, value in values.items()]
        out.append("")
    return "\n".join(out)


def merge(*layers: dict[str, dict[str, str]]) -> dict[str, dict[str, str]]:
    merged: dict[str, dict[str, str]] = {}
    for layer in layers:
        for section, values in layer.items():
            merged.setdefault(section, {}).update(values)
    return merged


class Sl:
    """`sl` in one client container, acting as one identity."""

    def __init__(
        self,
        ctx: "Context",
        container,
        alias: str,
        ws: Workspace,
        identity: Identity,
        overrides: dict[str, dict[str, str]] | None = None,
    ):
        self.ctx = ctx
        self.container = container
        self.alias = alias
        self.ws = ws
        self.identity = identity
        self.overrides = overrides or {}
        self.scheme = SCHEMES[ctx.target.sapling_auth_scheme]
        self._home: str | None = None

    @classmethod
    def create(cls, ctx: "Context", env: "ClientEnv", peer: bool) -> "Sl":
        other = ctx.run.peer_env(env) if peer else env
        second = peer and other is env
        container = ctx.run.container(other, peer=second)
        return cls(
            ctx,
            container,
            other.alias + ("(peer)" if second else ""),
            ctx.workspace(container),
            ctx.run.identity("writer"),
        )

    def as_user(self, who: str) -> "Sl":
        return Sl(
            self.ctx,
            self.container,
            self.alias,
            self.ws,
            self.ctx.run.identity(who),
            self.overrides,
        )

    def with_config(self, overrides: dict[str, dict[str, str]]) -> "Sl":
        """The same client and identity with some settings changed."""
        return Sl(
            self.ctx,
            self.container,
            self.alias,
            self.ws,
            self.identity,
            merge(self.overrides, overrides),
        )

    def config(self) -> dict[str, dict[str, str]]:
        target = self.ctx.target
        home = self.home_dir()
        sections = merge(
            BASE_CONFIG,
            {
                "edenapi": {"url": target.slapi_url} if target.slapi_url else {},
                "remotefilelog": {"cachepath": f"{home}/cache"},
                "remotenames": {"selectivepulldefault": target.sl_bookmark},
            },
            {"web": {"cacerts": CA_PATH}} if target.ca_file else {},
            self.scheme.sapling_config(self.identity),
            target.sl_config,
            self.overrides,
        )
        return sections

    def home_dir(self) -> str:
        if self._home is None:
            self._home = self.ws.path(self.ws.fresh(f"slhome-{self.identity.name}"))
        return self._home

    @property
    def home(self) -> str:
        home = self.home_dir()
        rel = home[len(self.ws.root) + 1 :]
        if not self.ws.host(rel, "sapling.conf").exists():
            self.ws.write(f"{rel}/sapling.conf", render_config(self.config()), 0o600)
        return home

    def env(self) -> dict[str, str]:
        home = self.home
        return {
            "HOME": home,
            # Only this file: no system or user configuration leaks in.
            "SL_CONFIG_PATH": f"{home}/sapling.conf",
            "HGPLAIN": "1",
            "LC_ALL": "C.UTF-8",
            "TZ": "UTC",
        }

    def sh(
        self,
        argv: list[str],
        *,
        cwd: str | None = None,
        check: bool = True,
        timeout: int | None = None,
        what: str = "",
    ) -> Result:
        res = self.container.exec(
            argv,
            cwd=cwd or self.ws.root,
            env=self.env(),
            timeout=timeout or self.ctx.target.command_timeout_s,
        )
        self.ctx.record(res, self.identity.name)
        if check and not res.ok:
            label = what or " ".join(shlex.quote(a) for a in argv[:6])
            reason = "timed out" if res.timed_out else f"exit {res.rc}"
            raise ScenarioFailure(
                f"[{self.alias}] {label}: {reason}: {_tail(res.err or res.out)}"
            )
        return res

    def __call__(self, *args: str, **kwargs) -> Result:
        return self.sh(["sl", *args], **kwargs)

    # -- common operations ------------------------------------------------

    def clone(
        self, repo: "Repo", dest: str, *opts: str, check: bool = True
    ) -> str | None:
        """Clone into the workspace as a plain on-disk checkout."""
        path = self.ws.path(dest)
        res = self("clone", *opts, repo.sl_url, path, check=check, what="sl clone")
        if not res.ok:
            return None
        self.require_plain_checkout(path)
        return path

    def require_plain_checkout(self, path: str) -> None:
        """The checkout must be ordinary files, not a virtual filesystem."""
        host = self.container.host_path(path)
        requires = (host / ".sl" / "requires").read_text().split()
        if "eden" in requires or (host / ".eden").exists():
            raise ScenarioFailure(
                f"[{self.alias}] {path} is an EdenFS checkout; "
                "these scenarios cover plain checkouts only"
            )

    def node(self, path: str, rev: str) -> str:
        return self("log", "-r", rev, "-T", "{node}", cwd=path).out.strip()

    def desc(self, path: str, rev: str) -> str:
        return self("log", "-r", rev, "-T", "{desc|firstline}", cwd=path).out.strip()

    def resolves(self, path: str, rev: str) -> bool:
        return self("log", "-r", rev, "-T", "{node}", cwd=path, check=False).ok

    def commit_file(self, path: str, name: str, content: str, message: str) -> str:
        host = self.container.host_path(f"{path}/{name}")
        host.parent.mkdir(parents=True, exist_ok=True)
        host.write_text(content)
        self("add", name, cwd=path)
        self("commit", "-m", message, cwd=path)
        return self.node(path, ".")

    def read(self, path: str, name: str) -> str | None:
        host = self.container.host_path(f"{path}/{name}")
        return host.read_text() if host.is_file() else None

    def curl(self, url: str, **kwargs) -> HttpResponse:
        """One raw HTTP request from this client's environment and identity."""
        http = Git(
            self.container,
            self.alias,
            self.ws,
            self.scheme,
            self.identity,
            origins=[],
            has_ca=self.ctx.target.ca_file is not None,
            record=self.ctx.record,
            timeout=self.ctx.target.command_timeout_s,
            resolve_identity=self.ctx.run.identity,
        )
        return http.curl(url, **kwargs)
