# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""Fixtures and helpers shared by the git scenarios."""

from __future__ import annotations

import dataclasses

from ..corpus import BASELINE, build, materialize
from .. import pktline
from ..errors import HarnessError
from ..gitclient import Git, HttpResponse
from ..oracle import PUSH_ALL, Snapshot, advertised, ref_differences, snapshot
from ..registry import Context, fixture
from ..runner import Repo

# A branch of the baseline corpus that is not the default branch.
SIDE_BRANCH = "user/name/topic"

LFS_FILTER = """\
[filter "lfs"]
	clean = git-lfs clean -- %f
	smudge = git-lfs smudge -- %f
	process = git-lfs filter-process
	required = true
"""


def empty_repo(ctx: Context, role: str) -> Repo:
    """A new repository, confirmed empty from an independent client."""
    repo = ctx.new_repo(role)
    refs = advertised(ctx.peer.ls_remote(repo.url))
    if refs:
        raise HarnessError(
            f"repository {repo.name} is not empty ({len(refs)} refs); the "
            "harness needs empty repositories to start from"
        )
    return repo


@dataclasses.dataclass
class Seed:
    """A repository holding the baseline corpus, and what the source held."""

    repo: Repo
    snap: Snapshot
    main: str
    main_commits: int
    main_objects: set[str]
    main_without_blobs: set[str]
    side: str
    side_objects: set[str]


@fixture("seed")
def seed(ctx: Context) -> Seed:
    git = ctx.git
    repo = empty_repo(ctx, "seed")
    source = materialize(git, build(BASELINE), "source")
    snap = snapshot(git, source)
    git("-C", source, "remote", "add", "origin", repo.url)
    git(
        "-C",
        source,
        "push",
        "--quiet",
        "origin",
        *PUSH_ALL,
        what="git push of the seed corpus",
    )
    problems = ref_differences(snap.refs, advertised(ctx.peer.ls_remote(repo.url)))
    ctx.check(
        not problems,
        "the seed push succeeded but the server shows: " + "; ".join(problems),
    )
    main = snap.refs[f"refs/heads/{ctx.target.default_branch}"]
    side = snap.refs[f"refs/heads/{SIDE_BRANCH}"]
    count = git("-C", source, "rev-list", "--count", main).out.strip()
    no_blobs = git(
        "-C",
        source,
        "rev-list",
        "--objects",
        "--no-object-names",
        "--filter=blob:none",
        main,
    ).out.split()
    return Seed(
        repo=repo,
        snap=snap,
        main=main,
        main_commits=int(count),
        main_objects=git.objects(source, [main]),
        main_without_blobs=set(no_blobs),
        side=side,
        side_objects=git.objects(source, [side]),
    )


@dataclasses.dataclass
class Scratch:
    """A shared repository scenarios push uniquely named refs to."""

    repo: Repo
    base: str


@fixture("scratch")
def scratch(ctx: Context) -> Scratch:
    git = ctx.git
    repo = empty_repo(ctx, "scratch")
    path = git.ws.path("init")
    git("init", "--quiet", path)
    base = git.commit_file(path, "README", "scratch repository\n", "Initial commit")
    branch = ctx.target.default_branch
    git(
        "-C",
        path,
        "push",
        "--quiet",
        repo.url,
        f"HEAD:refs/heads/{branch}",
        what="initial push to the scratch repository",
    )
    ctx.equal(
        server_ref(ctx, repo.url, f"refs/heads/{branch}"),
        base,
        "scratch default branch",
    )
    return Scratch(repo, base)


def server_ref(ctx: Context, url: str, ref: str) -> str | None:
    """Where the server says `ref` points, asked from the peer environment."""
    return ctx.peer.ls_remote(url, ref).get(ref)


@fixture("bulk")
def bulk(ctx: Context) -> Scratch:
    """Like the scratch repository, for scenarios that push a lot of data."""
    return scratch(ctx)


