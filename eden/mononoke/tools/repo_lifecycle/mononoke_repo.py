#!/usr/bin/env python3
# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""Repository lifecycle commands for a Mononoke deployment.

    mononoke_repo.py [MONONOKE ARGS...] verify --repo NAME
    mononoke_repo.py [MONONOKE ARGS...] import-git --repo NAME --source URL
    mononoke_repo.py compare-git SOURCE_DIR OTHER_DIR

MONONOKE ARGS are the flags the deployment's Mononoke tools take to find
their config (--config, --deployment, ...). Everything before the command
name is passed to `admin`, `walker` and `gitimport` as it is.

Each command runs the open source tools through the repo's stores, so it
works with any metadata database and blobstore the config names.
"""

import argparse
import http.server
import json
import os
import re
import shutil
import subprocess
import sys
import threading
import time
from pathlib import Path
from typing import Dict, Iterable, Iterator, List, NamedTuple, Optional, Sequence, Tuple

COMMANDS = ("verify", "import-git", "compare-git")
GIT_SCHEME = 3
SHA256_RE = re.compile(r"^[0-9a-f]{64}$")
DEFAULT_REFSPECS = ("+refs/heads/*:refs/heads/*", "+refs/tags/*:refs/tags/*")


class Failure(Exception):
    """A stage failed; the message says which and why."""


class StageResult(NamedTuple):
    name: str
    seconds: float
    max_rss_kb: int
    detail: str


class Runner:
    """Runs the stages of a command, logging each to its own file."""

    def __init__(self, work_dir: Path, mononoke_args: Sequence[str]):
        self.work_dir = work_dir
        self.log_dir = work_dir / "logs"
        self.log_dir.mkdir(parents=True, exist_ok=True)
        self.mononoke_args = list(mononoke_args)
        if not any(a.startswith("--cache-mode") for a in self.mononoke_args):
            # Open source builds have no other cache.
            self.mononoke_args.append("--cache-mode=disabled")
        self.stages: List[StageResult] = []
        self._stage = ""
        self._started = 0.0
        self._max_rss_kb = 0

    def tool(self, name: str) -> str:
        """The path of a Mononoke tool or of git."""
        env = "GIT" if name == "git" else "MONONOKE_" + name.upper()
        return os.environ.get(env) or name

    def mononoke(self, tool: str, *args: str) -> List[str]:
        return [self.tool(tool), *self.mononoke_args, *args]

    def begin(self, stage: str) -> None:
        self._stage, self._started, self._max_rss_kb = stage, time.monotonic(), 0
        print(f"[{stage}] ...", flush=True)

    def end(self, detail: str = "") -> None:
        seconds = time.monotonic() - self._started
        self.stages.append(StageResult(self._stage, seconds, self._max_rss_kb, detail))
        rss = f", peak {self._max_rss_kb // 1024} MiB" if self._max_rss_kb else ""
        print(
            f"[{self._stage}] ok in {seconds:.1f}s{rss}{': ' + detail if detail else ''}",
            flush=True,
        )

    def run(
        self,
        argv: Sequence[str],
        cwd: Optional[Path] = None,
        capture: bool = False,
        check: bool = True,
        env: Optional[Dict[str, str]] = None,
    ) -> Tuple[int, str]:
        """Run a command of the current stage. Its output goes to the stage's
        log; with `capture`, stdout is returned instead."""
        log_path = self.log_dir / f"{self._stage}.log"
        with open(log_path, "ab") as log:
            log.write(("$ " + " ".join(argv) + "\n").encode())
            log.flush()
            try:
                proc = subprocess.Popen(
                    argv,
                    cwd=cwd,
                    env=env,
                    stdin=subprocess.DEVNULL,
                    stdout=subprocess.PIPE if capture else log,
                    stderr=log,
                )
            except OSError as e:
                raise Failure(f"{self._stage}: cannot run {argv[0]}: {e}")
            out = b""
            if capture:
                with proc.stdout:
                    out = proc.stdout.read()
            _, status, usage = os.wait4(proc.pid, 0)
            proc.returncode = os.waitstatus_to_exitcode(status)
            self._max_rss_kb = max(self._max_rss_kb, usage.ru_maxrss)
        if check and proc.returncode != 0:
            raise Failure(
                f"{self._stage}: {Path(argv[0]).name} exited with {proc.returncode}\n"
                f"{tail(log_path)}\n(log: {log_path})"
            )
        return proc.returncode, out.decode(errors="replace")

    def write_report(self, path: Path, extra: Dict[str, object]) -> None:
        report = dict(extra)
        report["stages"] = [s._asdict() for s in self.stages]
        path.write_text(json.dumps(report, indent=2) + "\n")


def tail(path: Path, lines: int = 15) -> str:
    text = path.read_text(errors="replace").splitlines()
    return "\n".join("    " + line for line in text[-lines:])


def split_args(argv: Sequence[str]) -> Tuple[List[str], List[str]]:
    """Split the command line into the Mononoke args and the command with
    its own args: the command is the first argument that names one."""
    for i, arg in enumerate(argv):
        if arg in COMMANDS:
            return list(argv[:i]), list(argv[i:])
    return [], list(argv)


# Repo config and state, read through the admin tool.


class RepoConfig(NamedTuple):
    is_git: bool
    interprets_lfs_pointers: bool
    # Whether refs are refused on commits that add a path differing only by
    # case from another one.
    refuses_case_conflicts: bool


def parse_repo_config(text: str) -> RepoConfig:
    """Read what `admin config show --json` prints."""
    config = json.loads(text)
    repo_config = config.get("repo_config") or {}
    git_configs = repo_config.get("git_configs") or {}
    pushrebase = repo_config.get("pushrebase") or {}
    return RepoConfig(
        is_git=config.get("default_commit_identity_scheme") == GIT_SCHEME,
        interprets_lfs_pointers=bool(git_configs.get("git_lfs_interpret_pointers")),
        # On unless the config turns it off.
        refuses_case_conflicts=pushrebase.get("casefolding_check") is not False,
    )


def repo_config(runner: Runner, repo: str) -> RepoConfig:
    argv = ["admin", "config", "show", "--repo", repo, "--json"]
    return parse_repo_config(runner.run(runner.mononoke(*argv), capture=True)[1])


def parse_derived_check(text: str) -> Dict[str, int]:
    """Read what `admin derived-data-check` prints: for each derived data
    type the repo has enabled, how many bookmark commits lack it."""
    lacking = {}
    for line in text.splitlines():
        name, _, state = line.partition(": ")
        match = re.match(r"not derived for (\d+) of ", state)
        if state == "derived" or match:
            lacking[name] = int(match.group(1)) if match else 0
    return lacking


def derived_check(runner: Runner, repo: str) -> Dict[str, int]:
    argv = runner.mononoke("admin", "derived-data-check", "-R", repo)
    code, out = runner.run(argv, capture=True, check=False)
    lacking = parse_derived_check(out)
    if code != 0 and not any(lacking.values()):
        log = runner.log_dir / f"{runner._stage}.log"
        raise Failure(f"{runner._stage}: derived-data-check failed\n{tail(log)}")
    return lacking


def derives_git_data(derived_data_types: Iterable[str]) -> bool:
    """Whether the Git server can serve a repo with these types enabled."""
    types = set(derived_data_types)
    return "git_commits" in types and any(
        t.startswith("git_delta_manifests") for t in types
    )


def has_bookmarks(runner: Runner, repo: str) -> bool:
    _, out = runner.run(
        runner.mononoke("admin", "bookmarks", "-R", repo, "list", "--limit", "1"),
        capture=True,
    )
    return bool(out.strip())


def git_head(runner: Runner, repo: str) -> Optional[str]:
    """The branch the repo's `HEAD` symbolic ref names, if it has one."""
    argv = ["admin", "git-symref", "-R", repo, "get", "--symref-name", "HEAD"]
    _, out = runner.run(runner.mononoke(*argv), capture=True)
    match = re.search(r"points to branch (\S+)", out)
    return match.group(1) if match else None


