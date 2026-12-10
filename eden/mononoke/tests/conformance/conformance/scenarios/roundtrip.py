# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""Round trips of the synthetic corpus through the server.

`roundtrip.full` pushes every shape into an empty repository and requires
the server to hold exactly that. Each shape also runs on its own, so one
unsupported shape does not hide the state of the others.
"""

from __future__ import annotations

from ..corpus import SHAPES, build, materialize
from ..oracle import roundtrip
from ..registry import Context, scenario
from .common import LFS_FILTER, empty_repo


def run_roundtrip(ctx: Context, shapes: tuple[str, ...], shared: bool) -> None:
    if "lfs" in shapes:
        ctx.git = ctx.git.with_config(LFS_FILTER)
        ctx.peer = ctx.peer.with_config(LFS_FILTER)
    if shared:
        repo = ctx.fixture("scratch").repo
        prefix = ctx.unique("rt") + "/"
    else:
        repo, prefix = empty_repo(ctx, "roundtrip"), ""
    corpus = build(shapes, prefix=prefix)
    source = materialize(ctx.git, corpus, "source")
    roundtrip(ctx, corpus, source, repo, prefix)


@scenario("roundtrip.full")
def roundtrip_full(ctx: Context):
    """Every corpus shape at once, into an empty repository."""
    shapes = SHAPES
    if ctx.target.has("lfs"):
        shapes = tuple(s for s in SHAPES if s != "lfs")
        ctx.note("the LFS shape is left out: the target has no LFS")
    run_roundtrip(ctx, shapes, shared=False)


def _register(shape: str) -> None:
    def run(ctx: Context):
        run_roundtrip(ctx, (shape,), shared=True)

    run.__doc__ = f"Round trip of the '{shape}' corpus shape."
    scenario(f"roundtrip.{shape}", requires=("lfs",) if shape == "lfs" else ())(run)


for _shape in SHAPES:
    _register(_shape)
