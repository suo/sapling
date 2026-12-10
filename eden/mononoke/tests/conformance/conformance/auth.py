# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""Pluggable client authentication.

A scheme turns an identity into client configuration for git, curl and
Sapling. Scenarios never mention a scheme: they pick an identity, and the
target's `[auth] scheme` decides how it is presented. Add a scheme by
subclassing `Scheme` and registering it in `SCHEMES`.
"""

from __future__ import annotations

import base64
import dataclasses
import json
from urllib.parse import quote, urlsplit


@dataclasses.dataclass(frozen=True)
class Identity:
    """Who a client claims to be. Paths are as seen inside the container."""

    name: str
    username: str = ""
    token: str = ""
    cert: str = ""
    key: str = ""

    @property
    def anonymous(self) -> bool:
        return not (self.token or self.cert)


ANONYMOUS = Identity("anonymous")


class Scheme:
    name = ""
    token_based = False

    def git_config(self, ident: Identity, origins: list[str]) -> str:
        """Extra ~/.gitconfig content."""
        return ""

    def git_credentials(self, ident: Identity, origins: list[str]) -> str:
        """Content of ~/.git-credentials, or empty for none."""
        return ""

    def curl_config(self, ident: Identity) -> list[str]:
        """Lines for a `curl --config` file."""
        return []

    def sapling_config(self, ident: Identity) -> dict[str, dict[str, str]]:
        return {}


class NoAuth(Scheme):
    name = "none"


class BasicAuth(Scheme):
    """HTTP Basic with the token as password, sent after a 401 challenge."""

    name = "basic"
    token_based = True

    def git_config(self, ident, origins):
        if ident.anonymous:
            return ""
        return "[credential]\n\thelper = store\n"

    def git_credentials(self, ident, origins):
        if ident.anonymous:
            return ""
        lines = []
        for origin in origins:
            parts = urlsplit(origin)
            user = quote(ident.username, safe="")
            token = quote(ident.token, safe="")
            lines.append(f"{parts.scheme}://{user}:{token}@{parts.netloc}\n")
        return "".join(lines)

    def curl_config(self, ident):
        if ident.anonymous:
            return []
        return [f"user = {_curl_quote(ident.username + ':' + ident.token)}"]

    def sapling_config(self, ident):
        if ident.anonymous:
            return {}
        raw = f"{ident.username}:{ident.token}".encode()
        value = "Basic " + base64.b64encode(raw).decode()
        return {"edenapi": {"headers": json.dumps({"Authorization": value})}}


class BearerAuth(Scheme):
    """The token in an `Authorization: Bearer` header on every request."""

    name = "bearer"
    token_based = True

    def git_config(self, ident, origins):
        if ident.anonymous:
            return ""
        return "".join(
            f'[http "{origin}/"]\n\textraHeader = Authorization: Bearer {ident.token}\n'
            for origin in origins
        )

    def curl_config(self, ident):
        if ident.anonymous:
            return []
        return [f"header = {_curl_quote('Authorization: Bearer ' + ident.token)}"]

    def sapling_config(self, ident):
        if ident.anonymous:
            return {}
        value = "Bearer " + ident.token
        return {"edenapi": {"headers": json.dumps({"Authorization": value})}}


class MtlsAuth(Scheme):
    """A TLS client certificate."""

    name = "mtls"

    def git_config(self, ident, origins):
        if ident.anonymous:
            return ""
        return "".join(
            f'[http "{origin}/"]\n\tsslCert = {ident.cert}\n\tsslKey = {ident.key}\n'
            for origin in origins
        )

    def curl_config(self, ident):
        if ident.anonymous:
            return []
        return [f"cert = {_curl_quote(ident.cert)}", f"key = {_curl_quote(ident.key)}"]

    def sapling_config(self, ident):
        if ident.anonymous:
            return {}
        return {
            "auth": {
                "conformance.prefix": "*",
                "conformance.schemes": "https mononoke",
                "conformance.cert": ident.cert,
                "conformance.key": ident.key,
                "conformance.priority": "1000",
            }
        }


SCHEMES: dict[str, Scheme] = {
    s.name: s for s in (NoAuth(), BasicAuth(), BearerAuth(), MtlsAuth())
}


def _curl_quote(value: str) -> str:
    return '"' + value.replace("\\", "\\\\").replace('"', '\\"') + '"'


def secret_strings(ident: Identity) -> list[str]:
    """Every form in which this identity's secret can show up in output."""
    if not ident.token:
        return []
    raw = f"{ident.username}:{ident.token}".encode()
    return [
        ident.token,
        quote(ident.token, safe=""),
        base64.b64encode(raw).decode(),
    ]