def source_of_truth(runner: Runner, repo: str) -> str:
    """The Git source of truth of the repo, or `not set`."""
    _, out = runner.run(
        runner.mononoke("admin", "git-source-of-truth", "-R", repo, "show"),
        capture=True,
    )
    return out.strip().rsplit(": ", 1)[-1]


# Git helpers.


def git_env(repo_dir: Path) -> Dict[str, str]:
    """An environment in which git finds a repository in `repo_dir` or
    nowhere. Without it, git run in a directory that is not a repository
    acts on whichever repository encloses that directory."""
    ceilings = [str(repo_dir.resolve().parent)]
    ceilings += filter(None, [os.environ.get("GIT_CEILING_DIRECTORIES")])
    return {**os.environ, "GIT_CEILING_DIRECTORIES": os.pathsep.join(ceilings)}


def git(
    runner: Runner,
    repo_dir: Path,
    *args: str,
    capture: bool = False,
    check: bool = True,
) -> Tuple[int, str]:
    argv = [runner.tool("git"), "-C", str(repo_dir), *args]
    return runner.run(argv, capture=capture, check=check, env=git_env(repo_dir))


def list_refs(runner: Runner, repo_dir: Path) -> Dict[str, str]:
    """Every ref of a repository with the object it names, tags unpeeled."""
    _, out = git(
        runner,
        repo_dir,
        "for-each-ref",
        "--format=%(refname) %(objectname)",
        capture=True,
    )
    return dict(line.split(" ", 1) for line in out.splitlines())


