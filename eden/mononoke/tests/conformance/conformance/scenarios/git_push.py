# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""Pushing with stock git. Every accepted push is confirmed from a second
client environment; every rejected push is confirmed to have changed nothing."""

from __future__ import annotations

import re

from .. import pktline
from ..corpus import noise
from ..registry import Context, scenario
from .common import (
    expect_on_server,
    push,
    raw_push,
    server_ref,
    working_clone,
    worktree_problems,
)
from .git_clone import expect_http_version


def url_of(ctx: Context) -> str:
    return ctx.fixture("scratch").repo.url


@scenario("git.push.new-branch")
def push_new_branch(ctx: Context):
    """Pushing a branch the server does not have creates it."""
    path, branch = working_clone(ctx)
    ref = f"refs/heads/{branch}"
    ctx.equal(server_ref(ctx, url_of(ctx), ref), None, f"{ref} before the push")
    push(ctx.git, path, f"{branch}:{ref}")
    expect_on_server(ctx, url_of(ctx), ref, path, ctx.git.rev_parse(path, "HEAD"))


@scenario("git.push.fast-forward")
def push_fast_forward(ctx: Context):
    """Pushing descendants of the server's tip moves the branch forward."""
    git = ctx.git
    path, branch = working_clone(ctx)
    ref = f"refs/heads/{branch}"
    push(git, path, f"{branch}:{ref}")
    first = git.rev_parse(path, "HEAD")
    ctx.equal(server_ref(ctx, url_of(ctx), ref), first, f"{ref} after the first push")
    for n in range(3):
        git.commit_file(
            path, f"{branch}-{n}.txt", f"change {n}\n", f"{branch}: change {n}"
        )
    push(git, path, f"{branch}:{ref}")
    expect_on_server(ctx, url_of(ctx), ref, path, git.rev_parse(path, "HEAD"))


@scenario("git.push.tag-lightweight")
def push_tag_lightweight(ctx: Context):
    """A lightweight tag is a ref pointing straight at the commit."""
    git = ctx.git
    path, branch = working_clone(ctx)
    tag = ctx.unique("light")
    git("-C", path, "tag", tag)
    push(git, path, f"{branch}:refs/heads/{branch}", f"refs/tags/{tag}")
    commit = git.rev_parse(path, "HEAD")
    listing = ctx.peer.ls_remote(url_of(ctx), f"refs/tags/{tag}*")
    ctx.equal(listing, {f"refs/tags/{tag}": commit}, "the tag as the server lists it")
    expect_on_server(ctx, url_of(ctx), f"refs/tags/{tag}", path, commit)


@scenario("git.push.tag-annotated")
def push_tag_annotated(ctx: Context):
    """An annotated tag is its own object; the server lists it and its target."""
    git = ctx.git
    path, branch = working_clone(ctx)
    tag = ctx.unique("annotated")
    git("-C", path, "tag", "-a", "-m", f"Annotated tag {tag}", tag)
    push(git, path, f"{branch}:refs/heads/{branch}", f"refs/tags/{tag}")
    commit = git.rev_parse(path, "HEAD")
    tag_oid = git.rev_parse(path, f"refs/tags/{tag}")
    ctx.check(tag_oid != commit, "harness bug: the tag is not annotated")
    listing = ctx.peer.ls_remote(url_of(ctx), f"refs/tags/{tag}*")
    ctx.equal(
        listing,
        {f"refs/tags/{tag}": tag_oid, f"refs/tags/{tag}^{{}}": commit},
        "the tag and its peeled target as the server lists them",
    )
    expect_on_server(ctx, url_of(ctx), f"refs/tags/{tag}", path, tag_oid)


@scenario("git.push.delete-branch")
def push_delete_branch(ctx: Context):
    """Deleting a branch removes it from the server."""
    git = ctx.git
    path, branch = working_clone(ctx)
    ref = f"refs/heads/{branch}"
    push(git, path, f"{branch}:{ref}")
    ctx.equal(
        server_ref(ctx, url_of(ctx), ref),
        git.rev_parse(path, "HEAD"),
        f"{ref} once pushed",
    )
    push(git, path, "--delete", ref)
    ctx.equal(server_ref(ctx, url_of(ctx), ref), None, f"{ref} after deletion")
    # A fresh client cannot fetch it either.
    probe = ctx.peer.ws.path("after-delete.git")
    ctx.peer("init", "--quiet", "--bare", probe)
    res = ctx.peer("-C", probe, "fetch", "--quiet", url_of(ctx), ref, check=False)
    ctx.check(not res.ok, f"the deleted branch {branch} can still be fetched")


