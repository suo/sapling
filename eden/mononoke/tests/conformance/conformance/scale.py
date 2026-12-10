# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""Scale probe: push and clone timings over a ladder of repository sizes.

Reporting only. Nothing here can fail a run: errors are recorded in the
row they happened in.
"""

from __future__ import annotations

import time

from .corpus import Params, build, materialize
from .registry import Context
from .runner import Run


def probe_step(ctx: Context, url: str, commits: int, files: int) -> dict:
    git, peer = ctx.git, ctx.peer
    name = f"scale-{commits}x{files}"
    prefix = ctx.unique(name) + "/"
    branch = f"{prefix}{ctx.target.default_branch}"
    # A seed of its own: nothing of this corpus is on the server yet.
    params = Params(commits=commits, files=files, seed=prefix)
    corpus = build(("history",), params, prefix=prefix)
    source = materialize(git, corpus, name)
    git("-C", source, "repack", "-a", "-d", "--quiet")
    stats = dict(
        line.split(": ", 1)
        for line in git("-C", source, "count-objects", "-v").out.splitlines()
    )

    def timed(client, *args: str) -> float:
        start = time.monotonic()
        client(*args)
        return time.monotonic() - start

    push_s = timed(git, "-C", source, "push", "--quiet", url, f"refs/heads/{branch}")
    single = ["--single-branch", "--no-tags", "--branch", branch]
    clone_s = timed(
        peer, "clone", "--quiet", *single, url, peer.ws.path(f"{name}-full")
    )
    shallow_s = timed(
        peer,
        "clone",
        "--quiet",
        "--depth=1",
        *single,
        url,
        peer.ws.path(f"{name}-shallow"),
    )
    for copy in ("full", "shallow"):
        peer.fsck(peer.ws.path(f"{name}-{copy}"))
    cloned = peer.rev_parse(peer.ws.path(f"{name}-full"), "HEAD")
    if cloned != git.rev_parse(source, f"refs/heads/{branch}"):
        raise RuntimeError("the clone is not the commit that was pushed")
    return {
        "objects": int(stats["in-pack"]),
        "pack_mib": int(stats["size-pack"]) / 1024,
        "push_s": push_s,
        "clone_s": clone_s,
        "shallow_clone_s": shallow_s,
    }


def run_probe(run: Run, ladder: list[tuple[int, int]]) -> None:
    for env in run.envs_of("git"):
        ctx = Context(run, f"scale-{env.alias}", env, run.next_index())
        try:
            for commits, files in ladder:
                row = {"client": env.alias, "commits": commits, "files": files}
                try:
                    url = run.fixture("bulk").repo.url
                    row.update(probe_step(ctx, url, commits, files))
                except Exception as e:
                    row["error"] = run.redact(f"{type(e).__name__}: {e}")[:300]
                    ctx.save_traces(run.outdir / "logs")
                run.scale.append(row)
                print(
                    f"scale {env.alias} {commits}x{files}: "
                    + (
                        row.get("error")
                        or f"push {row['push_s']:.2f}s, clone {row['clone_s']:.2f}s"
                    ),
                    flush=True,
                )
        finally:
            ctx.close()
            run._write_log(f"scale-{env.alias}", ctx.log)