def head_ref(runner: Runner, repo_dir: Path) -> str:
    """The ref `HEAD` names, or an empty string if it is detached."""
    code, out = git(
        runner, repo_dir, "symbolic-ref", "-q", "HEAD", capture=True, check=False
    )
    return out.strip() if code == 0 else ""


def write_object_list(runner: Runner, repo_dir: Path, out_path: Path) -> int:
    """Write the sorted ids of every object reachable from any ref."""
    rev_list = [
        runner.tool("git"),
        "-C",
        str(repo_dir),
        "rev-list",
        "--objects",
        "--all",
        "--no-object-names",
    ]
    with open(out_path, "wb") as out:
        lister = subprocess.Popen(
            rev_list, stdout=subprocess.PIPE, env=git_env(repo_dir)
        )
        sorter = subprocess.Popen(
            ["sort", "-u"],
            stdin=lister.stdout,
            stdout=out,
            env={**os.environ, "LC_ALL": "C"},
        )
        lister.stdout.close()
        if sorter.wait() != 0 or lister.wait() != 0:
            raise Failure(f"cannot list the objects of {repo_dir}")
    with open(out_path, "rb") as f:
        return sum(1 for _ in f)


def path_prefixes(path: str) -> Iterator[str]:
    """`a/b/c` gives `a`, `a/b` and `a/b/c`."""
    end = path.find("/")
    while end != -1:
        yield path[:end]
        end = path.find("/", end + 1)
    yield path


def added_paths(runner: Runner, repo_dir: Path) -> Iterator[Tuple[str, List[str]]]:
    """The commits reachable from a ref that have paths their first parent
    lacks, with those paths."""
    argv = [runner.tool("git"), "-C", str(repo_dir), "-c", "core.quotePath=false"]
    argv += ["log", "--all", "--root", "--diff-merges=first-parent", "--no-renames"]
    argv += ["--diff-filter=A", "--name-only", "-z", "--format=%x01%H%x02"]
    lister = subprocess.Popen(argv, stdout=subprocess.PIPE, env=git_env(repo_dir))
    try:
        pending = b""
        while True:
            chunk = lister.stdout.read(1 << 20)
            *records, pending = (pending + chunk).split(b"\x01")
            if not chunk:
                records.append(pending)
            for record in records:
                commit, _, names = record.partition(b"\x02")
                # The header ends with a NUL and a newline, each path with a NUL.
                names = names[2:] if names.startswith(b"\0\n") else names
                paths = names.decode(errors="surrogateescape").split("\0")
                if commit:
                    yield commit.decode(), [path for path in paths if path]
            if not chunk:
                break
        if lister.wait() != 0:
            raise Failure(f"cannot list the history of {repo_dir}")
    finally:
        lister.stdout.close()
        if lister.poll() is None:
            lister.kill()
            lister.wait()