@scenario("git.push.delete-tag")
def push_delete_tag(ctx: Context):
    """Deleting a tag removes it from the server."""
    git = ctx.git
    path, branch = working_clone(ctx)
    tag = ctx.unique("doomed")
    git("-C", path, "tag", "-a", "-m", "to be deleted", tag)
    push(git, path, f"{branch}:refs/heads/{branch}", f"refs/tags/{tag}")
    ctx.check(
        server_ref(ctx, url_of(ctx), f"refs/tags/{tag}") is not None,
        "the tag was not pushed",
    )
    push(git, path, "--delete", f"refs/tags/{tag}")
    ctx.equal(
        server_ref(ctx, url_of(ctx), f"refs/tags/{tag}"), None, "the tag after deletion"
    )


@scenario("git.push.non-fast-forward")
def push_non_fast_forward(ctx: Context):
    """A push that would discard server commits is rejected and changes nothing."""
    git = ctx.git
    path, branch = working_clone(ctx)
    ref = f"refs/heads/{branch}"
    push(git, path, f"{branch}:{ref}")
    on_server = git.rev_parse(path, "HEAD")
    git("-C", path, "reset", "--quiet", "--hard", "HEAD~1")
    git.commit_file(path, f"{branch}-diverged.txt", "diverged\n", f"{branch}: diverged")
    res = push(git, path, f"{branch}:{ref}", check=False)
    ctx.check(not res.ok, "a non-fast-forward push was accepted")
    ctx.check(
        "rejected" in res.err or "non-fast-forward" in res.err,
        f"the push failed, but not as a rejection: {res.err.strip()[-300:]}",
    )
    ctx.equal(
        server_ref(ctx, url_of(ctx), ref), on_server, f"{ref} after the rejected push"
    )


@scenario("git.push.stale-ref")
def push_stale_ref(ctx: Context):
    """The server only moves a ref from the value the pusher saw.

    A stock client refuses a stale push before sending it, so this one is
    sent by hand: a correct server rejects it, a careless one loses a commit.
    """
    git = ctx.git
    path, branch = working_clone(ctx)
    ref = f"refs/heads/{branch}"
    push(git, path, f"{branch}:{ref}")
    base = git.rev_parse(path, "HEAD~1")
    first = git.rev_parse(path, "HEAD")

    # Control: a hand-made push with the right old value is accepted.
    second = git.commit_file(path, f"{branch}-2.txt", "second\n", f"{branch}: second")
    res = raw_push(git, url_of(ctx), path, first, second, ref, have=first)
    status = pktline.report_status(res.body)
    ctx.check(
        res.status == 200 and status.get(ref) == "ok",
        f"a well-formed hand-made push was not accepted ({res.describe()}, {status}); "
        "the stale-ref check below would prove nothing",
    )
    ctx.equal(
        server_ref(ctx, url_of(ctx), ref), second, f"{ref} after the control push"
    )

    # A sibling of `first`, pushed claiming the ref is still at `base`.
    git("-C", path, "reset", "--quiet", "--hard", base)
    sibling = git.commit_file(
        path, f"{branch}-sibling.txt", "sibling\n", f"{branch}: sibling"
    )
    res = raw_push(git, url_of(ctx), path, base, sibling, ref, have=base)
    status = pktline.report_status(res.body)
    ctx.check(
        status.get(ref) != "ok",
        f"the server accepted an update from a stale old value ({res.describe()}, {status})",
    )
    ctx.equal(server_ref(ctx, url_of(ctx), ref), second, f"{ref} after the stale push")
    ctx.note(f"stale push answered with {res.describe()} {status}")


