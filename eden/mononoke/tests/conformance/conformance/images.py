# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""The client images: what to build, from which pinned inputs."""

from __future__ import annotations

import dataclasses
import re
import tomllib
from pathlib import Path

from .errors import HarnessError
from .podman import Engine

HERE = Path(__file__).resolve().parent.parent
DEFAULT_VERSIONS = HERE / "images" / "versions.toml"


@dataclasses.dataclass
class ImageSpec:
    alias: str  # the client name used in scenario ids and the ledger
    kind: str  # "git" or "sl"
    tag: str
    version: str
    containerfile: Path
    build_args: dict[str, str]


def image_specs(versions_file: Path = DEFAULT_VERSIONS) -> list[ImageSpec]:
    try:
        pins = tomllib.loads(versions_file.read_text())
    except (OSError, tomllib.TOMLDecodeError) as e:
        raise HarnessError(f"cannot read {versions_file}: {e}")
    base = pins["base"]["image"]
    lfs = pins["git_lfs"]
    specs = []
    # Latest first: the first client of a kind seeds shared fixtures.
    for name in ("latest", "old"):
        git = pins["git"][name]
        specs.append(
            ImageSpec(
                alias=f"git-{name}",
                kind="git",
                tag=f"localhost/conformance-git:{git['version']}",
                version=git["version"],
                containerfile=HERE / "images" / "git" / "Containerfile",
                build_args={
                    "BASE": base,
                    "GIT_VERSION": git["version"],
                    "GIT_SHA256": git["sha256"],
                    "GIT_LFS_VERSION": lfs["version"],
                    "GIT_LFS_SHA256": lfs["sha256"],
                },
            )
        )
    sl = pins["sapling"]
    specs.append(
        ImageSpec(
            alias="sl",
            kind="sl",
            tag="localhost/conformance-sl:"
            + re.sub(r"[^A-Za-z0-9_.-]", "-", sl["version"]),
            version=sl["version"],
            containerfile=HERE / "images" / "sapling" / "Containerfile",
            build_args={
                "BASE": base,
                "SAPLING_VERSION": sl["version"],
                "SAPLING_SHA256": sl["sha256"],
            },
        )
    )
    return specs


def build_images(
    engine: Engine,
    specs: list[ImageSpec],
    *,
    network: str | None,
    jobs: int,
    force: bool,
) -> None:
    for spec in specs:
        if not force and engine.image_exists(spec.tag):
            print(f"{spec.alias}: {spec.tag} already built")
            continue
        args = dict(spec.build_args)
        if spec.kind == "git":
            args["JOBS"] = str(jobs)
        print(f"{spec.alias}: building {spec.tag}", flush=True)
        engine.build(
            spec.tag,
            spec.containerfile,
            spec.containerfile.parent,
            args,
            network=network,
        )
