# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""git-lfs upload and download."""

from __future__ import annotations

import hashlib

from ..corpus import noise
from ..registry import Context, scenario
from .common import LFS_FILTER, push, working_clone


@scenario("git.lfs.upload-download", requires=("lfs",))
def lfs_upload_download(ctx: Context):
    """Files pushed through git-lfs come back intact in another environment."""
    repo = ctx.fixture("scratch").repo
    git = ctx.git.with_config(LFS_FILTER)
    peer = ctx.peer.with_config(LFS_FILTER)
    lfs_config = ["-c", f"lfs.url={repo.lfs_url}"] if repo.lfs_url else []

    path, branch = working_clone(ctx, git)
    if repo.lfs_url:
        git("-C", path, "config", "lfs.url", repo.lfs_url)
    git("-C", path, "lfs", "install", "--local")
    git("-C", path, "lfs", "track", "*.bin")
    want = {}
    for name, size in (("assets/one.bin", 1 << 20), ("assets/two.bin", 3 << 20)):
        data = noise(f"{ctx.unique('lfs')}:{name}", size)
        want[name] = hashlib.sha256(data).hexdigest()
        host = git.container.host_path(f"{path}/{name}")
        host.parent.mkdir(parents=True, exist_ok=True)
        host.write_bytes(data)
    git("-C", path, "add", ".gitattributes", "assets")
    git("-C", path, "commit", "--quiet", "-m", f"{branch}: LFS files")
    for name in want:
        size = int(git("-C", path, "cat-file", "-s", f"HEAD:{name}").out)
        ctx.check(
            size < 300, f"harness bug: {name} was committed as content, not a pointer"
        )
    push(git, path, f"{branch}:refs/heads/{branch}")

    def sha256(client, repo_path: str, name: str) -> str:
        return client.sh(["sha256sum", f"{repo_path}/{name}"]).out.split()[0]

    # Without smudging the clone holds pointers; `lfs pull` downloads.
    clone_opts = [*lfs_config, "--single-branch", "--no-tags", "--branch", branch]
    pointers = peer.clone(
        repo.url, "pointers", *clone_opts, env={"GIT_LFS_SKIP_SMUDGE": "1"}
    )
    for name, digest in want.items():
        head = peer.ws.host(f"pointers/{name}").read_bytes()[:200]
        ctx.check(
            head.startswith(b"version https://git-lfs.github.com/spec/v1")
            and f"oid sha256:{digest}".encode() in head,
            f"{name} in a non-smudged clone is not the LFS pointer that was pushed",
        )
    peer("-C", pointers, "lfs", "pull", what="git lfs pull")
    for name, digest in want.items():
        ctx.equal(sha256(peer, pointers, name), digest, f"{name} after git lfs pull")
    peer("-C", pointers, "lfs", "fsck", what="git lfs fsck")

    # An ordinary clone downloads through the smudge filter.
    smudged = peer.clone(repo.url, "smudged", *clone_opts)
    for name, digest in want.items():
        ctx.equal(sha256(peer, smudged, name), digest, f"{name} in an ordinary clone")
