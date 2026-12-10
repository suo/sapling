# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""The round-trip oracle.

A client saying a push or clone succeeded proves nothing. The oracle pushes
a repository, fetches it into a different client environment with no shared
state, and compares every ref and every reachable object ID with the
source. Object IDs are content hashes and the copy is fsck'd, so equal sets
mean equal content.
"""

from __future__ import annotations

import dataclasses

from .corpus import Corpus
from .gitclient import Git
from .registry import Context
from .runner import Repo

PUSH_ALL = ("refs/heads/*:refs/heads/*", "refs/tags/*:refs/tags/*")


@dataclasses.dataclass
class Snapshot:
    refs: dict[str, str]
    objects: set[str]


def snapshot(git: Git, repo: str) -> Snapshot:
    refs = git.refs(repo, "refs/heads", "refs/tags")
    oids = sorted(set(refs.values()))
    # A tag of a tree or blob is itself an object the listing must show.
    return Snapshot(refs, (git.objects(repo, oids) | set(oids)) if refs else set())


def advertised(listing: dict[str, str], prefix: str = "") -> dict[str, str]:
    """Branch and tag refs of an ls-remote listing, without peeled entries."""
    return {
        ref: oid
        for ref, oid in listing.items()
        if ref.startswith((f"refs/heads/{prefix}", f"refs/tags/{prefix}"))
        and not ref.endswith("^{}")
    }


def _some(items, limit: int = 8) -> str:
    items = sorted(items)
    more = f" (+{len(items) - limit} more)" if len(items) > limit else ""
    return ", ".join(items[:limit]) + more


def ref_differences(want: dict[str, str], got: dict[str, str]) -> list[str]:
    out = []
    missing = set(want) - set(got)
    extra = set(got) - set(want)
    moved = {r for r in set(want) & set(got) if want[r] != got[r]}
    if missing:
        out.append(f"{len(missing)} ref(s) missing: {_some(missing)}")
    if extra:
        out.append(f"{len(extra)} unexpected ref(s): {_some(extra)}")
    if moved:
        detail = [f"{r} is {got[r][:12]}, expected {want[r][:12]}" for r in moved]
        out.append(f"{len(moved)} ref(s) point elsewhere: {_some(detail)}")
    return out


def differences(want: Snapshot, got: Snapshot) -> list[str]:
    out = ref_differences(want.refs, got.refs)
    missing = want.objects - got.objects
    extra = got.objects - want.objects
    if missing:
        out.append(f"{len(missing)} object(s) missing: {_some(missing)}")
    if extra:
        out.append(f"{len(extra)} unexpected object(s): {_some(extra)}")
    return out


def lfs_oids_present(git: Git, repo: str, oids: list[str]) -> list[str]:
    """Problems with the LFS objects a repository should hold locally."""
    gitdir = git("-C", repo, "rev-parse", "--absolute-git-dir").out.strip()
    problems = []
    for oid in oids:
        path = f"{gitdir}/lfs/objects/{oid[:2]}/{oid[2:4]}/{oid}"
        res = git.sh(["sha256sum", path], check=False)
        if not res.ok:
            problems.append(f"LFS object {oid[:12]} was not downloaded")
        elif res.out.split()[0] != oid:
            problems.append(f"LFS object {oid[:12]} has the wrong content")
    return problems


def roundtrip(
    ctx: Context, corpus: Corpus, source: str, repo: Repo, prefix: str = ""
) -> None:
    """Push `source` to `repo` and prove the server now holds exactly it.

    With no `prefix` the repository must have been empty, and afterwards
    must hold the corpus refs and nothing else. With a `prefix` only refs
    under it are compared, so the repository may be shared.
    """
    git, peer = ctx.git, ctx.peer
    want = snapshot(git, source)
    # Whatever fsck says about the source, it may say about the copy.
    known = git.fsck_report(source)[1]
    ctx.check(bool(want.refs), "harness bug: the corpus has no refs")
    git("-C", source, "remote", "add", "origin", repo.url)
    if corpus.lfs_objects and repo.lfs_url:
        git("-C", source, "config", "lfs.url", repo.lfs_url)
    git(
        "-C",
        source,
        "push",
        "--quiet",
        "origin",
        *PUSH_ALL,
        what="git push of the corpus",
    )

    # What the server advertises, seen from elsewhere.
    listing = peer.ls_remote(repo.url)
    problems = ref_differences(want.refs, advertised(listing, prefix))
    if not prefix and f"refs/heads/{ctx.target.default_branch}" in want.refs:
        main = want.refs[f"refs/heads/{ctx.target.default_branch}"]
        if listing.get("HEAD") != main:
            problems.append(
                f"HEAD is {listing.get('HEAD')}, expected {ctx.target.default_branch} ({main})"
            )
    ctx.check(
        not problems,
        "after a successful push the server advertises: " + "; ".join(problems),
    )

    # What a fresh client actually receives.
    copy = peer.ws.path("copy.git")
    if prefix:
        peer("init", "--quiet", "--bare", copy)
        peer("-C", copy, "remote", "add", "origin", repo.url)
        peer(
            "-C",
            copy,
            "fetch",
            "--quiet",
            "--no-tags",
            "origin",
            f"+refs/heads/{prefix}*:refs/heads/{prefix}*",
            f"+refs/tags/{prefix}*:refs/tags/{prefix}*",
            what="git fetch of the pushed refs",
        )
    else:
        peer("clone", "--quiet", "--mirror", repo.url, copy, what="git clone --mirror")
    peer.fsck(copy, known)
    problems = differences(want, snapshot(peer, copy))
    if corpus.lfs_objects:
        if repo.lfs_url:
            peer("-C", copy, "config", "lfs.url", repo.lfs_url)
        peer("-C", copy, "lfs", "fetch", "--all", "origin", what="git lfs fetch --all")
        problems += lfs_oids_present(peer, copy, sorted(corpus.lfs_objects))
    ctx.check(
        not problems,
        "a fresh copy differs from what was pushed: " + "; ".join(problems),
    )
    ctx.note(
        f"round trip verified {len(want.refs)} refs and {len(want.objects)} objects"
    )