def working_clone(
    ctx: Context, git: Git | None = None, name: str = "work", repo: Repo | None = None
) -> tuple[str, str]:
    """A clone of the scratch repository on a new branch with one commit.

    Only the default branch is cloned: the repository is shared, and what
    other scenarios pushed is not this one's business.
    """
    git = git or ctx.git
    repo = repo or ctx.fixture("scratch").repo
    path = git.clone(
        repo.url,
        name,
        "--single-branch",
        "--no-tags",
        "--branch",
        ctx.target.default_branch,
    )
    branch = ctx.unique("b")
    git("-C", path, "checkout", "--quiet", "-b", branch)
    git.commit_file(
        path, f"{branch}.txt", f"{branch} in {ctx.name}\n", f"{branch}: first commit"
    )
    return path, branch


def push(git: Git, path: str, *refspecs: str, **kwargs):
    return git("-C", path, "push", "--quiet", "origin", *refspecs, **kwargs)


def expect_on_server(ctx: Context, url: str, ref: str, source: str, oid: str) -> None:
    """Prove the server holds `ref` at `oid` with everything `source` has behind it."""
    ctx.equal(server_ref(ctx, url, ref), oid, f"{ref} on the server")
    peer = ctx.peer
    copy = peer.ws.path(peer.ws.fresh("verify") + ".git")
    peer("init", "--quiet", "--bare", copy)
    peer(
        "-C",
        copy,
        "fetch",
        "--quiet",
        "--no-tags",
        url,
        f"+{ref}:{ref}",
        what=f"git fetch {ref}",
    )
    peer.fsck(copy)
    ctx.equal(peer.rev_parse(copy, ref), oid, f"{ref} in a fresh fetch")
    want, got = ctx.git.objects(source, [oid]), peer.objects(copy, [oid])
    ctx.check(
        want == got,
        f"a fresh fetch of {ref} differs from what was pushed: "
        f"{len(want - got)} object(s) missing, {len(got - want)} unexpected",
    )


def worktree_problems(git: Git, path: str) -> list[str]:
    """Regular files whose content differs from HEAD (plain file names only)."""
    listing = git("-C", path, "ls-tree", "-r", "HEAD").out.splitlines()
    want = {}
    for line in listing:
        meta, _, name = line.partition("\t")
        mode, kind, oid = meta.split()
        if kind == "blob" and mode in ("100644", "100755"):
            want[name] = oid
    names = sorted(want)
    res = git(
        "-C",
        path,
        "hash-object",
        "--no-filters",
        "--stdin-paths",
        input=("\n".join(names) + "\n").encode(),
        check=False,
    )
    if not res.ok:
        return [f"cannot hash the working tree: {res.err.strip()[-300:]}"]
    got = dict(zip(names, res.out.split()))
    return [
        f"{name} differs from HEAD" for name in names if got.get(name) != want[name]
    ]


def remote_tracking(refs: dict[str, str]) -> dict[str, str]:
    """A clone's remote-tracking branches and tags, named as on the server."""
    out = {}
    for ref, oid in refs.items():
        if ref.startswith("refs/remotes/origin/") and ref != "refs/remotes/origin/HEAD":
            out["refs/heads/" + ref[len("refs/remotes/origin/") :]] = oid
        elif ref.startswith("refs/tags/"):
            out[ref] = oid
    return out


def raw_push(
    git: Git,
    url: str,
    path: str,
    old: str,
    new: str,
    ref: str,
    have: str,
    headers: list[str] | None = None,
) -> HttpResponse:
    """Send one ref update by hand, bypassing the client's own checks.

    The pack holds what `new` has and `have` lacks. Parse the answer with
    `pktline.report_status`.
    """
    stem = git.ws.fresh("rawpush")
    command = git.ws.write(f"{stem}.cmd", pktline.receive_pack_request(old, new, ref))
    revs = git.ws.write(f"{stem}.revs", f"{new}\n^{have}\n")
    body = git.ws.path(f"{stem}.body")
    git.sh(
        [
            "sh",
            "-c",
            f"git -C '{path}' pack-objects --stdout --revs < '{revs}' > '{body}.pack' 2>/dev/null"
            f" && cat '{command}' '{body}.pack' > '{body}'",
        ],
        what="building a push request",
    )
    return git.curl(
        url + "/git-receive-pack",
        method="POST",
        headers=[
            "Content-Type: application/x-git-receive-pack-request",
            "Accept: application/x-git-receive-pack-result",
            *(headers or []),
        ],
        data=body,
    )
