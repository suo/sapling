# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""Deterministic synthetic repositories.

A corpus is a `git fast-import` stream plus a short plumbing script, so the
same parameters produce the same object IDs with any git version and no
network. Each shape below is one kind of awkwardness; `build` combines any
set of them into one repository.
"""

from __future__ import annotations

import dataclasses
import hashlib

from .errors import HarnessError, ScenarioFailure
from .gitclient import Git

EPOCH = 1_700_000_000
AUTHOR = b"Corpus Author <author@example.com>"
COMMITTER = b"Corpus Committer <committer@example.com>"
EMPTY_TREE = "4b825dc642cb6eb9a060e54bf8d69288fbee4904"


@dataclasses.dataclass
class Params:
    """Sizes of the shapes. Defaults are small enough for every run."""

    commits: int = 400
    files: int = 60
    branches: int = 12
    tags: int = 10
    large_file_kb: int = 4096
    lfs_file_kb: int = 512
    seed: str = "conformance-corpus-v1"


@dataclasses.dataclass
class Corpus:
    stream: bytes
    script: str
    lfs_objects: dict[str, bytes]
    shapes: tuple[str, ...]

    def fingerprint(self) -> str:
        h = hashlib.sha256(self.stream)
        h.update(self.script.encode())
        for oid in sorted(self.lfs_objects):
            h.update(oid.encode())
        return h.hexdigest()


def noise(seed: str, size: int) -> bytes:
    """`size` incompressible bytes determined by `seed`."""
    return hashlib.shake_256(seed.encode()).digest(size)


def pick(seed: str, n: int) -> int:
    """A deterministic number in [0, n)."""
    return int.from_bytes(hashlib.sha256(seed.encode()).digest()[:8], "big") % n


SAFE_PATH_BYTES = frozenset(
    b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789._/-"
)


def quote_path(path: bytes) -> bytes:
    """A path as fast-import reads it: bare when plain, else C-quoted."""
    if path and all(b in SAFE_PATH_BYTES for b in path):
        return path
    out = bytearray(b'"')
    for b in path:
        if b in (0x22, 0x5C):
            out += b"\\" + bytes([b])
        elif b < 0x20 or b >= 0x7F:
            out += b"\\%03o" % b
        else:
            out.append(b)
    return bytes(out + b'"')


class Stream:
    """Writer of a fast-import stream."""

    def __init__(self, prefix: str = ""):
        self.chunks: list[bytes] = []
        self.marks = 0
        self.tips: dict[str, int] = {}
        self.clock = EPOCH
        self.prefix = prefix
        self.script: list[str] = []
        self.lfs_objects: dict[str, bytes] = {}

    def head(self, name: str) -> str:
        return f"refs/heads/{self.prefix}{name}"

    def tagref(self, name: str) -> str:
        return f"refs/tags/{self.prefix}{name}"

    def tick(self) -> bytes:
        self.clock += 60
        return b"%d +0000" % self.clock

    def blob(self, data: bytes) -> int:
        self.marks += 1
        self.chunks.append(
            b"blob\nmark :%d\ndata %d\n%s\n" % (self.marks, len(data), data)
        )
        return self.marks

    def commit(
        self,
        branch: str,
        message: str | bytes,
        ops: list[tuple] = (),
        *,
        parents: list[int] | None = None,
        author: bytes = AUTHOR,
        committer: bytes = COMMITTER,
        when: bytes | None = None,
    ) -> int:
        """Add a commit to `branch`.

        `parents` defaults to the branch tip (a root commit when the branch
        is new). Each op is ("M", mode, blob mark or object id, path) or
        ("D", path).
        """
        ref = self.head(branch)
        if parents is None:
            parents = [self.tips[ref]] if ref in self.tips else []
        when = when or self.tick()
        msg = message.encode() if isinstance(message, str) else message
        self.marks += 1
        out = [
            b"commit %s\nmark :%d\n" % (ref.encode(), self.marks),
            b"author %s %s\ncommitter %s %s\n" % (author, when, committer, when),
            b"data %d\n%s\n" % (len(msg), msg),
        ]
        if parents:
            out.append(b"from :%d\n" % parents[0])
            out += [b"merge :%d\n" % p for p in parents[1:]]
        elif ref in self.tips:
            raise HarnessError(f"root commit on existing branch {branch}")
        for op in ops:
            if op[0] == "D":
                out.append(b"D %s\n" % quote_path(_bytes(op[1])))
            else:
                _, mode, what, path = op
                target = b":%d" % what if isinstance(what, int) else what.encode()
                out.append(
                    b"M %s %s %s\n" % (mode.encode(), target, quote_path(_bytes(path)))
                )
        out.append(b"\n")
        self.chunks.append(b"".join(out))
        self.tips[ref] = self.marks
        return self.marks

    def branch(self, name: str, at: int) -> None:
        ref = self.head(name)
        self.chunks.append(b"reset %s\nfrom :%d\n\n" % (ref.encode(), at))
        self.tips[ref] = at

    def light_tag(self, name: str, at: int) -> None:
        self.chunks.append(b"reset %s\nfrom :%d\n\n" % (self.tagref(name).encode(), at))

    def tag(self, name: str, at: int, message: str) -> None:
        msg = message.encode()
        # fast-import writes the tag under refs/tags/<name>.
        short = (self.prefix + name).encode()
        self.chunks.append(
            b"tag %s\nfrom :%d\ntagger %s %s\ndata %d\n%s\n"
            % (short, at, COMMITTER, self.tick(), len(msg), msg)
        )

    def sh(self, line: str) -> None:
        """A plumbing command to run in the repository after the import."""
        self.script.append(line)


def _bytes(value: str | bytes) -> bytes:
    return value.encode() if isinstance(value, str) else value


# -- shapes ---------------------------------------------------------------


def shape_history(s: Stream, p: Params) -> list[int]:
    """A long linear history on `main`: edits, additions, deletions, renames."""
    files: dict[str, list[str]] = {}
    marks = []
    for i in range(p.commits):
        ops = []
        seed = f"{p.seed}:history:{i}"
        if i == 0:
            for j in range(p.files):
                path = f"src/mod{j % 7}/file{j}.txt"
                # The seed is part of the content, so corpora with different
                # seeds share no objects.
                files[path] = [
                    f"{path} line {k} of {p.seed}\n" for k in range(5 + j % 20)
                ]
                ops.append(("M", "100644", s.blob("".join(files[path]).encode()), path))
            ops.append(("M", "100644", s.blob(b"# corpus\n"), "README.md"))
        else:
            paths = sorted(files)
            for n in range(1 + pick(seed + ":n", 3)):
                path = paths[pick(f"{seed}:edit:{n}", len(paths))]
                files[path].append(f"commit {i} edit {n}\n")
                ops.append(("M", "100644", s.blob("".join(files[path]).encode()), path))
            if i % 10 == 0:
                path = f"src/mod{i % 7}/added{i}.txt"
                files[path] = [f"added in commit {i}\n"]
                ops.append(("M", "100644", s.blob("".join(files[path]).encode()), path))
            if i % 25 == 0 and len(paths) > 8:
                gone = paths[pick(seed + ":del", len(paths))]
                if not any(op[-1] == gone for op in ops):
                    del files[gone]
                    ops.append(("D", gone))
            if i % 30 == 0:
                old = sorted(files)[pick(seed + ":mv", len(files))]
                if not any(op[-1] == old for op in ops):
                    new = old.replace(".txt", f".moved{i}.txt")
                    files[new] = files.pop(old)
                    ops.append(("D", old))
                    ops.append(
                        ("M", "100644", s.blob("".join(files[new]).encode()), new)
                    )
        marks.append(
            s.commit("main", f"history: commit {i}\n\nBody of commit {i}.\n", ops)
        )
    return marks


def shape_refs(s: Stream, p: Params, history: list[int]) -> None:
    """Many branches and tags, with awkward but legal ASCII names."""
    names = [
        "user/name/topic",
        "UPPER",
        "with.dot",
        "release/1.x",
        "a/b/c/d/e/deep",
        "plus+sign",
        "at@sign",
        "comma,name",
    ]
    for i in range(p.branches):
        name = names[i] if i < len(names) else f"feature/n{i}"
        at = history[pick(f"{p.seed}:branch:{i}", len(history))]
        s.branch(name, at)
        for c in range(1 + i % 3):
            blob = s.blob(f"branch {name} commit {c}\n".encode())
            s.commit(
                name,
                f"{name}: commit {c}\n",
                [("M", "100644", blob, f"branches/{i}.txt")],
            )
    for i in range(p.tags):
        at = history[pick(f"{p.seed}:tag:{i}", len(history))]
        s.light_tag(f"v0.{i}", at)
        s.tag(f"release-{i}", at, f"Release {i}\n\nAnnotated tag number {i}.\n")
    s.light_tag("v1.0.0-rc.1+build.5", history[-1])


def shape_refs_unicode(s: Stream, p: Params) -> None:
    """Branch and tag names outside ASCII, which git stores as UTF-8."""
    blob = s.blob("ünïcode\n".encode())
    tip = s.commit(
        "feature/ünïcode",
        "Branch with a non-ASCII name\n",
        [("M", "100644", blob, "file")],
    )
    s.branch("日本語/ブランチ", tip)
    s.light_tag("ünïcode-light", tip)
    s.tag("ünïcode-tag", tip, "Tag with a non-ASCII name.\n")


def shape_merges(s: Stream, p: Params, history: list[int]) -> None:
    """Two-parent, criss-cross, octopus and content-changing merges."""
    base = history[len(history) // 2]
    tips = {}
    for side in ("a", "b", "c"):
        s.branch(f"merge/{side}", base)
        for c in range(2):
            blob = s.blob(f"side {side} change {c}\n".encode())
            tips[side] = s.commit(
                f"merge/{side}",
                f"merge side {side} {c}\n",
                [("M", "100644", blob, f"merge/{side}.txt")],
            )
    ab = s.commit("merge/a", "Merge b into a\n", parents=[tips["a"], tips["b"]])
    ba = s.commit("merge/b", "Merge a into b\n", parents=[tips["b"], tips["a"]])
    # Criss-cross: both merges have two merge bases.
    s.commit("merge/a", "Merge b into a again\n", parents=[ab, ba])
    s.branch("merge/octopus", tips["a"])
    s.commit(
        "merge/octopus", "Octopus merge\n", parents=[tips["a"], tips["b"], tips["c"]]
    )
    s.branch("merge/evil", ab)
    blob = s.blob(b"only in the merge commit\n")
    s.commit(
        "merge/evil",
        "Merge with its own change\n",
        [("M", "100644", blob, "merge/resolved.txt")],
        parents=[ab, tips["c"]],
    )


def shape_submodules(s: Stream, p: Params) -> None:
    """Gitlinks with .gitmodules: added, moved to a new commit, removed."""
    modules = (
        b'[submodule "vendor/lib"]\n\tpath = vendor/lib\n'
        b"\turl = https://example.com/vendor/lib.git\n"
    )
    readme = s.blob(b"superproject\n")
    one = hashlib.sha1(b"submodule commit one").hexdigest()
    two = hashlib.sha1(b"submodule commit two").hexdigest()
    s.commit(
        "submodules",
        "Add a submodule\n",
        [
            ("M", "100644", readme, "README"),
            ("M", "100644", s.blob(modules), ".gitmodules"),
            ("M", "160000", one, "vendor/lib"),
        ],
    )
    s.commit(
        "submodules", "Update the submodule\n", [("M", "160000", two, "vendor/lib")]
    )
    s.light_tag("submodule-pinned", s.tips[s.head("submodules")])
    s.commit(
        "submodules",
        "Remove the submodule\n",
        [("D", "vendor/lib"), ("D", ".gitmodules")],
    )


def lfs_pointer(data: bytes) -> tuple[str, bytes]:
    oid = hashlib.sha256(data).hexdigest()
    text = f"version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize {len(data)}\n"
    return oid, text.encode()


def shape_lfs(s: Stream, p: Params) -> None:
    """Files stored through git-lfs, including a new version of one."""
    attrs = s.blob(b"*.bin filter=lfs diff=lfs merge=lfs -text\n")
    ops = [("M", "100644", attrs, ".gitattributes")]
    for name, size in (("a", p.lfs_file_kb), ("b", p.lfs_file_kb // 4), ("empty", 0)):
        data = noise(f"{p.seed}:lfs:{name}", size * 1024)
        if not data:
            # git-lfs stores empty files as empty blobs, not pointers.
            ops.append(("M", "100644", s.blob(b""), f"assets/{name}.bin"))
            continue
        oid, pointer = lfs_pointer(data)
        s.lfs_objects[oid] = data
        ops.append(("M", "100644", s.blob(pointer), f"assets/{name}.bin"))
    s.commit("lfs", "Add LFS files\n", ops)
    data = noise(f"{p.seed}:lfs:a2", p.lfs_file_kb * 1024 + 17)
    oid, pointer = lfs_pointer(data)
    s.lfs_objects[oid] = data
    s.commit(
        "lfs",
        "Update an LFS file\n",
        [("M", "100644", s.blob(pointer), "assets/a.bin")],
    )


def shape_large(s: Stream, p: Params) -> None:
    """Large blobs: incompressible, highly compressible, and a small edit."""
    size = p.large_file_kb * 1024
    rand = noise(f"{p.seed}:large", size)
    s.commit(
        "large",
        "Add large files\n",
        [
            ("M", "100644", s.blob(rand), "big/random.dat"),
            (
                "M",
                "100644",
                s.blob(b"0123456789abcdef" * (size // 4)),
                "big/repeat.dat",
            ),
            (
                "M",
                "100644",
                s.blob(b"".join(b"line %d\n" % i for i in range(size // 64))),
                "big/lines.txt",
            ),
        ],
    )
    edited = rand[: size // 2] + b"EDITED" + rand[size // 2 + 6 :]
    s.commit(
        "large",
        "Edit a few bytes of a large file\n",
        [("M", "100644", s.blob(edited), "big/random.dat")],
    )


def shape_modes(s: Stream, p: Params) -> None:
    """Executables and symlinks, and files changing between kinds."""
    script = s.blob(b"#!/bin/sh\necho run\n")
    s.commit(
        "modes",
        "Add files of each mode\n",
        [
            ("M", "100755", script, "bin/run.sh"),
            ("M", "100644", s.blob(b"plain\n"), "plain.txt"),
            ("M", "120000", s.blob(b"bin/run.sh"), "link-to-file"),
            ("M", "120000", s.blob(b"bin"), "link-to-dir"),
            ("M", "120000", s.blob(b"does/not/exist"), "link-dangling"),
            ("M", "120000", s.blob(b"/etc/hostname"), "link-absolute"),
            ("M", "120000", s.blob(b"../outside"), "link-escaping"),
        ],
    )
    s.commit(
        "modes",
        "Make a file executable\n",
        [("M", "100755", s.blob(b"plain\n"), "plain.txt")],
    )
    s.commit(
        "modes",
        "Turn a file into a symlink\n",
        [("M", "120000", s.blob(b"link-to-file"), "plain.txt")],
    )
    s.commit(
        "modes",
        "Turn a symlink into a file\n",
        [("M", "100644", s.blob(b"now a file\n"), "link-to-dir")],
    )
    s.commit(
        "modes", "Drop the executable bit\n", [("M", "100644", script, "bin/run.sh")]
    )


NAMES: list[str | bytes] = [
    "spaces in name.txt",
    " leading space",
    "trailing space ",
    "dir with space/file",
    "-leading-dash",
    "--double-dash",
    "-rf",
    "dir/-n",
    "ünïcödé.txt",
    "u\u0308nicode-decomposed.txt",
    "日本語/ファイル.txt",
    "emoji-🚀.txt",
    "Ελληνικά.txt",
    "عربى.txt",
    "Case/README",
    "case/readme",
    "CASE/ReadMe",
    "dup/File.txt",
    "dup/file.txt",
    "dup/FILE.TXT",
    "semi;colon",
    'quote"double',
    "quote'single",
    "back\\slash",
    "star*",
    "question?",
    "brackets[1]",
    "curly{a,b}",
    "dollar$HOME",
    "amp&ersand",
    "hash#",
    "percent%20",
    "tab\there",
    "pipe|",
    "colon:",
    "tilde~",
    "caret^",
    "at@{0}",
    "plus+",
    "equals=",
    "comma,",
    "paren(s)",
    "bang!",
    "back`tick",
    "less<greater>",
    ".hidden",
    "...",
    ".gitignore",
    "CON",
    "nul.txt",
    "trailing.dot.",
    "x" * 200,
    "/".join(f"d{i}" for i in range(30)) + "/deep.txt",
]

NAMES_BYTES: list[bytes] = [
    b"latin1-\xe9.txt",
    b"invalid-utf8-\xff\xfe",
    b"new\nline",
    b"carriage\rreturn",
    b"bell\x07",
    b"escape\x1b[31m",
    b"del\x7f",
]


def shape_names(s: Stream, p: Params) -> None:
    """Unusual file names: unicode, spaces, leading dashes, case-only pairs."""
    ops = [
        ("M", "100644", s.blob(b"content of %d\n" % i), name)
        for i, name in enumerate(NAMES)
    ]
    s.commit("names", "Add files with unusual names\n", ops)
    s.commit(
        "names",
        "Edit one of each pair\n",
        [
            ("M", "100644", s.blob(b"edited\n"), "dup/file.txt"),
            ("M", "100644", s.blob(b"edited\n"), "-rf"),
            ("D", "Case/README"),
        ],
    )


def shape_names_bytes(s: Stream, p: Params) -> None:
    """File names that are not valid UTF-8 or hold control characters."""
    ops = [
        ("M", "100644", s.blob(b"bytes %d\n" % i), n) for i, n in enumerate(NAMES_BYTES)
    ]
    s.commit("names-bytes", "Add files with non-text names\n", ops)


def shape_empty(s: Stream, p: Params) -> None:
    """Empty commits: an empty root, repeats of a tree, an empty message."""
    s.commit("empty", "Empty root commit\n")
    blob = s.blob(b"something\n")
    s.commit("empty", "Add a file\n", [("M", "100644", blob, "file")])
    s.commit("empty", "Empty commit one\n")
    s.commit("empty", "Empty commit two\n")
    s.commit("empty", b"")
    s.commit("empty", "Remove everything\n", [("D", "file")])


def shape_raw(s: Stream, p: Params) -> None:
    """Commit and tag objects fast-import cannot write: extra headers, odd dates.

    Their bytes must survive unchanged for the IDs to match.
    """
    h, t = s.head, s.tagref
    lines = [
        "tree=$(git mktree </dev/null)",
        # A signed commit: the signature is opaque to the server.
        "c1=$(printf '%s\\n' \"tree $tree\" "
        "'author Signed Author <signed@example.com> 1700000100 +0530' "
        "'committer Signed Author <signed@example.com> 1700000100 +0530' "
        "'gpgsig -----BEGIN PGP SIGNATURE-----' ' ' ' iQEzBAABCAAdFiEEconformance' "
        "' =AAAA' ' -----END PGP SIGNATURE-----' '' 'Signed commit' "
        "| git hash-object -t commit -w --stdin)",
        # Latin-1 message with an encoding header.
        "c2=$(printf 'tree %s\\nparent %s\\nauthor Jos\\351 <jose@example.com> 1700000200 -0330\\n"
        "committer Jos\\351 <jose@example.com> 1700000200 -0330\\nencoding ISO-8859-1\\n\\n"
        'Caf\\351 commit\\n\' "$tree" "$c1" | git hash-object -t commit -w --stdin)',
        # No trailing newline, CRLF body, odd time zones, date before 2001.
        "c3=$(printf 'tree %s\\nparent %s\\nauthor Old Timer <old@example.com> 915148800 +1345\\n"
        "committer Old Timer <old@example.com> 915148800 -1200\\n\\n"
        'Subject line\\r\\n\\r\\nBody with CRLF\\r\\nand no final newline\' "$tree" "$c2" '
        "| git hash-object -t commit -w --stdin)",
        f"git update-ref {h('raw')} \"$c3\"",
        # Tags of a tree, of a blob, and of another tag.
        "blob=$(printf 'tagged blob\\n' | git hash-object -w --stdin)",
        "mk() { printf 'object %s\\ntype %s\\ntag %s\\ntagger Tagger <tagger@example.com> "
        '1700000300 +0000\\n\\n%s\\n\' "$1" "$2" "$3" "$4" | git hash-object -t tag -w --stdin; }',
        f"git update-ref {t('raw-tree')} $(mk \"$tree\" tree raw-tree 'Tag of a tree')",
        f"git update-ref {t('raw-blob')} $(mk \"$blob\" blob raw-blob 'Tag of a blob')",
        "inner=$(mk \"$c1\" commit raw-inner 'Inner tag')",
        f"git update-ref {t('raw-nested')} $(mk \"$inner\" tag raw-nested 'Tag of a tag')",
    ]
    for line in lines:
        s.sh(line)


# Shapes in dependency order. `history` is the base of `refs` and `merges`.
SHAPES = (
    "history",
    "refs",
    "refs-unicode",
    "merges",
    "submodules",
    "lfs",
    "large",
    "modes",
    "names",
    "names-bytes",
    "empty",
    "raw",
)
BASELINE = ("history", "refs", "merges")


def build(
    shapes: tuple[str, ...], params: Params | None = None, prefix: str = ""
) -> Corpus:
    """A corpus holding `shapes`, with every ref under `prefix`."""
    p = params or Params()
    unknown = set(shapes) - set(SHAPES)
    if unknown:
        raise HarnessError(f"unknown corpus shapes: {sorted(unknown)}")
    s = Stream(prefix)
    history: list[int] = []
    if {"history", "refs", "merges"} & set(shapes):
        history = shape_history(s, p)
    simple = {
        "refs-unicode": shape_refs_unicode,
        "submodules": shape_submodules,
        "lfs": shape_lfs,
        "large": shape_large,
        "modes": shape_modes,
        "names": shape_names,
        "names-bytes": shape_names_bytes,
        "empty": shape_empty,
        "raw": shape_raw,
    }
    for shape in SHAPES:
        if shape not in shapes:
            continue
        if shape == "refs":
            shape_refs(s, p, history)
        elif shape == "merges":
            shape_merges(s, p, history)
        elif shape in simple:
            simple[shape](s, p)
    s.chunks.append(b"done\n")
    return Corpus(
        b"".join(s.chunks), "\n".join(s.script), dict(s.lfs_objects), tuple(shapes)
    )


def digest(refs: dict[str, str], objects: set[str]) -> str:
    """One hash over a repository's refs and reachable object IDs."""
    h = hashlib.sha256()
    for ref in sorted(refs):
        h.update(f"{ref} {refs[ref]}\n".encode())
    for oid in sorted(objects):
        h.update(f"{oid}\n".encode())
    return h.hexdigest()


