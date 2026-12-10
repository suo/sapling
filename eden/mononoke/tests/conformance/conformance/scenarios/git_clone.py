# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""Fetching with stock git: clone variants, incremental fetch, protocol and
HTTP versions. Every clone is fsck'd by the client helper."""

from __future__ import annotations

import re

from ..oracle import ref_differences
from ..registry import Context, scenario
from .common import Seed, remote_tracking, working_clone, worktree_problems, push


def check_full_copy(ctx: Context, git, path: str, seed: Seed) -> None:
    """The clone holds every branch, tag and object of the seed corpus."""
    got = remote_tracking(git.refs(path))
    problems = ref_differences(seed.snap.refs, got)
    have = git.objects(path, sorted(set(got.values()))) | set(got.values())
    missing = seed.snap.objects - have
    if missing:
        problems.append(f"{len(missing)} object(s) missing")
    if have - seed.snap.objects:
        problems.append(f"{len(have - seed.snap.objects)} unexpected object(s)")
    ctx.check(not problems, "the clone differs from the source: " + "; ".join(problems))
    ctx.equal(git.rev_parse(path, "HEAD"), seed.main, "checked-out commit")
    problems = worktree_problems(git, path)
    ctx.check(not problems, "the working tree is wrong: " + "; ".join(problems[:5]))


@scenario("git.clone.full")
def clone_full(ctx: Context):
    """A full clone has every ref and object of the source."""
    seed = ctx.fixture("seed")
    path = ctx.git.clone(seed.repo.url, "clone")
    check_full_copy(ctx, ctx.git, path, seed)


@scenario("git.clone.shallow")
def clone_shallow(ctx: Context):
    """--depth truncates history; deepening and unshallowing restore it."""
    seed, git = ctx.fixture("seed"), ctx.git
    path = git.clone(seed.repo.url, "clone", "--depth=3")

    def commits() -> int:
        return int(git("-C", path, "rev-list", "--count", "HEAD").out)

    def shallow() -> str:
        return git("-C", path, "rev-parse", "--is-shallow-repository").out.strip()

    ctx.equal(git.rev_parse(path, "HEAD"), seed.main, "shallow clone HEAD")
    ctx.equal(commits(), 3, "commits in a --depth=3 clone")
    ctx.equal(shallow(), "true", "is-shallow-repository")
    git("-C", path, "fetch", "--quiet", "--deepen=2", "origin")
    ctx.equal(commits(), 5, "commits after --deepen=2")
    git.fsck(path)
    git("-C", path, "fetch", "--quiet", "--unshallow", "origin")
    ctx.equal(shallow(), "false", "is-shallow-repository after --unshallow")
    ctx.equal(commits(), seed.main_commits, "commits after --unshallow")
    ctx.equal(
        git.objects(path, [seed.main]), seed.main_objects, "objects after --unshallow"
    )
    git.fsck(path)


@scenario("git.clone.partial")
def clone_partial(ctx: Context):
    """--filter=blob:none omits blobs, which are then fetched on demand."""
    seed, git = ctx.fixture("seed"), ctx.git
    path = git.clone(seed.repo.url, "clone", "--filter=blob:none", "--no-checkout")
    listing = git("-C", path, "rev-list", "--objects", "--missing=print", "HEAD").out
    missing = {line[1:] for line in listing.splitlines() if line.startswith("?")}
    present = {
        line.split()[0] for line in listing.splitlines() if not line.startswith("?")
    }
    blobs = seed.main_objects - seed.main_without_blobs
    ctx.check(
        bool(missing),
        "the server ignored --filter=blob:none: the clone already has every blob",
    )
    ctx.equal(missing, blobs, "objects left out by blob:none")
    ctx.equal(present, seed.main_without_blobs, "objects sent with blob:none")
    # Checking out fetches the blobs of HEAD from the server.
    git(
        "-C",
        path,
        "reset",
        "--quiet",
        "--hard",
        "HEAD",
        what="checkout in a partial clone",
    )
    problems = worktree_problems(git, path)
    ctx.check(
        not problems, "lazily fetched files are wrong: " + "; ".join(problems[:5])
    )
    git.fsck(path)


@scenario("git.clone.single-branch")
def clone_single_branch(ctx: Context):
    """--single-branch brings one branch and only its history."""
    from .common import SIDE_BRANCH

    seed, git = ctx.fixture("seed"), ctx.git
    path = git.clone(
        seed.repo.url, "clone", "--single-branch", "--no-tags", "--branch", SIDE_BRANCH
    )
    ctx.equal(
        remote_tracking(git.refs(path)),
        {f"refs/heads/{SIDE_BRANCH}": seed.side},
        "refs in a single-branch clone",
    )
    ctx.equal(git.rev_parse(path, "HEAD"), seed.side, "checked-out commit")
    ctx.equal(
        git.objects(path, [seed.side]), seed.side_objects, "objects of the branch"
    )
    stored = git.count_objects(path)
    if stored > 1.5 * len(seed.side_objects):
        ctx.note(
            f"the server sent {stored} objects for a branch that needs {len(seed.side_objects)}"
        )


