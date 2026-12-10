# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""The harness inputs: one TOML file describing the deployment under test.

Everything the scenarios know about the server comes from here, so the
same scenarios run against any deployment by swapping this file.
"""

from __future__ import annotations

import dataclasses
import os
import tomllib
from pathlib import Path
from urllib.parse import urlsplit

from .errors import HarnessError

USER_ROLES = ("writer", "reader", "noaccess", "expired")


@dataclasses.dataclass
class User:
    role: str
    username: str = ""
    token: str = ""
    cert: Path | None = None
    key: Path | None = None


@dataclasses.dataclass
class Target:
    name: str
    path: Path
    description: str = ""
    # git
    git_urls: list[str] = dataclasses.field(default_factory=list)
    git_plain_http_urls: list[str] = dataclasses.field(default_factory=list)
    default_branch: str = "main"
    # lfs
    lfs_enabled: bool = False
    lfs_url: str = ""
    # sapling
    slapi_url: str = ""
    sl_repo_url: str = ""
    sl_bookmark: str = "main"
    sl_config: dict[str, dict[str, str]] = dataclasses.field(default_factory=dict)
    # client containers
    client_mounts: list[tuple[Path, str]] = dataclasses.field(default_factory=list)
    # tls / auth
    ca_file: Path | None = None
    auth_scheme: str = "none"
    sapling_auth_scheme: str = ""
    challenge: str = ""
    users: dict[str, User] = dataclasses.field(default_factory=dict)
    # repos
    repo_prefix: str = "conf"
    repo_create: str = ""
    repo_delete: str = ""
    repos_git: list[str] = dataclasses.field(default_factory=list)
    repos_sapling: list[str] = dataclasses.field(default_factory=list)
    # hooks
    disrupt: list[str] = dataclasses.field(default_factory=list)
    rolling_restart: str = ""
    server_version: str = ""
    # knobs
    recovery_timeout_s: int = 120
    max_clone_failure_fraction: float = 0.0
    concurrent_clients: int = 8
    pushes_per_client: int = 4
    identity_headers: dict[str, str] = dataclasses.field(default_factory=dict)
    open_urls: list[str] = dataclasses.field(default_factory=list)
    large_pack_mb: int = 64
    command_timeout_s: int = 900

    def git_url(self, repo: str, endpoint: int = 0) -> str:
        return self.git_urls[endpoint].replace("{repo}", repo)

    def has(self, capability: str) -> str:
        """Empty when the target provides `capability`, else what is missing."""
        kind, _, arg = capability.partition(":")
        if kind == "git":
            return "" if self.git_urls else "no [git] urls"
        if kind == "sapling":
            return "" if self.sl_repo_url else "no [sapling] slapi_url or repo_url"
        if kind == "lfs":
            return "" if self.lfs_enabled else "[lfs] is not enabled"
        if kind == "endpoints":
            n = len(self.git_urls)
            return "" if n >= int(arg) else f"needs {arg} [git] urls, target has {n}"
        if kind == "user":
            return "" if arg in self.users else f"no [users.{arg}]"
        if kind == "token-auth":
            scheme = self.sapling_auth_scheme if arg == "sapling" else self.auth_scheme
            if scheme in ("basic", "bearer"):
                return ""
            return f"the {arg or 'git'} auth scheme is {scheme!r}, not token based"
        if kind == "open-urls":
            return "" if self.open_urls else "no [security] open_urls"
        if kind == "hook":
            present = {
                "disrupt": bool(self.disrupt),
                "rolling_restart": bool(self.rolling_restart),
            }[arg]
            return "" if present else f"no [hooks] {arg}"
        if kind == "plain-http":
            return "" if self.git_plain_http_urls else "no [git] plain_http_urls"
        if kind == "https":
            https = all(u.startswith("https://") for u in self.git_urls)
            return "" if https else "[git] urls are not https"
        raise HarnessError(f"unknown capability {capability!r}")

    def origin(self, url: str) -> str:
        parts = urlsplit(url)
        return f"{parts.scheme}://{parts.netloc}"


class _Table:
    """A TOML table that reports keys nobody asked for."""

    def __init__(self, data: dict, where: str):
        self.data = dict(data)
        self.where = where

    def pop(self, key: str, default=None, kind: type | tuple = str):
        if key not in self.data:
            return default
        value = self.data.pop(key)
        if not isinstance(value, kind):
            raise HarnessError(f"{self.where}.{key}: expected {kind}, got {value!r}")
        return value

    def table(self, key: str) -> "_Table":
        return _Table(self.pop(key, {}, dict), f"{self.where}.{key}".strip("."))

    def done(self) -> None:
        if self.data:
            raise HarnessError(
                f"unknown keys in [{self.where or 'top level'}]: "
                f"{', '.join(sorted(self.data))}"
            )


def _secret(table: _Table, base: Path) -> str:
    token = table.pop("token", "")
    token_file = table.pop("token_file", "")
    token_env = table.pop("token_env", "")
    if sum(bool(x) for x in (token, token_file, token_env)) > 1:
        raise HarnessError(f"{table.where}: give one of token, token_file, token_env")
    if token_file:
        return (base / token_file).read_text().strip()
    if token_env:
        if token_env not in os.environ:
            raise HarnessError(f"{table.where}: ${token_env} is not set")
        return os.environ[token_env]
    return token


def load_target(path: Path) -> Target:
    try:
        raw = tomllib.loads(path.read_text())
    except (OSError, tomllib.TOMLDecodeError) as e:
        raise HarnessError(f"cannot read target {path}: {e}")
    base = path.parent
    top = _Table(raw, "")
    target = Target(name=top.pop("name", path.stem), path=path)
    target.description = top.pop("description", "")

    git = top.table("git")
    target.git_urls = git.pop("urls", [], list)
    target.git_plain_http_urls = git.pop("plain_http_urls", [], list)
    target.default_branch = git.pop("default_branch", "main")
    git.done()

    lfs = top.table("lfs")
    target.lfs_enabled = lfs.pop("enabled", False, bool)
    target.lfs_url = lfs.pop("url", "")
    lfs.done()

    sapling = top.table("sapling")
    target.slapi_url = sapling.pop("slapi_url", "")
    target.sl_repo_url = sapling.pop("repo_url", "")
    target.sl_bookmark = sapling.pop("default_bookmark", "main")
    target.sl_config = sapling.pop("config", {}, dict)
    sapling.done()
    if target.slapi_url and not target.sl_repo_url:
        target.sl_repo_url = f"mononoke://{urlsplit(target.slapi_url).netloc}/{{repo}}"

    clients = top.table("clients")
    for mount in clients.pop("mounts", [], list):
        host, sep, inside = str(mount).partition(":")
        if not (sep and inside.startswith("/")):
            raise HarnessError(
                f"[clients] mounts: expected HOSTDIR:/path, got {mount!r}"
            )
        target.client_mounts.append(((base / host).resolve(), inside))
    clients.done()

    tls = top.table("tls")
    ca_file = tls.pop("ca_file", "")
    target.ca_file = (base / ca_file) if ca_file else None
    tls.done()

    auth = top.table("auth")
    target.auth_scheme = auth.pop("scheme", "none")
    target.sapling_auth_scheme = auth.pop("sapling_scheme", "") or target.auth_scheme
    target.challenge = auth.pop("challenge", "")
    auth.done()

    users = top.table("users")
    for role in list(users.data):
        if role not in USER_ROLES:
            raise HarnessError(
                f"[users.{role}]: unknown role; roles are {', '.join(USER_ROLES)}"
            )
        table = users.table(role)
        user = User(role=role, username=table.pop("username", role))
        user.token = _secret(table, base)
        cert, key = table.pop("cert", ""), table.pop("key", "")
        user.cert = (base / cert) if cert else None
        user.key = (base / key) if key else None
        table.done()
        target.users[role] = user
    users.done()

    repos = top.table("repos")
    target.repo_prefix = repos.pop("prefix", "conf")
    target.repo_create = repos.pop("create", "")
    target.repo_delete = repos.pop("delete", "")
    target.repos_git = repos.pop("git", [], list)
    target.repos_sapling = repos.pop("sapling", [], list)
    repos.done()

    hooks = top.table("hooks")
    disrupt = hooks.pop("disrupt", [], (list, str))
    target.disrupt = [disrupt] if isinstance(disrupt, str) else disrupt
    target.rolling_restart = hooks.pop("rolling_restart", "")
    target.server_version = hooks.pop("server_version", "")
    hooks.done()

    res = top.table("resilience")
    target.recovery_timeout_s = res.pop("recovery_timeout_s", 120, int)
    target.max_clone_failure_fraction = float(
        res.pop("max_clone_failure_fraction", 0.0, (int, float))
    )
    target.concurrent_clients = res.pop("concurrent_clients", 8, int)
    target.pushes_per_client = res.pop("pushes_per_client", 4, int)
    res.done()

    sec = top.table("security")
    target.identity_headers = sec.pop("identity_headers", {}, dict)
    target.open_urls = sec.pop("open_urls", [], list)
    sec.done()

    limits = top.table("limits")
    target.large_pack_mb = limits.pop("large_pack_mb", 64, int)
    target.command_timeout_s = limits.pop("command_timeout_s", 900, int)
    limits.done()
    top.done()

    _validate(target)
    return target


def _validate(target: Target) -> None:
    if not target.git_urls and not target.sl_repo_url:
        raise HarnessError("target has neither [git] urls nor a [sapling] endpoint")
    for url in target.git_urls + target.git_plain_http_urls:
        if "{repo}" not in url:
            raise HarnessError(f"git url {url!r} has no {{repo}} placeholder")
    if target.sl_repo_url and "{repo}" not in target.sl_repo_url:
        raise HarnessError("[sapling] repo_url has no {repo} placeholder")
    if target.lfs_url and "{repo}" not in target.lfs_url:
        raise HarnessError("[lfs] url has no {repo} placeholder")
    if target.ca_file and not target.ca_file.is_file():
        raise HarnessError(f"[tls] ca_file {target.ca_file} does not exist")
    for scheme in {target.auth_scheme, target.sapling_auth_scheme}:
        from .auth import SCHEMES

        if scheme not in SCHEMES:
            raise HarnessError(
                f"[auth] scheme {scheme!r} is not one of {', '.join(sorted(SCHEMES))}"
            )
    if target.auth_scheme != "none" and "writer" not in target.users:
        raise HarnessError("[users.writer] is required when auth is enabled")
    for user in target.users.values():
        for path in (user.cert, user.key):
            if path and not path.is_file():
                raise HarnessError(f"[users.{user.role}]: {path} does not exist")
    if len(target.disrupt) not in (0, 1, len(target.git_urls) or 1):
        raise HarnessError("[hooks] disrupt needs one command, or one per [git] url")
    if not 0.0 <= target.max_clone_failure_fraction <= 1.0:
        raise HarnessError("[resilience] max_clone_failure_fraction must be in 0..1")