def find_case_conflict(
    runner: Runner, repo_dir: Path
) -> Optional[Tuple[str, str, str]]:
    """A commit reachable from a ref whose tree has two paths that differ
    only by case, with the paths, if there is one."""
    # Two such paths were each added by some commit.
    first_spelling: Dict[str, str] = {}
    clashing: Dict[str, set] = {}
    for _, paths in added_paths(runner, repo_dir):
        for path in paths:
            for prefix in path_prefixes(path):
                first = first_spelling.setdefault(prefix.lower(), prefix)
                if first != prefix:
                    clashing.setdefault(prefix.lower(), {first}).add(prefix)
    if not clashing:
        return None
    del first_spelling
    # The first commit that has both adds one of them to its first parent.
    argv = [runner.tool("git"), "-C", str(repo_dir), "cat-file", "--batch-check"]
    pipes = {"stdin": subprocess.PIPE, "stdout": subprocess.PIPE}
    with subprocess.Popen(argv, env=git_env(repo_dir), **pipes) as checker:
        for commit, paths in added_paths(runner, repo_dir):
            for path in paths:
                for prefix in path_prefixes(path):
                    for other in clashing.get(prefix.lower(), ()):
                        if other == prefix or "\n" in other:
                            continue
                        query = f"{commit}:{other}\n"
                        checker.stdin.write(query.encode(errors="surrogateescape"))
                        checker.stdin.flush()
                        if not checker.stdout.readline().endswith(b" missing\n"):
                            return commit, other, prefix
    return None


def sorted_diff(left: Iterable[str], right: Iterable[str]) -> Iterator[Tuple[str, str]]:
    """Merge two sorted streams, yielding (`-`, line) for lines only in
    `left` and (`+`, line) for lines only in `right`."""
    left, right = iter(left), iter(right)
    a, b = next(left, None), next(right, None)
    while a is not None or b is not None:
        if b is None or (a is not None and a < b):
            yield "-", a
            a = next(left, None)
        elif a is None or b < a:
            yield "+", b
            b = next(right, None)
        else:
            a, b = next(left, None), next(right, None)


def compare_git(
    runner: Runner, source: Path, other: Path, compare_head: bool = True
) -> str:
    """Fail unless `other` has the refs and reachable objects of `source`,
    no more and no fewer. Returns a summary."""
    problems = []
    source_refs, other_refs = list_refs(runner, source), list_refs(runner, other)
    for name in sorted(set(source_refs) | set(other_refs)):
        want, got = source_refs.get(name), other_refs.get(name)
        if want != got:
            problems.append(
                f"ref {name}: source {want or 'absent'}, other {got or 'absent'}"
            )
    if compare_head and head_ref(runner, source) != head_ref(runner, other):
        problems.append(
            f"HEAD: source {head_ref(runner, source)!r}, other {head_ref(runner, other)!r}"
        )

    scratch = runner.work_dir / "compare"
    scratch.mkdir(parents=True, exist_ok=True)
    source_count = write_object_list(runner, source, scratch / "source.objects")
    other_count = write_object_list(runner, other, scratch / "other.objects")
    with open(scratch / "source.objects") as a, open(scratch / "other.objects") as b:
        differing = 0
        for side, line in sorted_diff(a, b):
            differing += 1
            if differing <= 10:
                where = "missing from other" if side == "-" else "only in other"
                problems.append(f"object {line.strip()} {where}")
    if differing > 10:
        problems.append(f"... {differing} objects differ in all")
    if problems:
        raise Failure(
            f"{other} differs from {source}:\n"
            + "\n".join("    " + p for p in problems[:40])
        )
    return f"{len(source_refs)} refs and {source_count} objects identical"


# verify


