# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""Deterministic synthetic git histories, written with `git fast-import`.

A corpus is a tree of text files in a two-level directory layout and a
linear history of small edits to it. The same seed and the same calls give
the same object ids on every machine.
"""

from __future__ import annotations

import hashlib
import math
import random
import subprocess
from pathlib import Path

FILES_PER_DIR = 20
LINES_PER_FILE = 40
AUTHOR = "Bench Mark <bench@example.com>"
EPOCH = 1_700_000_000


def _vocabulary() -> list[str]:
    consonants = "bcdfghjklmnprstvz"
    vowels = "aeiou"
    words = []
    for a in consonants:
        for b in vowels:
            for c in consonants:
                words.append(a + b + c)
    return words[:1024]


WORDS = _vocabulary()


class Corpus:
    """A git repository being filled with synthetic history."""

    def __init__(self, git: list[str], repo: Path, seed: str, branch: str = "main"):
        self.git = git
        self.repo = Path(repo)
        self.seed = seed
        self.branch = branch
        self.rng = random.Random(seed)
        self.files: list[str] = []
        # path index -> {line number -> version}
        self.edits: dict[int, dict[int, int]] = {}
        self.ncommits = 0
        if not (self.repo / "HEAD").exists() and not (self.repo / ".git").exists():
            self.repo.mkdir(parents=True, exist_ok=True)
            self._git("init", "--quiet", "--bare", "--initial-branch", branch, ".")

    def _git(self, *args: str, stdin: bytes | None = None) -> str:
        out = subprocess.run(
            [*self.git, "-C", str(self.repo), *args],
            input=stdin,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            check=False,
        )
        if out.returncode != 0:
            raise RuntimeError(
                f"git {' '.join(args)} failed: {out.stderr.decode(errors='replace')}"
            )
        return out.stdout.decode()

    # -- content ---------------------------------------------------------

    def _line(self, index: int, line: int, version: int) -> bytes:
        digest = hashlib.blake2b(
            f"{self.seed}/{index}/{line}/{version}".encode(), digest_size=12
        ).digest()
        words = [
            WORDS[int.from_bytes(digest[i : i + 2], "big") % len(WORDS)]
            for i in range(0, 12, 2)
        ]
        return (" ".join(words) + f" {line}\n").encode()

    def _content(self, index: int) -> bytes:
        edits = self.edits.get(index, {})
        return b"".join(
            self._line(index, line, edits.get(line, 0))
            for line in range(LINES_PER_FILE)
        )

    def _edit(self, index: int) -> bytes:
        edits = self.edits.setdefault(index, {})
        for _ in range(3):
            line = self.rng.randrange(LINES_PER_FILE)
            edits[line] = edits.get(line, 0) + 1
        return self._content(index)

    # -- history ---------------------------------------------------------

    def _stream(self, commits: list[tuple[str, list[tuple[str, bytes]]]]) -> None:
        """Append commits, each a message and a list of (path, content)."""
        out = bytearray()
        # Later commits of a stream continue from the one before them.
        needs_from = self.ncommits > 0
        for message, changes in commits:
            when = EPOCH + 60 * self.ncommits
            msg = message.encode()
            out += f"commit refs/heads/{self.branch}\n".encode()
            out += f"author {AUTHOR} {when} +0000\n".encode()
            out += f"committer {AUTHOR} {when} +0000\n".encode()
            out += f"data {len(msg)}\n".encode() + msg + b"\n"
            if needs_from:
                out += f"from refs/heads/{self.branch}^0\n".encode()
                needs_from = False
            for path, content in changes:
                out += f"M 100644 inline {path}\n".encode()
                out += f"data {len(content)}\n".encode() + content + b"\n"
            out += b"\n"
            self.ncommits += 1
        self._git("fast-import", "--quiet", "--date-format=raw", stdin=bytes(out))

    def initial(self, nfiles: int) -> None:
        """One commit adding `nfiles` files spread over a two-level tree."""
        leaves = max(1, math.ceil(nfiles / FILES_PER_DIR))
        tops = max(1, math.ceil(math.sqrt(leaves)))
        self.files = [
            f"d{(i // FILES_PER_DIR) % tops:03d}/s{(i // FILES_PER_DIR) // tops:03d}/"
            f"f{i % FILES_PER_DIR:02d}.txt"
            for i in range(nfiles)
        ]
        changes = [(path, self._content(i)) for i, path in enumerate(self.files)]
        self._stream([(f"initial import of {nfiles} files", changes)])

    def edits_history(self, ncommits: int, per_commit: int = 3) -> None:
        """`ncommits` commits, each editing `per_commit` existing files."""
        batch: list[tuple[str, list[tuple[str, bytes]]]] = []
        for _ in range(ncommits):
            if self.rng.random() < 0.5:
                # Edits in one directory, as most real commits are.
                first = self.rng.randrange(len(self.files))
                first -= first % FILES_PER_DIR
                span = range(first, min(first + FILES_PER_DIR, len(self.files)))
                picked = self.rng.sample(span, min(per_commit, len(span)))
            else:
                picked = self.rng.sample(
                    range(len(self.files)), min(per_commit, len(self.files))
                )
            changes = [(self.files[i], self._edit(i)) for i in sorted(picked)]
            batch.append((f"edit {self.ncommits + len(batch)}", changes))
            if len(batch) >= 2000:
                self._stream(batch)
                batch = []
        if batch:
            self._stream(batch)

    def touch_many(self, nfiles: int) -> None:
        """One commit editing `nfiles` existing files."""
        picked = self.rng.sample(range(len(self.files)), min(nfiles, len(self.files)))
        changes = [(self.files[i], self._edit(i)) for i in sorted(picked)]
        self._stream([(f"touch {len(changes)} files", changes)])

    def large_file(self, size: int, path: str = "assets/large.bin") -> None:
        """One commit adding a file of `size` incompressible bytes."""
        self._stream([(f"add a {size} byte file", [(path, self.rng.randbytes(size))])])

    def wide_dir(self, nentries: int, directory: str = "wide") -> None:
        """One commit adding `nentries` small files to a single directory."""
        changes = [
            (f"{directory}/e{i:06d}.txt", f"entry {i} of {self.seed}\n".encode())
            for i in range(nentries)
        ]
        self._stream([(f"add {nentries} entries to {directory}", changes)])

    def edit_in_dir(self, directory: str, entry: int) -> None:
        """One commit changing a single entry of a directory made by wide_dir."""
        content = f"entry {entry} of {self.seed}, edit {self.ncommits}\n".encode()
        self._stream(
            [(f"edit {directory} entry {entry}", [(f"{directory}/e{entry:06d}.txt", content)])]
        )

    # -- facts -----------------------------------------------------------

    def head(self) -> str:
        return self._git("rev-parse", f"refs/heads/{self.branch}").strip()

    def repack(self) -> None:
        self._git("repack", "-a", "-d", "--quiet")

    def stats(self) -> dict[str, int]:
        raw = dict(
            line.split(": ", 1)
            for line in self._git("count-objects", "-v").splitlines()
        )
        return {
            "objects": int(raw["in-pack"]) + int(raw["count"]),
            "pack_kib": int(raw["size-pack"]),
            "commits": self.ncommits,
        }