@scenario("git.push.protocol-v0")
def push_protocol_v0(ctx: Context):
    """Push from a client configured for the original wire protocol."""
    # Cloned with the default protocol: fetching over v0 is another scenario.
    path, branch = working_clone(ctx)
    git = ctx.git.with_config("[protocol]\n\tversion = 0\n")
    ref = f"refs/heads/{branch}"
    push(git, path, f"{branch}:{ref}")
    expect_on_server(ctx, url_of(ctx), ref, path, git.rev_parse(path, "HEAD"))


@scenario("git.http.2-push", requires=("https",))
def push_http2(ctx: Context):
    """Push over HTTP/2."""
    git = ctx.git.with_config("[http]\n\tversion = HTTP/2\n")
    path, branch = working_clone(ctx, git)
    ref = f"refs/heads/{branch}"
    env, trace = git.traced("curl")
    push(git, path, f"{branch}:{ref}", env=env)
    expect_http_version(ctx, trace(), "2")
    expect_on_server(ctx, url_of(ctx), ref, path, git.rev_parse(path, "HEAD"))


def large_pack(ctx: Context, http: str, content_length: bool) -> None:
    git, peer = ctx.git, ctx.peer
    mb = ctx.target.large_pack_mb
    size = mb * 1024 * 1024
    config = f"[http]\n\tversion = HTTP/{http}\n"
    if content_length:
        # A buffer larger than the pack makes git send it as one request
        # with Content-Length instead of streaming it.
        config += f"\tpostBuffer = {size + 64 * 1024 * 1024}\n"
    git = git.with_config(config)
    url = ctx.fixture("bulk").repo.url
    path, branch = working_clone(ctx, git, repo=ctx.fixture("bulk").repo)
    ref = f"refs/heads/{branch}"
    pieces = 4
    for n in range(pieces):
        host = git.container.host_path(f"{path}/large/{n}.dat")
        host.parent.mkdir(parents=True, exist_ok=True)
        host.write_bytes(noise(f"{ctx.unique('large')}:{n}", size // pieces))
    git("-C", path, "add", "large")
    git("-C", path, "commit", "--quiet", "-m", f"{mb} MiB of incompressible data")
    env, read_trace = git.traced("curl")
    res = push(git, path, f"{branch}:{ref}", env=env)
    trace = read_trace()
    expect_http_version(ctx, trace, http)
    lengths = [
        int(n)
        for n in re.findall(r"=> Send header:\s+content-length: (\d+)", trace, re.I)
    ]
    sent_whole = any(n >= size for n in lengths)
    ctx.equal(
        sent_whole, content_length, "pack sent as one request with Content-Length"
    )
    if http == "1.1" and not content_length:
        ctx.check(
            re.search(r"=> Send header:\s+transfer-encoding: chunked", trace, re.I)
            is not None,
            "the pack was not sent with chunked transfer encoding",
        )
    ctx.note(f"pushed a {mb} MiB pack in {res.seconds:.1f}s")
    tip = git.rev_parse(path, "HEAD")
    ctx.equal(server_ref(ctx, url, ref), tip, f"{ref} on the server")
    copy = peer.clone(url, "copy", "--single-branch", "--no-tags", "--branch", branch)
    ctx.equal(peer.rev_parse(copy, "HEAD"), tip, "fresh clone HEAD")
    ctx.equal(
        peer.objects(copy, [tip]), git.objects(path, [tip]), "objects in a fresh clone"
    )
    problems = worktree_problems(peer, copy)
    ctx.check(
        not problems, "large files differ after the round trip: " + "; ".join(problems)
    )


@scenario("git.pack.large-chunked")
def pack_large_chunked(ctx: Context):
    """A large pack streamed over HTTP/1.1 with chunked encoding arrives intact."""
    large_pack(ctx, "1.1", content_length=False)


@scenario("git.pack.large-content-length")
def pack_large_content_length(ctx: Context):
    """A large pack sent as one HTTP/1.1 request with Content-Length arrives intact."""
    large_pack(ctx, "1.1", content_length=True)


@scenario("git.pack.large-http2", requires=("https",))
def pack_large_http2(ctx: Context):
    """A large pack streamed over HTTP/2 arrives intact."""
    large_pack(ctx, "2", content_length=False)