def verify(
    runner: Runner,
    repo: str,
    derive: bool,
    walk: bool,
    git_bundle: bool,
    keep_unpacked: bool = False,
) -> Optional[Path]:
    """Fail unless everything reachable from the repo's bookmarks is stored
    and readable, and every enabled derived data type is derived for it.
    With `keep_unpacked`, returns the bare Git repository unpacked from the
    repo's bundle, if one was made."""
    runner.begin("config")
    config = repo_config(runner, repo)
    populated = has_bookmarks(runner, repo)
    runner.end(f"{'git' if config.is_git else 'non-git'} repo")
    if not populated:
        print(f"{repo} has no bookmarks: nothing to verify")
        return None

    if derive:
        runner.begin("derive")
        argv = ["derived-data", "-R", repo, "derive", "--all-types", "--all-bookmarks"]
        runner.run(runner.mononoke("admin", *argv))
        runner.end()

    runner.begin("derived")
    lacking = derived_check(runner, repo)
    if any(lacking.values()):
        names = ", ".join(sorted(name for name, count in lacking.items() if count))
        raise Failure(f"derived: bookmark commits lack derived data: {names}")
    runner.end(f"{len(lacking)} types derived for every bookmark")

    if walk:
        runner.begin("walk")
        argv = runner.mononoke(
            "walker",
            "--repo-name",
            repo,
            "scrub",
            "-q",
            "--walk-root",
            "PublishedBookmarks",
            "-I",
            "deep",
            "-i",
            "all",
        )
        runner.run(argv)
        seen = re.findall(
            r"Seen,Loaded: (\d+),(\d+)",
            (runner.log_dir / "walk.log").read_text(errors="replace"),
        )
        runner.end(f"{seen[-1][1]} nodes loaded" if seen else "")

    if not (git_bundle and derives_git_data(lacking)):
        return None
    # The walker does not know Git objects. A bundle of every ref reads all
    # of them, through the code that serves a clone.
    runner.begin("git-bundle")
    if git_head(runner, repo) is None:
        if config.is_git:
            raise Failure(
                f"git-bundle: {repo} has no HEAD symbolic ref, which a bundle needs; "
                f"`admin bootstrap-repo -R {repo}` creates it"
            )
        runner.end("skipped: the repo has no HEAD symbolic ref")
        return None
    scratch = runner.work_dir / "bundle"
    shutil.rmtree(scratch, ignore_errors=True)
    scratch.mkdir(parents=True)
    bundle, unpacked = scratch / "repo.bundle", scratch / "repo.git"
    runner.run(
        runner.mononoke(
            "admin", "git-bundle", "create", "from-repo", "-R", repo, "-o", str(bundle)
        )
    )
    runner.run([runner.tool("git"), "init", "-q", "--bare", str(unpacked)])
    git(runner, unpacked, "bundle", "verify", "-q", str(bundle))
    git(runner, unpacked, "fetch", "-q", str(bundle), "+refs/*:refs/*")
    git(runner, unpacked, "fsck", "--strict", "--no-dangling")
    size = bundle.stat().st_size
    bundle.unlink()
    runner.end(f"bundle of {size} bytes unpacks and passes fsck")
    if keep_unpacked:
        return unpacked
    shutil.rmtree(scratch, ignore_errors=True)
    return None


# import-git


class LfsObjectServer:
    """Serves the LFS objects of a Git repository over loopback HTTP as
    `GET /<sha256>`, the form `gitimport --lfs-server` reads."""

    def __init__(self, objects_dir: Path):
        objects_dir = Path(objects_dir)

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_GET(self) -> None:
                oid = self.path.lstrip("/")
                path = objects_dir / oid[0:2] / oid[2:4] / oid
                if not SHA256_RE.match(oid) or not path.is_file():
                    self.send_error(404)
                    return
                self.send_response(200)
                self.send_header("Content-Length", str(path.stat().st_size))
                self.end_headers()
                with open(path, "rb") as f:
                    shutil.copyfileobj(f, self.wfile)

            def log_message(self, *args: object) -> None:
                pass

        self._server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.url = f"http://127.0.0.1:{self._server.server_address[1]}"

    def __enter__(self) -> "LfsObjectServer":
        threading.Thread(target=self._server.serve_forever, daemon=True).start()
        return self

    def __exit__(self, *exc: object) -> None:
        self._server.shutdown()
        self._server.server_close()