@scenario("git.fetch.incremental")
def fetch_incremental(ctx: Context):
    """After new commits land, a fetch brings them and little else."""
    git, peer = ctx.git, ctx.peer
    theirs, branch = working_clone(ctx, peer, "peer-work")
    push(peer, theirs, f"{branch}:refs/heads/{branch}")
    first = peer.rev_parse(theirs, "HEAD")

    path = git.clone(
        ctx.fixture("scratch").repo.url,
        "clone",
        "--single-branch",
        "--no-tags",
        "--branch",
        branch,
    )
    ctx.equal(git.rev_parse(path, f"origin/{branch}"), first, "branch tip after clone")
    for n in range(3):
        peer.commit_file(
            theirs, f"{branch}-{n}.txt", f"new content {n}\n", f"{branch}: commit {n}"
        )
    push(peer, theirs, f"{branch}:refs/heads/{branch}")
    tip = peer.rev_parse(theirs, "HEAD")
    new = peer.objects(theirs, [tip, f"^{first}"])

    before = git.count_objects(path)
    git("-C", path, "fetch", "--quiet", "origin")
    received = git.count_objects(path) - before
    ctx.equal(git.rev_parse(path, f"origin/{branch}"), tip, "branch tip after fetch")
    missing = new - git.objects(path, [tip])
    ctx.check(not missing, f"{len(missing)} new object(s) missing after fetch")
    git.fsck(path)
    ctx.check(
        received <= max(4 * len(new), len(new) + 50),
        f"the fetch was not incremental: {received} objects received for {len(new)} new ones",
    )


def protocol_clone(ctx: Context, version: int) -> None:
    seed = ctx.fixture("seed")
    git = ctx.git.with_config(f"[protocol]\n\tversion = {version}\n")
    env, trace = git.traced("packet")
    path = git.clone(seed.repo.url, "clone", env=env)
    log = trace()
    ctx.check("packet:" in log, "harness bug: no packet trace was captured")
    answered_v2 = re.search(r"packet:\s+\S+< version 2", log) is not None
    answered_v1 = re.search(r"packet:\s+\S+< version 1", log) is not None
    if version == 2:
        ctx.check(answered_v2, "the server did not answer in protocol v2")
    else:
        ctx.check(not answered_v2, f"the server answered v2 to a v{version} client")
        ctx.check(
            re.search(r"packet:\s+\S+< [0-9a-f]{40} \S+\\0", log) is not None,
            f"no v{version} ref advertisement in the server's answer",
        )
        if version == 1 and not answered_v1:
            ctx.note(
                "the server answered a v1 request in v0, which the protocol allows"
            )
    check_full_copy(ctx, git, path, seed)


@scenario("git.protocol.v2-fetch")
def protocol_v2(ctx: Context):
    """Clone over wire protocol v2."""
    protocol_clone(ctx, 2)


@scenario("git.protocol.v1-fetch")
def protocol_v1(ctx: Context):
    """Clone with protocol v1 requested."""
    protocol_clone(ctx, 1)


@scenario("git.protocol.v0-fetch")
def protocol_v0(ctx: Context):
    """Clone over the original wire protocol."""
    protocol_clone(ctx, 0)


def http_responses(trace: str) -> list[tuple[str, int]]:
    """(HTTP version, status) of each response in a GIT_TRACE_CURL log."""
    found = re.findall(r"<= Recv header:\s+HTTP/([0-9.]+) (\d{3})", trace)
    return [(version, int(status)) for version, status in found]


def expect_http_version(ctx: Context, trace: str, version: str) -> None:
    responses = http_responses(trace)
    ctx.check(bool(responses), "harness bug: no HTTP responses in the curl trace")
    others = sorted({v for v, _ in responses if v != version})
    ctx.check(
        not others,
        f"asked for HTTP/{version}, but the server answered over HTTP/{', '.join(others)}",
    )
    ctx.check(
        any(status == 200 for _, status in responses),
        f"no successful HTTP/{version} response",
    )


def http_clone(ctx: Context, version: str) -> None:
    seed = ctx.fixture("seed")
    git = ctx.git.with_config(f"[http]\n\tversion = HTTP/{version}\n")
    env, trace = git.traced("curl")
    path = git.clone(seed.repo.url, "clone", env=env)
    expect_http_version(ctx, trace(), version)
    check_full_copy(ctx, git, path, seed)


@scenario("git.http.1.1-clone")
def http_11(ctx: Context):
    """Clone over HTTP/1.1."""
    http_clone(ctx, "1.1")


@scenario("git.http.2-clone", requires=("https",))
def http_2(ctx: Context):
    """Clone over HTTP/2."""
    http_clone(ctx, "2")
