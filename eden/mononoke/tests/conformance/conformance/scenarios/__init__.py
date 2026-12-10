# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""Importing this package registers every scenario."""

from . import (  # noqa: F401
    git_clone,
    git_push,
    git_lfs,
    roundtrip,
    security,
    resilience,
    sapling,
)