def fetch_source(
    runner: Runner, source: str, mirror: Path, refspecs: Sequence[str]
) -> Tuple[str, str]:
    """Bring a bare copy of the source up to date, with exactly the refs the
    refspecs name. Returns a summary and the ref the source's HEAD names,
    which is empty if it names none."""
    if os.path.exists(source):
        source = os.path.abspath(source)
    if not (mirror / "HEAD").exists():
        runner.run([runner.tool("git"), "init", "-q", "--bare", str(mirror)])
        git(runner, mirror, "remote", "add", "origin", source)
    git(runner, mirror, "remote", "set-url", "origin", source)
    git(runner, mirror, "config", "--unset-all", "remote.origin.fetch", check=False)
    for refspec in refspecs:
        git(runner, mirror, "config", "--add", "remote.origin.fetch", refspec)
    git(runner, mirror, "fetch", "--prune", "--no-tags", "--force", "origin")
    # A clone checks out the branch the source's HEAD names.
    _, out = git(
        runner, mirror, "ls-remote", "--symref", "origin", "HEAD", capture=True
    )
    match = re.search(r"^ref: (\S+)\s+HEAD$", out, re.MULTILINE)
    head = match.group(1) if match else ""
    if head:
        git(runner, mirror, "symbolic-ref", "HEAD", head)
    refs = list_refs(runner, mirror)
    if not refs:
        raise Failure(f"fetch: {source} has no refs matching {' '.join(refspecs)}")
    _, commits = git(runner, mirror, "rev-list", "--all", "--count", capture=True)
    tags = sum(1 for name in refs if name.startswith("refs/tags/"))
    return (
        f"{commits.strip()} commits, {len(refs)} refs ({tags} tags), HEAD {head or 'names no ref'}",
        head,
    )


def gitimport_needs_service(mononoke_args: Sequence[str]) -> bool:
    """Whether to tell gitimport which service to load a deployment as. Left
    to itself it loads its own, which a deployment need not define; the
    admin tool and the walker load COMMAND."""

    def has(flag: str) -> bool:
        return any(a == flag or a.startswith(flag + "=") for a in mononoke_args)

    return has("--deployment") and not has("--service")


