#!/usr/bin/env python3
# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""
After a getdeps build of mononoke: collect the licence files of what the
build compiled into the binaries.

    collect-notices.py OUT_DIR

Writes the project's own licence, the licence files of every crate of
Cargo.lock that the build downloaded, those of the source trees getdeps
fetched, and THIRD-PARTY.txt, which lists them with the licence each
declares. It copies what the sources ship; it is not a review of them.
Distribution packages keep theirs under /usr/share/doc.
"""

import glob
import os
import re
import shutil
import sys
import tomllib

LICENCE_FILE = re.compile(r"^(licen[cs]e|copying|notice|unlicense|copyright)", re.I)


def copy_licences(source, target):
    copied = 0
    for name in sorted(os.listdir(source)):
        path = os.path.join(source, name)
        if LICENCE_FILE.match(name) and os.path.isfile(path):
            os.makedirs(target, exist_ok=True)
            shutil.copy(path, os.path.join(target, name))
            copied += 1
    return copied


def main(out):
    cargo_home = os.environ.get("CARGO_HOME", os.path.expanduser("~/.cargo"))
    lines = []
    os.makedirs(out, exist_ok=True)
    shutil.copy("LICENSE", os.path.join(out, "LICENSE"))

    with open("eden/mononoke/Cargo.lock", "rb") as f:
        packages = tomllib.load(f)["package"]
    for package in packages:
        source = package.get("source", "")
        if not source.startswith("registry+"):
            continue
        name = f"{package['name']}-{package['version']}"
        found = glob.glob(os.path.join(cargo_home, "registry/src/*", name))
        if not found:
            # A crate for another platform: not downloaded, not compiled.
            continue
        try:
            with open(os.path.join(found[0], "Cargo.toml"), "rb") as f:
                declared = tomllib.load(f).get("package", {}).get("license") or "(see its files)"
        except (OSError, tomllib.TOMLDecodeError):
            declared = "(unreadable manifest)"
        copied = copy_licences(found[0], os.path.join(out, "rust", name))
        lines.append(f"{package['name']} {package['version']}\t{declared}\tcrates.io\t{copied} file(s)")

    # Crates from git, and the C++ projects getdeps builds.
    trees = glob.glob(os.path.join(cargo_home, "git/checkouts/*/*"))
    for root in glob.glob("/tmp/fbcode_builder_getdeps-*"):
        trees += glob.glob(os.path.join(root, "repos/*"))
        trees += glob.glob(os.path.join(root, "extracted/*/*"))
    for tree in sorted(trees):
        if not os.path.isdir(tree):
            continue
        parent, leaf = os.path.split(tree)
        name = leaf if "/repos" in parent else f"{os.path.basename(parent)}-{leaf}"
        name = re.sub(r"[^A-Za-z0-9._-]", "_", name)[:120]
        copied = copy_licences(tree, os.path.join(out, "source-trees", name))
        if copied:
            lines.append(f"{name}\t(see its files)\tsource tree\t{copied} file(s)")

    with open(os.path.join(out, "THIRD-PARTY.txt"), "w") as f:
        f.write(
            "What is compiled into the Mononoke binaries of this image, with the licence\n"
            "each part declares. Collected from the build, not reviewed.\n\n"
        )
        f.write("\n".join(sorted(lines)) + "\n")
    print(f"collect-notices: {len(lines)} components listed in {out}")


if __name__ == "__main__":
    main(sys.argv[1])