# digest() of build(SHAPES) with default parameters, whatever git built it.
# It changes only when the corpus is changed on purpose.
FULL_DIGEST = "701de7a4f8923548b54b43de4207123390502ebd1c6709c7327d2500cca94283"


def materialize(git: Git, corpus: Corpus, name: str) -> str:
    """Create the corpus as a repository in the client's workspace."""
    repo = git.ws.path(name)
    git("init", "--quiet", repo)
    stream = git.ws.write(f"{name}.fast-import", corpus.stream)
    git.sh(
        ["sh", "-c", f"git fast-import --quiet --done < '{stream}'"],
        cwd=repo,
        what="git fast-import",
    )
    if corpus.script:
        script = git.ws.write(f"{name}.sh", "set -e\n" + corpus.script + "\n")
        git.sh(["sh", script], cwd=repo, what="corpus plumbing script")
    for oid, data in corpus.lfs_objects.items():
        path = git.container.host_path(
            f"{repo}/.git/lfs/objects/{oid[:2]}/{oid[2:4]}/{oid}"
        )
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(data)
    if corpus.lfs_objects:
        git("-C", repo, "lfs", "install", "--local")
    git.ws.host(f"{name}.fast-import").unlink()
    try:
        git.fsck(repo)
    except ScenarioFailure as e:
        raise HarnessError(f"the generated corpus does not pass fsck: {e}")
    return repo