def import_git(runner: Runner, args: argparse.Namespace) -> None:
    repo = args.repo
    mirror = runner.work_dir / "source.git"

    runner.begin("fetch")
    summary, head = fetch_source(
        runner, args.source, mirror, args.refspec or DEFAULT_REFSPECS
    )
    runner.end(summary)

    runner.begin("check")
    config = repo_config(runner, repo)
    if not derives_git_data(derived_check(runner, repo)):
        raise Failure(
            f"check: {repo} does not derive Git data (git_commits and git_delta_manifests_v3), "
            "so Git clients could not read what is imported"
        )
    state = source_of_truth(runner, repo)
    detail = f"source of truth: {state}"
    if state == "mononoke" and not args.force:
        if has_bookmarks(runner, repo):
            raise Failure(
                f"check: {repo} accepts pushes (its source of truth is mononoke), and an import replaces "
                f"its refs with the source's. Lock it with `admin git-source-of-truth -R {repo} set locked`, "
                "or pass --force"
            )
        # Nothing to replace yet. Nobody may push while the refs are set.
        argv = ["admin", "git-source-of-truth", "-R", repo, "set", "locked"]
        runner.run(runner.mononoke(*argv))
        detail += ", locked for the import"
    if config.refuses_case_conflicts and not args.no_case_check:
        # Found now rather than when the refs are set, after the commits.
        conflict = find_case_conflict(runner, mirror)
        if conflict:
            commit, first, second = conflict
            raise Failure(
                f"check: commit {commit} of the source has both {first!r} and {second!r}, which differ "
                f"only by case. {repo} refuses refs on such commits. To import them, set "
                "pushrebase.casefolding_check to false in the repo's config, or list the paths in "
                "pushrebase.casefolding_check_excluded_paths and pass --no-case-check"
            )
        detail += ", no paths that differ only by case"
    runner.end(detail)

    lfs_args: List[str] = []
    lfs_server = None
    if args.lfs_url:
        lfs_args = ["--lfs-server", args.lfs_url]
    elif config.interprets_lfs_pointers:
        runner.begin("lfs-fetch")
        # git-lfs fails if the source lacks an object a pointer names.
        complete = not args.allow_dangling_lfs_pointers
        code, _ = git(runner, mirror, "lfs", "fetch", "--all", "origin", check=complete)
        objects = mirror / "lfs" / "objects"
        count = (
            sum(1 for p in objects.rglob("*") if p.is_file()) if objects.is_dir() else 0
        )
        missing = ", some are missing from the source" if code != 0 else ""
        runner.end(f"{count} LFS objects{missing}")
        lfs_server = LfsObjectServer(objects)
        lfs_args = ["--lfs-server", lfs_server.url]
    else:
        print(
            f"{repo} does not interpret LFS pointers: pointer files are imported as plain files"
        )
    if args.allow_dangling_lfs_pointers:
        lfs_args.append("--allow-dangling-lfs-pointers")

    runner.begin("import")
    argv = runner.mononoke("gitimport")
    if gitimport_needs_service(runner.mononoke_args):
        argv += ["--service", "COMMAND"]
    argv += [
        "--repo-name",
        repo,
        "--git-command-path",
        shutil.which(runner.tool("git")) or runner.tool("git"),
    ]
    argv += [
        str(mirror),
        "--generate-bookmarks",
        "--allow-content-refs",
        "--suppress-ref-mapping",
    ]
    # Refs of the repo become those of the source, as in a mirror.
    argv += ["--bypass-non-fast-forward"]
    if not head:
        argv += ["--skip-head-symref"]
    if not args.no_prune:
        argv += ["--cleanup-mononoke-bookmarks"]
    if args.concurrency:
        argv += ["--concurrency", str(args.concurrency)]
    argv += lfs_args + args.gitimport_arg + ["full-repo"]
    # gitimport runs git in the mirror.
    if lfs_server:
        with lfs_server:
            runner.run(argv, env=git_env(mirror))
    else:
        runner.run(argv, env=git_env(mirror))
    if config.is_git and git_head(runner, repo) is None:
        # The source's HEAD names no ref, and a clone needs one that does.
        symref = ["--symref-name", "HEAD", "--ref-name", args.default_branch]
        argv = ["admin", "git-symref", "-R", repo, "create", *symref]
        runner.run(runner.mononoke(*argv, "--ref-type", "branch"))
    runner.end()

    unpacked = verify(
        runner,
        repo,
        derive=True,
        walk=not args.no_walk,
        git_bundle=True,
        keep_unpacked=True,
    )
    runner.begin("compare")
    if unpacked is None:
        raise Failure(f"compare: there is no bundle of {repo} to compare")
    # A bundle carries the value of HEAD, not the ref it names.
    summary = compare_git(runner, mirror, unpacked, compare_head=False)
    stored_head = git_head(runner, repo)
    if head.startswith("refs/heads/") and head != f"refs/heads/{stored_head}":
        raise Failure(
            f"compare: HEAD of the source is {head}, of {repo} refs/heads/{stored_head}"
        )
    runner.end(summary)
    shutil.rmtree(unpacked.parent, ignore_errors=True)

    if args.clone_url:
        runner.begin("clone")
        clone = runner.work_dir / "clone.git"
        shutil.rmtree(clone, ignore_errors=True)
        configs = [arg for kv in args.git_config for arg in ("-c", kv)]
        runner.run(
            [
                runner.tool("git"),
                *configs,
                "clone",
                "-q",
                "--mirror",
                args.clone_url,
                str(clone),
            ]
        )
        git(runner, clone, "fsck", "--strict", "--no-dangling")
        runner.end(compare_git(runner, mirror, clone))
        shutil.rmtree(clone, ignore_errors=True)

    if args.mirror or not config.is_git:
        state = source_of_truth(runner, repo)
        if state != "mononoke":
            print(
                f"{repo} is closed to Git pushes (source of truth: {state}); "
                f"open it with `admin git-source-of-truth -R {repo} set mononoke`"
            )
    else:
        runner.begin("open")
        runner.run(runner.mononoke("admin", "bootstrap-repo", "-R", repo))
        # Bootstrap leaves a state someone chose, such as `locked`, alone.
        if source_of_truth(runner, repo) != "mononoke":
            argv = ["admin", "git-source-of-truth", "-R", repo, "set", "mononoke"]
            runner.run(runner.mononoke(*argv))
        runner.end(f"source of truth: {source_of_truth(runner, repo)}")


