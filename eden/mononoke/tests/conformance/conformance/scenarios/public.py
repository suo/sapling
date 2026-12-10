# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""Round trips of public repositories pinned by object ID (optional)."""

from __future__ import annotations

import re
import tomllib
from pathlib import Path

from ..corpus import Corpus
from ..errors import HarnessError
from ..oracle import roundtrip
from ..registry import Context, scenario
from .common import empty_repo

PUBLIC_CA_BUNDLE = "/etc/ssl/certs/ca-certificates.crt"


def register(path: Path, proxy: str | None) -> None:
    """Add one scenario per repository listed in `path`."""
    try:
        entries = tomllib.loads(path.read_text()).get("repository", [])
    except (OSError, tomllib.TOMLDecodeError) as e:
        raise HarnessError(f"cannot read public corpus {path}: {e}")
    for entry in entries:
        name, url, refs = entry.get("name"), entry.get("url"), entry.get("refs")
        if not (name and url and refs) or not re.fullmatch(r"[A-Za-z0-9_-]+", name):
            raise HarnessError(
                f"{path}: each repository needs a plain name, a url and refs"
            )
        for ref, oid in refs.items():
            if not ref.startswith(("refs/heads/", "refs/tags/")) or not re.fullmatch(
                r"[0-9a-f]{40}", oid
            ):
                raise HarnessError(f"{path}: {name}: bad pin {ref} = {oid}")
        _register(name, url, dict(refs), proxy)


def _register(name: str, url: str, refs: dict[str, str], proxy: str | None) -> None:
    def run(ctx: Context):
        git = ctx.git
        source = git.ws.path("public")
        git("init", "--quiet", source)
        # The public host is not the target: use the system CA bundle, and
        # the proxy only for this download.
        via = ["-c", f"http.sslCAInfo={PUBLIC_CA_BUNDLE}"]
        if proxy:
            via += ["-c", f"http.proxy={proxy}"]
        git(
            "-C",
            source,
            *via,
            "fetch",
            "--quiet",
            "--no-tags",
            url,
            *sorted(set(refs.values())),
            timeout=4 * 3600,
            what=f"download of {url}",
        )
        for ref, oid in refs.items():
            git("-C", source, "update-ref", ref, oid)
        git.fsck(source)
        roundtrip(ctx, Corpus(b"", "", {}, ()), source, empty_repo(ctx, "public"))

    run.__doc__ = f"Round trip of {url} at pinned objects."
    scenario(f"roundtrip.public.{name}")(run)
