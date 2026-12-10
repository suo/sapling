# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""Scenarios for the Sapling client (`sl`) over SLAPI.

Checkouts are ordinary on-disk working copies; every clone asserts that it
is not backed by EdenFS. "Lazy" here means Sapling's own on-demand fetching
of history, trees and file contents from the server.

Each scenario works in its own directory of one shared repository, so
pushes from different scenarios never conflict by accident.
"""

from __future__ import annotations

import dataclasses

from ..registry import Context, fixture, scenario
from ..runner import Repo
from ..slclient import Sl

SEED_COMMITS = 12


@dataclasses.dataclass
class SlSeed:
    repo: Repo
    directory: str
    # (node, contents of <directory>/history.txt at that commit), oldest first
    commits: list[tuple[str, str]]


def remote(ctx: Context, name: str | None = None) -> str:
    return f"remote/{name or ctx.target.sl_bookmark}"


def push_to(sl: Sl, path: str, bookmark: str, *opts: str, check: bool = True):
    return sl(
        "push",
        "--to",
        bookmark,
        *opts,
        cwd=path,
        check=check,
        what=f"sl push --to {bookmark}",
    )


def sl_seed(ctx: Context) -> SlSeed:
    """A repository with a default bookmark and a known history under one directory."""
    sl, bookmark = ctx.sl, ctx.target.sl_bookmark
    repo = ctx.new_repo("sl", kind="sapling")
    path = sl.clone(repo, "seed", check=False)
    ctx.check(
        path is not None,
        "cannot clone the Sapling repository. A repository handed to the harness must be "
        "cloneable; if the server cannot serve an empty one, create the default bookmark in "
        "the [repos] create hook",
    )
    directory = ctx.unique("seed")
    create = [] if sl.resolves(path, remote(ctx)) else ["--create"]
    contents = []
    for i in range(SEED_COMMITS):
        text = "".join(f"line {n} of revision {i}\n" for n in range(i + 1))
        sl.commit_file(
            path, f"{directory}/history.txt", text, f"{directory}: revision {i}"
        )
        sl.commit_file(
            path, f"{directory}/only-in-{i}.txt", f"{i}\n", f"{directory}: file {i}"
        )
        contents.append(text)
    push_to(sl, path, bookmark, *create)
    # The server may have rewritten the commits: read back what it now has.
    sl("pull", cwd=path)
    log = sl(
        "log",
        "-r",
        f"reverse(ancestors({remote(ctx)}))",
        "-T",
        "{node} {desc|firstline}\n",
        cwd=path,
    ).out.splitlines()
    nodes = {}
    for line in log:
        node, _, desc = line.partition(" ")
        nodes[desc] = node
    commits = []
    for i, text in enumerate(contents):
        node = nodes.get(f"{directory}: revision {i}")
        ctx.check(
            node is not None, f"seed commit {i} is not on {bookmark} after the push"
        )
        commits.append((node, text))
    return SlSeed(repo, directory, commits)


sl_seed.kind = "sl"
fixture("sl-seed")(sl_seed)


def fresh_clone(ctx: Context, sl: Sl, name: str) -> str:
    return sl.clone(ctx.fixture("sl-seed").repo, name)


def server_head(ctx: Context, bookmark: str | None = None) -> tuple[str, str]:
    """(node, first line of description) of a bookmark, from a brand-new peer clone."""
    name = ctx.sl_peer.ws.fresh("head")
    path = fresh_clone(ctx, ctx.sl_peer, name)
    if bookmark:
        ctx.sl_peer("pull", "-B", bookmark, cwd=path)
    rev = remote(ctx, bookmark)
    return ctx.sl_peer.node(path, rev), ctx.sl_peer.desc(path, rev)


@scenario("sl.clone", kind="sl")
def clone(ctx: Context):
    """A clone checks out the default bookmark as plain files with full history."""
    seed, sl = ctx.fixture("sl-seed"), ctx.sl
    path = fresh_clone(ctx, sl, "clone")
    ctx.equal(
        sl.read(path, f"{seed.directory}/history.txt"),
        seed.commits[-1][1],
        "history.txt in the working copy",
    )
    ctx.equal(sl("status", cwd=path).out.strip(), "", "sl status in a fresh clone")
    ancestors = sl("log", "-r", "ancestors(.)", "-T", "{node}\n", cwd=path).out.split()
    missing = [node for node, _ in seed.commits if node not in ancestors]
    ctx.check(
        not missing, f"{len(missing)} seed commit(s) missing from the clone's history"
    )


@scenario("sl.pull", kind="sl")
def pull(ctx: Context):
    """A pull brings commits another client pushed."""
    sl, peer = ctx.sl, ctx.sl_peer
    mine = fresh_clone(ctx, sl, "mine")
    theirs = fresh_clone(ctx, peer, "theirs")
    marker = ctx.unique("pull")
    peer.commit_file(theirs, f"{marker}/file.txt", f"{marker}\n", marker)
    push_to(peer, theirs, ctx.target.sl_bookmark)
    peer("pull", cwd=theirs)
    pushed = peer.node(theirs, remote(ctx))
    ctx.equal(peer.desc(theirs, remote(ctx)), marker, "the pushed commit on the server")

    before = sl.node(mine, remote(ctx))
    ctx.check(before != pushed, "harness bug: the clone already has the new commit")
    sl("pull", cwd=mine)
    ctx.equal(sl.node(mine, remote(ctx)), pushed, "default bookmark after sl pull")
    sl("goto", remote(ctx), cwd=mine)
    ctx.equal(sl.read(mine, f"{marker}/file.txt"), f"{marker}\n", "the pulled file")


@scenario("sl.push.simple", kind="sl")
def push_simple(ctx: Context):
    """A commit pushed on top of the bookmark lands and is visible elsewhere."""
    sl = ctx.sl
    path = fresh_clone(ctx, sl, "work")
    parent = sl.node(path, ".")
    marker = ctx.unique("push")
    sl.commit_file(path, f"{marker}/file.txt", f"{marker}\n", marker)
    push_to(sl, path, ctx.target.sl_bookmark)
    node, desc = server_head(ctx)
    ctx.equal(desc, marker, "head of the bookmark on the server")
    check = fresh_clone(ctx, ctx.sl_peer, "check")
    ctx.equal(ctx.sl_peer.node(check, ".^"), parent, "parent of the pushed commit")
    ctx.equal(
        ctx.sl_peer.read(check, f"{marker}/file.txt"), f"{marker}\n", "the pushed file"
    )


@scenario("sl.push.rebase", kind="sl")
def push_rebase(ctx: Context):
    """A push made from a stale checkout is rebased by the server."""
    sl, peer = ctx.sl, ctx.sl_peer
    mine = fresh_clone(ctx, sl, "mine")
    theirs = fresh_clone(ctx, peer, "theirs")
    marker = ctx.unique("rebase")
    peer.commit_file(theirs, f"{marker}/theirs.txt", "theirs\n", f"{marker} theirs")
    push_to(peer, theirs, ctx.target.sl_bookmark)

    # `mine` has not pulled: its commit sits on the old head.
    local = sl.commit_file(mine, f"{marker}/mine.txt", "mine\n", f"{marker} mine")
    push_to(sl, mine, ctx.target.sl_bookmark)

    check = fresh_clone(ctx, peer, "check")
    ctx.equal(peer.desc(check, "."), f"{marker} mine", "head of the bookmark")
    ctx.equal(
        peer.desc(check, ".^"), f"{marker} theirs", "parent of the rebased commit"
    )
    ctx.check(
        peer.node(check, ".") != local, "the commit kept its hash: it was not rebased"
    )
    ctx.equal(peer.read(check, f"{marker}/mine.txt"), "mine\n", "the rebased file")
    ctx.equal(
        peer.read(check, f"{marker}/theirs.txt"), "theirs\n", "the other client's file"
    )
    # The pushing client follows the rebase.
    ctx.equal(
        sl.desc(mine, "."), f"{marker} mine", "working copy commit after the push"
    )
    ctx.equal(sl.node(mine, "."), peer.node(check, "."), "working copy after the push")


@scenario("sl.push.conflict", kind="sl")
def push_conflict(ctx: Context):
    """A push that conflicts with what landed meanwhile is rejected."""
    sl, peer = ctx.sl, ctx.sl_peer
    marker = ctx.unique("conflict")
    setup = fresh_clone(ctx, peer, "setup")
    peer.commit_file(setup, f"{marker}/shared.txt", "original\n", f"{marker} setup")
    push_to(peer, setup, ctx.target.sl_bookmark)

    mine = fresh_clone(ctx, sl, "mine")
    theirs = fresh_clone(ctx, peer, "theirs")
    peer.commit_file(theirs, f"{marker}/shared.txt", "theirs\n", f"{marker} theirs")
    push_to(peer, theirs, ctx.target.sl_bookmark)

    sl.commit_file(mine, f"{marker}/shared.txt", "mine\n", f"{marker} mine")
    res = push_to(sl, mine, ctx.target.sl_bookmark, check=False)
    ctx.check(not res.ok, "a conflicting push was accepted")
    node, desc = server_head(ctx)
    ctx.equal(desc, f"{marker} theirs", "head of the bookmark after the rejected push")
    check = fresh_clone(ctx, peer, "check")
    ctx.equal(
        peer.read(check, f"{marker}/shared.txt"), "theirs\n", "the contested file"
    )


@scenario("sl.bookmark.create-delete", kind="sl")
def bookmark_create_delete(ctx: Context):
    """A new remote bookmark can be created, seen by others, and deleted."""
    sl, peer = ctx.sl, ctx.sl_peer
    bookmark = ctx.unique("bookmark")
    path = fresh_clone(ctx, sl, "work")
    sl.commit_file(path, f"{bookmark}/file.txt", f"{bookmark}\n", bookmark)
    push_to(sl, path, bookmark, "--create")
    node, desc = server_head(ctx, bookmark)
    ctx.equal(desc, bookmark, "the new bookmark on the server")

    sl("push", "--delete", bookmark, cwd=path, what=f"sl push --delete {bookmark}")
    gone = fresh_clone(ctx, peer, "gone")
    res = peer("pull", "-B", bookmark, cwd=gone, check=False)
    ctx.check(
        not res.ok or not peer.resolves(gone, remote(ctx, bookmark)),
        f"the deleted bookmark {bookmark} can still be pulled",
    )


@scenario("sl.lazy.log-cat-goto", kind="sl")
def lazy_fetching(ctx: Context):
    """History, old file contents and old trees are fetched on demand."""
    seed, sl = ctx.fixture("sl-seed"), ctx.sl
    path = fresh_clone(ctx, sl, "clone")
    history = f"{seed.directory}/history.txt"
    old_node, old_text = seed.commits[2]
    ctx.check(
        old_text != seed.commits[-1][1], "harness bug: old and new contents are equal"
    )

    # sl log: commit metadata nothing local has needed yet.
    log = sl(
        "log",
        "-r",
        f"ancestors({remote(ctx)})",
        "-T",
        "{node} {desc|firstline}\n",
        cwd=path,
    ).out.splitlines()
    listed = dict(line.split(" ", 1) for line in log if " " in line)
    for i, (node, _) in enumerate(seed.commits):
        ctx.equal(
            listed.get(node),
            f"{seed.directory}: revision {i}",
            f"log entry of seed commit {i}",
        )

    # sl cat: a file version the working copy never held.
    ctx.equal(
        sl("cat", "-r", old_node, history, cwd=path).out,
        old_text,
        "sl cat of an old revision",
    )

    # sl goto: an old tree, materialised as plain files.
    sl("goto", old_node, cwd=path)
    ctx.equal(sl.node(path, "."), old_node, "working copy parent after sl goto")
    ctx.equal(
        sl.read(path, history), old_text, "history.txt after sl goto to an old commit"
    )
    # Revision 2 follows the commit that added only-in-1 and precedes the
    # one that adds only-in-2.
    ctx.equal(
        sl.read(path, f"{seed.directory}/only-in-1.txt"),
        "1\n",
        "a file added before that commit",
    )
    ctx.equal(
        sl.read(path, f"{seed.directory}/only-in-2.txt"),
        None,
        "a file added by a later commit",
    )
    ctx.equal(sl("status", cwd=path).out.strip(), "", "sl status after sl goto")
    sl.require_plain_checkout(path)


# SLAPI refuses repository requests that do not say who is asking.
CLIENT_INFO = (
    'X-Client-Info: {"request_info": {"entry_point": "CurlTest", '
    '"correlator": "conformance"}}'
)


def slapi_probe(ctx: Context, sl: Sl):
    seed = ctx.fixture("sl-seed")
    url = ctx.target.slapi_url.rstrip("/") + f"/{seed.repo.name}/capabilities"
    return sl.curl(url, headers=[CLIENT_INFO])


def slapi_control(ctx: Context) -> None:
    """The raw SLAPI request works with a valid login, so a refusal means something."""
    res = slapi_probe(ctx, ctx.sl)
    ctx.check(
        res.status == 200,
        f"control: SLAPI request with a valid login: {res.describe()}",
    )


def sl_rejected(ctx: Context, who: str) -> None:
    from .security import expect_challenge

    seed = ctx.fixture("sl-seed")
    sl = ctx.sl.as_user(who)
    slapi_control(ctx)
    expect_challenge(ctx, slapi_probe(ctx, sl), f"SLAPI request as {who}")
    ctx.check(
        sl.clone(seed.repo, "clone", check=False) is None,
        f"sl clone succeeded as {who}",
    )


@scenario("sl.auth.token-missing", kind="sl", requires=("token-auth:sapling",))
def sl_token_missing(ctx: Context):
    """SLAPI without a token: 401 with a challenge, and no clone."""
    sl_rejected(ctx, "anonymous")


@scenario("sl.auth.token-wrong", kind="sl", requires=("token-auth:sapling",))
def sl_token_wrong(ctx: Context):
    """SLAPI with a wrong token: 401 with a challenge, and no clone."""
    sl_rejected(ctx, "wrong")


@scenario(
    "sl.auth.token-expired", kind="sl", requires=("token-auth:sapling", "user:expired")
)
def sl_token_expired(ctx: Context):
    """SLAPI with an expired token: 401 with a challenge, and no clone."""
    sl_rejected(ctx, "expired")


@scenario("sl.auth.no-access", kind="sl", requires=("user:noaccess",))
def sl_no_access(ctx: Context):
    """A user without access to the repository cannot clone it."""
    seed = ctx.fixture("sl-seed")
    sl = ctx.sl.as_user("noaccess")
    slapi_control(ctx)
    res = slapi_probe(ctx, sl)
    ctx.check(
        res.status in (403, 404), f"SLAPI request without access: {res.describe()}"
    )
    ctx.check(
        sl.clone(seed.repo, "clone", check=False) is None,
        "sl clone succeeded for a user without access",
    )


@scenario("sl.auth.read-only", kind="sl", requires=("user:reader",))
def sl_read_only(ctx: Context):
    """A read-only user can clone and pull but cannot push or move bookmarks."""
    reader = ctx.sl.as_user("reader")
    path = fresh_clone(ctx, reader, "work")
    before = server_head(ctx)
    marker = ctx.unique("readonly")
    reader.commit_file(path, f"{marker}/file.txt", f"{marker}\n", marker)
    res = push_to(reader, path, ctx.target.sl_bookmark, check=False)
    ctx.check(not res.ok, "a read-only user pushed to the default bookmark")
    res = push_to(reader, path, marker, "--create", check=False)
    ctx.check(not res.ok, "a read-only user created a bookmark")
    ctx.equal(
        server_head(ctx),
        before,
        "the default bookmark after the read-only user's pushes",
    )


@scenario("sl.wire-protocol-refused", kind="sl", requires=("token-auth:sapling",))
def wire_protocol_refused(ctx: Context):
    """With token login the legacy wire protocol is refused; SLAPI is the only way in."""
    seed = ctx.fixture("sl-seed")
    upgrade = ["Connection: Upgrade", "Upgrade: websocket"]
    url = ctx.target.origin(ctx.target.slapi_url) + f"/{seed.repo.name}"
    res = ctx.sl.curl(url, headers=upgrade, http="1.1", max_time=30)
    ctx.check(
        res.status == 403, f"wire protocol upgrade with a valid token: {res.describe()}"
    )
    res = ctx.sl.as_user("anonymous").curl(
        url, headers=upgrade, http="1.1", max_time=30
    )
    ctx.check(
        res.status in (401, 403),
        f"wire protocol upgrade without a token: {res.describe()}",
    )

    # A client left on its defaults connects over the wire protocol at once.
    eager = ctx.sl.with_config({"experimental": {"mononokepeer-lazy-connect": "false"}})
    ctx.check(
        eager.clone(seed.repo, "eager", check=False) is None,
        "sl clone over the wire protocol succeeded",
    )