def main(argv: Sequence[str]) -> int:
    mononoke_args, rest = split_args(argv)
    parser = argparse.ArgumentParser(
        prog="mononoke_repo.py [MONONOKE ARGS...]",
        description=__doc__,
        formatter_class=argparse.RawTextHelpFormatter,
    )
    commands = parser.add_subparsers(dest="command", required=True)

    p = commands.add_parser("verify", help="check that a repo's data is complete")
    p.add_argument("--repo", required=True, help="name of the repo")
    p.add_argument(
        "--work-dir",
        type=Path,
        help="directory for logs and scratch files (default: ./verify-REPO)",
    )
    p.add_argument(
        "--no-derive",
        action="store_true",
        help="fail on underived data instead of deriving it",
    )
    p.add_argument(
        "--no-walk", action="store_true", help="skip the walk over every stored object"
    )
    p.add_argument(
        "--no-git-bundle",
        action="store_true",
        help="skip bundling and unpacking a Git repo",
    )

    p = commands.add_parser(
        "import-git", help="import a Git repository into a repo of the config"
    )
    p.add_argument("--repo", required=True, help="name of the target repo")
    p.add_argument(
        "--source", required=True, help="URL or path of the Git repository to import"
    )
    p.add_argument(
        "--work-dir",
        type=Path,
        help="directory kept between runs (default: ./import-REPO)",
    )
    p.add_argument(
        "--refspec", action="append", help="refs to import (default: branches and tags)"
    )
    p.add_argument(
        "--mirror",
        action="store_true",
        help="leave the repo closed to pushes after the import",
    )
    p.add_argument(
        "--default-branch",
        default="main",
        help="branch HEAD names when the source's HEAD names none (default: main)",
    )
    p.add_argument(
        "--force", action="store_true", help="import into a repo that accepts pushes"
    )
    p.add_argument(
        "--no-prune",
        action="store_true",
        help="keep bookmarks the source does not have",
    )
    p.add_argument(
        "--no-walk", action="store_true", help="skip the walk over every stored object"
    )
    p.add_argument(
        "--no-case-check",
        action="store_true",
        help="do not look for paths that differ only by case before importing",
    )
    p.add_argument("--concurrency", type=int, help="commits gitimport imports at once")
    p.add_argument(
        "--lfs-url",
        help="fetch LFS objects from this server (GET URL/SHA256) instead of the source",
    )
    p.add_argument(
        "--allow-dangling-lfs-pointers",
        action="store_true",
        help="import LFS pointers without objects",
    )
    p.add_argument(
        "--gitimport-arg",
        action="append",
        default=[],
        help="extra argument for gitimport",
    )
    p.add_argument(
        "--clone-url",
        help="also clone the repo from this URL of the Git server and compare it",
    )
    p.add_argument(
        "--git-config",
        action="append",
        default=[],
        help="KEY=VALUE for the clone, such as http.sslCert",
    )

    p = commands.add_parser(
        "compare-git", help="compare the refs and objects of two local Git repositories"
    )
    p.add_argument("source", type=Path)
    p.add_argument("other", type=Path)
    p.add_argument(
        "--work-dir",
        type=Path,
        help="directory for scratch files (default: ./compare-git)",
    )

    args = parser.parse_args(rest)
    name = getattr(args, "repo", "git").replace("/", "_")
    work_dir = (
        args.work_dir or Path(f"{args.command.split('-')[0]}-{name}")
    ).absolute()
    runner = Runner(work_dir, mononoke_args)
    error = None
    try:
        if args.command == "verify":
            verify(
                runner,
                args.repo,
                not args.no_derive,
                not args.no_walk,
                not args.no_git_bundle,
            )
        elif args.command == "import-git":
            import_git(runner, args)
        else:
            runner.begin("compare")
            runner.end(
                compare_git(runner, args.source.absolute(), args.other.absolute())
            )
    except Failure as failure:
        error = str(failure)
    runner.write_report(
        work_dir / "report.json",
        {"command": args.command, "argv": list(rest), "error": error},
    )
    if error:
        print(f"FAILED {error}", file=sys.stderr)
        return 1
    print(f"PASSED {args.command}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
