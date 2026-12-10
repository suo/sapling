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

Passwords and tokens are read from files (--source-password-file,
--clone-password-file) or from git's own configuration, reach git through
its environment, and are kept out of command lines, logs and reports. The
work directory is private to the user who runs the command.
"""

import argparse
import fcntl
import http.server
import json
import os
import re
import secrets as token_source
import shutil
import signal
import subprocess
import sys
import threading
import time
import urllib.parse
from pathlib import Path
from typing import Dict, Iterable, Iterator, List, NamedTuple, Optional, Sequence, Tuple

COMMANDS = ("verify", "import-git", "compare-git")
GIT_SCHEME = 3
SHA256_RE = re.compile(r"^[0-9a-f]{64}$")
BOOKMARK_RE = re.compile(
    r"^(?:bonsai=([0-9a-f]{64}) git=([0-9a-f]{40})|([0-9a-f]{64})) (.+)$"
)
DEFAULT_REFSPECS = ("+refs/heads/*:refs/heads/*", "+refs/tags/*:refs/tags/*")
URL_USERINFO_RE = re.compile(r"\b([A-Za-z][A-Za-z0-9+.-]*://)[^/@\s]+@")
# Git servers keep the symbolic refs of a repo they loaded unless this is on.
SYMREF_CACHE_KNOB = "scm/mononoke:disable_git_symbolic_refs_caching"
# The longest bookmark name the bookmarks table holds.
MAX_BOOKMARK_NAME = 512
# What `git fsck` calls tree entries that cannot be imported, or that make
# the result fail the same check.
UNIMPORTABLE = {
    "hasDot": "a tree entry named `.`",
    "hasDotdot": "a tree entry named `..`",
    "hasDotgit": "a tree entry named `.git`",
}


class Failure(Exception):
    """A stage failed; the message says which and why."""


class Interrupted(Failure):
    def __init__(self, signum: int):
        name = signal.Signals(signum).name
        super().__init__(f"interrupted by {name}; the tools it ran were stopped")
        self.signum = signum


class Secrets:
    """Values that must not reach a log, a report or the terminal."""

    def __init__(self) -> None:
        self._values: List[str] = []

    def add(self, value: Optional[str]) -> None:
        # A shorter value would blank ordinary words.
        if value and len(value) >= 4 and value not in self._values:
            self._values.append(value)
            self._values.sort(key=len, reverse=True)

    def scrub(self, text: str) -> str:
        text = URL_USERINFO_RE.sub(r"\1***@", text)
        for value in self._values:
            text = text.replace(value, "***")
        return text

    def scrub_bytes(self, data: bytes) -> bytes:
        return self.scrub(data.decode(errors="surrogateescape")).encode(
            errors="surrogateescape"
        )


class StageResult(NamedTuple):
    name: str
    seconds: float
    max_rss_kb: int
    detail: str


class Runner:
    """Runs the stages of a command, logging each to its own file."""

    def __init__(
        self,
        work_dir: Path,
        mononoke_args: Sequence[str],
        secrets: Optional[Secrets] = None,
        tool_umask: Optional[int] = None,
    ):
        self.work_dir = work_dir
        self.log_dir = work_dir / "logs"
        self.log_dir.mkdir(parents=True, exist_ok=True)
        # It holds a copy of the source and what the tools printed.
        os.chmod(work_dir, 0o700)
        self.mononoke_args = list(mononoke_args)
        if not any(a.startswith("--cache-mode") for a in self.mononoke_args):
            # The tools need to be told; this mode needs nothing else set up.
            self.mononoke_args.append("--cache-mode=disabled")
        self.secrets = secrets or Secrets()
        # The umask the Mononoke tools run with: what they write may be
        # shared with the servers, unlike the work directory.
        self.tool_umask = tool_umask
        self.stages: List[StageResult] = []
        self.report: Dict[str, object] = {}
        self._stage = ""
        self._started = 0.0
        self._max_rss_kb = 0
        self._lock_fd: Optional[int] = None

    def lock(self) -> None:
        """Take the work directory for this run and the tools it starts,
        which keep it until they exit, even if this process is killed."""
        fd = os.open(self.work_dir / "lock", os.O_RDWR | os.O_CREAT, 0o600)
        try:
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            os.close(fd)
            raise Failure(
                f"{self.work_dir} is in use by another run, or by tools that an interrupted "
                "run left behind; wait for them to finish"
            )
        os.set_inheritable(fd, True)
        self._lock_fd = fd

    def unlock(self) -> None:
        if self._lock_fd is not None:
            os.close(self._lock_fd)
            self._lock_fd = None

    def tool(self, name: str) -> str:
        """The path of a Mononoke tool or of git."""
        env = "GIT" if name == "git" else "MONONOKE_" + name.upper()
        return os.environ.get(env) or name

    def mononoke(self, tool: str, *args: str) -> List[str]:
        return [self.tool(tool), *self.mononoke_args, *args]

    def say(self, text: str, error: bool = False) -> None:
        out = sys.stderr if error else sys.stdout
        print(self.secrets.scrub(text), file=out, flush=True)

    def begin(self, stage: str) -> None:
        self._stage, self._started, self._max_rss_kb = stage, time.monotonic(), 0
        self.say(f"[{stage}] ...")

    def end(self, detail: str = "") -> None:
        seconds = time.monotonic() - self._started
        detail = self.secrets.scrub(detail)
        self.stages.append(StageResult(self._stage, seconds, self._max_rss_kb, detail))
        rss = f", peak {self._max_rss_kb // 1024} MiB" if self._max_rss_kb else ""
        self.say(
            f"[{self._stage}] ok in {seconds:.1f}s{rss}{': ' + detail if detail else ''}"
        )

    @property
    def stage(self) -> str:
        return self._stage

    def run(
        self,
        argv: Sequence[str],
        capture: bool = False,
        check: bool = True,
        env: Optional[Dict[str, str]] = None,
        merge_stderr: bool = False,
        stdin: Optional[bytes] = None,
    ) -> Tuple[int, str]:
        """Run a command of the current stage. What it prints goes to the
        stage's log, without secrets; with `capture`, stdout is returned
        instead, and with `merge_stderr` stderr as well as being logged."""
        log_path = self.log_dir / f"{self._stage}.log"
        tools = {self.tool(name) for name in ("admin", "walker", "gitimport")}
        umask = self.tool_umask if argv[0] in tools else None
        logged = merge_stderr or not capture
        out = bytearray()
        with open(log_path, "ab") as log:
            log.write(self.secrets.scrub_bytes(("$ " + " ".join(argv) + "\n").encode()))
            log.flush()

            def copy(stream, keep: bool) -> None:
                with stream:
                    for line in stream:
                        log.write(self.secrets.scrub_bytes(line))
                        log.flush()
                        if keep:
                            out.extend(line)

            def feed(stream) -> None:
                try:
                    with stream:
                        stream.write(stdin)
                except BrokenPipeError:
                    pass

            try:
                proc = subprocess.Popen(
                    argv,
                    env=env,
                    stdin=subprocess.DEVNULL if stdin is None else subprocess.PIPE,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.STDOUT if logged else subprocess.PIPE,
                    # Its own process group, so that it can be stopped with
                    # everything it started.
                    start_new_session=True,
                    pass_fds=() if self._lock_fd is None else (self._lock_fd,),
                    umask=-1 if umask is None else umask,
                )
            except OSError as e:
                raise Failure(f"{self._stage}: cannot run {argv[0]}: {e}")
            try:
                helpers = []
                if stdin is not None:
                    helpers.append(threading.Thread(target=feed, args=(proc.stdin,)))
                if not logged:
                    helpers.append(
                        threading.Thread(target=copy, args=(proc.stderr, False))
                    )
                for helper in helpers:
                    helper.start()
                if logged:
                    copy(proc.stdout, capture)
                else:
                    with proc.stdout:
                        out.extend(proc.stdout.read())
                for helper in helpers:
                    helper.join()
                _, status, usage = os.wait4(proc.pid, 0)
            except BaseException:
                self._stop(proc)
                raise
            proc.returncode = os.waitstatus_to_exitcode(status)
            self._max_rss_kb = max(self._max_rss_kb, usage.ru_maxrss)
        if check and proc.returncode != 0:
            raise Failure(
                f"{self._stage}: {Path(argv[0]).name} exited with {proc.returncode}\n"
                f"{tail(log_path)}\n(log: {log_path})"
            )
        return proc.returncode, out.decode(errors="replace")

    def _stop(self, proc: subprocess.Popen) -> None:
        """Stop a command and what it started, and wait until it is gone."""
        for sig, patience in ((signal.SIGTERM, 30.0), (signal.SIGKILL, None)):
            try:
                os.killpg(proc.pid, sig)
            except (ProcessLookupError, PermissionError):
                pass
            deadline = None if patience is None else time.monotonic() + patience
            while True:
                try:
                    pid, _, _ = os.wait4(
                        proc.pid, 0 if deadline is None else os.WNOHANG
                    )
                except ChildProcessError:
                    pid = proc.pid
                if pid:
                    proc.returncode = -int(sig)
                    for stream in (proc.stdin, proc.stdout, proc.stderr):
                        if stream:
                            stream.close()
                    return
                if time.monotonic() >= deadline:
                    break
                time.sleep(0.1)

    def write_report(self, path: Path, extra: Dict[str, object]) -> None:
        report = {**extra, **self.report}
        report["stages"] = [s._asdict() for s in self.stages]
        path.write_text(self.secrets.scrub(json.dumps(report, indent=2)) + "\n")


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


def check_branch_name(name: str) -> None:
    """Fail unless a branch may be named this: what `git check-ref-format`
    accepts, in ASCII, which is all a bookmark name can hold."""
    parts = name.split("/")
    if (
        not name
        or name == "@"
        or name.startswith("-")
        or name.endswith(".")
        or ".." in name
        or "@{" in name
        or any(not 0x20 < ord(c) < 0x7F or c in "~^:?*[\\" for c in name)
        or any(not p or p.startswith(".") or p.endswith(".lock") for p in parts)
    ):
        raise Failure(f"{name!r} is not a valid branch name")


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


def derived_check(
    runner: Runner, repo: str, thorough: bool = False, deep: bool = False
) -> Dict[str, int]:
    """For each derived data type the repo has enabled, how many bookmark
    commits lack it. With `thorough`, fails unless each type is also
    recorded for every ancestor of the bookmarks, and its data can be read
    for the bookmarks, where the admin tool knows how to (`deep`: all of it)."""
    argv = runner.mononoke("admin", "derived-data-check", "-R", repo)
    if thorough:
        argv += ["--history", "--read"] + (["--deep"] if deep else [])
    code, out = runner.run(argv, capture=True, check=False, merge_stderr=True)
    lacking = parse_derived_check(out)
    runner.report["derived_types_read"] = out.count(": read: ok")
    if not thorough and (code == 0 or any(lacking.values())):
        return lacking
    names = sorted(name for name, count in lacking.items() if count)
    if names:
        raise Failure(
            f"{runner.stage}: bookmark commits lack derived data: {', '.join(names)}"
        )
    problems = [
        line
        for line in out.splitlines()
        if ": history: not derived" in line or ": read: FAILED" in line
    ]
    if problems:
        raise Failure(
            f"{runner.stage}: derived data is recorded but missing:\n"
            + "\n".join("    " + line for line in problems[:20])
            + "\n`admin derived-data -R REPO derive --rederive -T TYPE -i COMMIT` writes "
            "the data of a commit again"
        )
    if code != 0:
        log = runner.log_dir / f"{runner.stage}.log"
        raise Failure(f"{runner.stage}: derived-data-check failed\n{tail(log)}")
    return lacking


def derives_git_data(derived_data_types: Iterable[str]) -> bool:
    """Whether the Git server can serve a repo with these types enabled."""
    types = set(derived_data_types)
    return "git_commits" in types and any(
        t.startswith("git_delta_manifests") for t in types
    )


def has_bookmarks(runner: Runner, repo: str) -> bool:
    _, out = runner.run(
        runner.mononoke(
            "admin", "bookmarks", "-R", repo, "list", "--fresh", "--limit", "1"
        ),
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


class RepoRef(NamedTuple):
    """Where a bookmark of a repo is: its commit, and the Git id of that
    commit, which is empty if it has none."""

    bonsai: str
    git: str


def parse_repo_refs(text: str) -> Dict[str, RepoRef]:
    """Read what `admin bookmarks list -S bonsai,git` prints: every
    bookmark, as the Git ref it is served as."""
    refs = {}
    for line in text.splitlines():
        match = BOOKMARK_RE.match(line)
        if not match:
            raise Failure(f"cannot read the bookmark listing: {line!r}")
        bonsai, git_id, bonsai_alone, name = match.groups()
        refs["refs/" + name] = RepoRef(bonsai or bonsai_alone, git_id or "")
    return refs


def repo_refs(runner: Runner, repo: str) -> Dict[str, RepoRef]:
    """Every bookmark of the repo, as the store has it now."""
    argv = ["admin", "bookmarks", "-R", repo, "list", "--fresh", "-S", "bonsai,git"]
    _, out = runner.run(runner.mononoke(*argv, "--limit", str(10**9)), capture=True)
    return parse_repo_refs(out)


def ref_changes(before: Dict[str, RepoRef], now: Dict[str, RepoRef]) -> List[str]:
    """A line for each ref that is not on the commit it was on."""

    def show(ref: Optional[RepoRef]) -> str:
        return (ref.git or ref.bonsai)[:12] if ref else "absent"

    return [
        f"    {name}: {show(before.get(name))} -> {show(now.get(name))}"
        for name in sorted(set(before) | set(now))
        if before.get(name, RepoRef("", "")).bonsai
        != now.get(name, RepoRef("", "")).bonsai
    ]


# Git helpers.


def add_git_config(
    env: Dict[str, str], entries: Sequence[Tuple[str, str]]
) -> Dict[str, str]:
    """An environment in which git has these config values as well. Unlike
    `-c`, the environment is not shown to other users of the machine."""
    env = dict(env)
    count = int(env.get("GIT_CONFIG_COUNT") or 0)
    for key, value in entries:
        env[f"GIT_CONFIG_KEY_{count}"] = key
        env[f"GIT_CONFIG_VALUE_{count}"] = value
        count += 1
    if entries:
        env["GIT_CONFIG_COUNT"] = str(count)
    return env


class GitAccess:
    """Where a Git repository is, and what git needs to reach it. A user
    name and password in the URL are taken out of it: git gets them from
    its environment, and only for the host of the URL."""

    def __init__(
        self,
        name: str,
        url: str,
        user: Optional[str] = None,
        password: Optional[str] = None,
        config: Sequence[Tuple[str, str]] = (),
    ):
        self.name = name
        self.in_url = False
        match = re.match(r"^(https?://)([^/@]+)@(.*)$", url, re.IGNORECASE)
        if match:
            url_user, _, url_password = match.group(2).partition(":")
            user = user or urllib.parse.unquote(url_user)
            password = password or urllib.parse.unquote(url_password)
            url = match.group(1) + match.group(3)
            self.in_url = True
        self.url = url
        self.user = user
        self.password = password
        self.config = list(config)

    def secrets(self) -> List[str]:
        values = [self.password] + [value for _, value in self.config]
        # A token alone in the URL is its user name.
        if self.in_url and not self.password:
            values.append(self.user)
        return [value for value in values if value]

    def env(self) -> Dict[str, str]:
        env = dict(os.environ)
        env["GIT_TERMINAL_PROMPT"] = "0"
        entries = list(self.config)
        parts = urllib.parse.urlsplit(self.url)
        if (self.user or self.password) and parts.scheme in ("http", "https"):
            prefix = f"MONONOKE_REPO_{self.name}"
            env[prefix + "_USERNAME"] = self.user or ""
            env[prefix + "_PASSWORD"] = self.password or ""
            helper = (
                "!f() { test \"$1\" = get && printf 'username=%s\\npassword=%s\\n' "
                f'"${prefix}_USERNAME" "${prefix}_PASSWORD"; }}; f'
            )
            entries.append(
                (f"credential.{parts.scheme}://{parts.netloc}.helper", helper)
            )
        return add_git_config(env, entries)


def git_env(repo_dir: Path, base: Optional[Dict[str, str]] = None) -> Dict[str, str]:
    """An environment in which git finds a repository in `repo_dir` or
    nowhere. Without it, git run in a directory that is not a repository
    acts on whichever repository encloses that directory."""
    env = dict(os.environ if base is None else base)
    ceilings = [str(repo_dir.resolve().parent)]
    ceilings += filter(None, [env.get("GIT_CEILING_DIRECTORIES")])
    env["GIT_CEILING_DIRECTORIES"] = os.pathsep.join(ceilings)
    return env


def git(
    runner: Runner,
    repo_dir: Path,
    *args: str,
    capture: bool = False,
    check: bool = True,
    env: Optional[Dict[str, str]] = None,
    merge_stderr: bool = False,
    stdin: Optional[bytes] = None,
) -> Tuple[int, str]:
    argv = [runner.tool("git"), "-C", str(repo_dir), *args]
    return runner.run(
        argv,
        capture=capture,
        check=check,
        env=git_env(repo_dir, env),
        merge_stderr=merge_stderr,
        stdin=stdin,
    )


def fsck(
    runner: Runner, repo_dir: Path, ignore: Sequence[str] = ()
) -> Tuple[int, List[Tuple[str, str]]]:
    """Run `git fsck --strict`, not counting these kinds of complaint.
    Returns its exit code and its complaints: (kind, object id)."""
    config = [arg for kind in ignore for arg in ("-c", f"fsck.{kind}=ignore")]
    argv = [*config, "fsck", "--strict", "--no-dangling"]
    code, out = git(
        runner, repo_dir, *argv, capture=True, check=False, merge_stderr=True
    )
    found = re.findall(r"^(?:error|warning) in \w+ ([0-9a-f]+): (\w+):", out, re.M)
    return code, [(kind, oid) for oid, kind in found]


def fsck_or_fail(runner: Runner, repo_dir: Path, ignore: Sequence[str]) -> None:
    code, complaints = fsck(runner, repo_dir, ignore)
    if code != 0:
        kinds = sorted({kind for kind, _ in complaints})
        log = runner.log_dir / f"{runner.stage}.log"
        raise Failure(
            f"{runner.stage}: git fsck --strict fails on {repo_dir}"
            f"{' (' + ', '.join(kinds) + ')' if kinds else ''}\n{tail(log)}"
        )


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


def list_ref_commits(runner: Runner, repo_dir: Path) -> Dict[str, str]:
    """Every ref of a repository with the commit it is on: for an annotated
    tag, the commit it peels to."""
    fmt = "--format=%(refname) %(objectname) %(*objectname)"
    _, out = git(runner, repo_dir, "for-each-ref", fmt, capture=True)
    return {fields[0]: fields[-1] for fields in map(str.split, out.splitlines())}


def write_object_list(
    runner: Runner, repo_dir: Path, out_path: Path, refs: Optional[Iterable[str]] = None
) -> int:
    """Write the sorted ids of every object reachable from any ref, or from
    these refs."""
    argv = [runner.tool("git"), "-C", str(repo_dir)]
    argv += ["rev-list", "--objects", "--no-object-names"]
    names = out_path.with_suffix(".refs")
    names.write_text("".join(ref + "\n" for ref in refs or ()))
    with open(out_path, "wb") as out, open(names, "rb") as stdin:
        lister = subprocess.Popen(
            argv + ["--all" if refs is None else "--stdin"],
            stdin=stdin,
            stdout=subprocess.PIPE,
            env=git_env(repo_dir),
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
    names.unlink()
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
    runner: Runner,
    source: Path,
    other: Path,
    compare_head: bool = True,
    kept: Optional[Dict[str, str]] = None,
) -> str:
    """Fail unless `other` has the refs and reachable objects of `source`,
    no more and no fewer, besides the refs in `kept`. Each of those has to
    be on the commit given for it, and only they may reach objects that the
    source lacks. Returns a summary."""
    kept = kept or {}
    problems = []
    source_refs, other_refs = list_refs(runner, source), list_refs(runner, other)
    other_commits = list_ref_commits(runner, other) if kept else {}
    for name in sorted(set(source_refs) | set(other_refs) | set(kept)):
        if name in kept and name not in source_refs:
            want, got = kept[name], other_commits.get(name)
            if want != got:
                problems.append(
                    f"kept ref {name}: was on {want}, other {got or 'absent'}"
                )
            continue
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
    # What the source's refs reach in `other`; the rest is for the kept refs.
    shared = None if not kept else sorted(set(other_refs) & set(source_refs))
    write_object_list(runner, other, scratch / "other.objects", shared)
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
    summary = f"{len(source_refs)} refs and {source_count} objects identical"
    if kept:
        everything = write_object_list(runner, other, scratch / "other.objects")
        summary += (
            f"; {len(kept)} kept refs unchanged, which alone reach "
            f"{everything - source_count} objects"
        )
    return summary


# verify


def parse_expected_refs(text: str) -> Dict[str, str]:
    """Read lines of an id and a name, as `git ls-remote`, `git show-ref`
    and `admin bookmarks list` print them."""
    expected = {}
    for line in text.splitlines():
        fields = line.split()
        if len(fields) != 2 or line.startswith("#"):
            continue
        value, name = fields
        if name != "HEAD" and not name.endswith("^{}"):
            expected[name] = value
    return expected


def check_expected_refs(
    runner: Runner, repo: str, expected: Dict[str, str], unpacked: Optional[Path]
) -> str:
    """Fail unless the repo has exactly the expected refs: Git refs
    (`refs/...`, with Git ids) or bookmarks (with Bonsai ids)."""
    git_refs = all(name.startswith("refs/") for name in expected)
    if git_refs:
        if unpacked is None:
            raise Failure(
                "refs: there is no Git bundle of the repo to read its refs from"
            )
        actual = list_refs(runner, unpacked)
    else:
        argv = ["admin", "bookmarks", "-R", repo, "list", "--fresh"]
        argv += ["--limit", str(10**9)]
        _, out = runner.run(runner.mononoke(*argv), capture=True)
        actual = {name: value for value, name in map(str.split, out.splitlines())}
    problems = []
    for name in sorted(set(expected) | set(actual)):
        want, got = expected.get(name), actual.get(name)
        if want != got:
            problems.append(
                f"{name}: expected {want or 'absent'}, found {got or 'absent'}"
            )
    if problems:
        more = f"\n    ... {len(problems)} in all" if len(problems) > 20 else ""
        raise Failure(
            "refs: the repo does not have the expected refs:\n"
            + "\n".join("    " + p for p in problems[:20])
            + more
        )
    return f"{len(expected)} {'refs' if git_refs else 'bookmarks'} as expected"


def verify(
    runner: Runner,
    repo: str,
    derive: bool,
    walk: bool,
    git_bundle: bool,
    deep: bool = False,
    allow_empty: bool = False,
    expected_refs: Optional[Dict[str, str]] = None,
    fsck_ignore: Sequence[str] = (),
) -> Optional[Path]:
    """Fail unless everything reachable from the repo's bookmarks is stored
    and readable, and every enabled derived data type is derived for it.
    Returns the bare Git repository unpacked from the repo's bundle, if one
    was made, for the caller to use and remove."""
    runner.begin("config")
    config = repo_config(runner, repo)
    populated = has_bookmarks(runner, repo)
    runner.end(f"{'git' if config.is_git else 'non-git'} repo")
    if not populated:
        if expected_refs or not allow_empty:
            raise Failure(
                f"config: {repo} has no bookmarks, so nothing in it can be verified. "
                "Pass --allow-empty if it is meant to be empty"
            )
        runner.say(f"{repo} has no bookmarks: nothing to verify")
        return None

    if derive:
        runner.begin("derive")
        argv = ["derived-data", "-R", repo, "derive", "--all-types", "--all-bookmarks"]
        runner.run(runner.mononoke("admin", *argv))
        runner.end()

    runner.begin("derived")
    lacking = derived_check(runner, repo, thorough=True, deep=deep)
    runner.end(
        f"{len(lacking)} types derived for every bookmark and its history, "
        f"{runner.report['derived_types_read']} read back{' in full' if deep else ''}"
    )

    if walk:
        runner.begin("walk")
        argv = ["--repo-name", repo, "scrub", "-q", "--walk-root", "PublishedBookmarks"]
        runner.run(runner.mononoke("walker", *argv, "-I", "deep", "-i", "all"))
        seen = re.findall(
            r"Seen,Loaded: (\d+),(\d+)",
            (runner.log_dir / "walk.log").read_text(errors="replace"),
        )
        runner.end(f"{seen[-1][1]} nodes loaded" if seen else "")

    unpacked = None
    if git_bundle and derives_git_data(lacking):
        # The walker does not know Git objects. A bundle of every ref reads
        # all of them, through the code that serves a clone.
        runner.begin("git-bundle")
        if git_head(runner, repo) is None:
            if config.is_git:
                raise Failure(
                    f"git-bundle: {repo} has no HEAD symbolic ref, which a bundle needs; "
                    f"`admin bootstrap-repo -R {repo}` creates it"
                )
            runner.end("skipped: the repo has no HEAD symbolic ref")
        else:
            scratch = runner.work_dir / "bundle"
            shutil.rmtree(scratch, ignore_errors=True)
            scratch.mkdir(parents=True)
            bundle, unpacked = scratch / "repo.bundle", scratch / "repo.git"
            argv = ["git-bundle", "create", "from-repo", "-R", repo, "-o", str(bundle)]
            runner.run(runner.mononoke("admin", *argv))
            init = [runner.tool("git"), "init", "-q", "--bare", str(unpacked)]
            runner.run(init, env=git_env(unpacked))
            git(runner, unpacked, "bundle", "verify", "-q", str(bundle))
            git(runner, unpacked, "fetch", "-q", str(bundle), "+refs/*:refs/*")
            fsck_or_fail(runner, unpacked, fsck_ignore)
            size = bundle.stat().st_size
            bundle.unlink()
            runner.end(f"bundle of {size} bytes unpacks and passes fsck")

    if expected_refs:
        runner.begin("refs")
        runner.end(check_expected_refs(runner, repo, expected_refs, unpacked))
    return unpacked


# import-git


class LfsObjectServer:
    """Serves the LFS objects of a Git repository over loopback HTTP as
    `GET /<token>/<sha256>`, the form `gitimport --lfs-server` reads. Only
    who is given the URL, with its token, can read them."""

    def __init__(self, objects_dir: Path):
        objects_dir = Path(objects_dir)
        prefix = "/" + token_source.token_urlsafe(24) + "/"

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_GET(self) -> None:
                oid = self.path[len(prefix) :]
                path = objects_dir / oid[0:2] / oid[2:4] / oid
                if (
                    not self.path.startswith(prefix)
                    or not SHA256_RE.match(oid)
                    or not path.is_file()
                ):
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
        port = self._server.server_address[1]
        self.url = f"http://127.0.0.1:{port}{prefix}".rstrip("/")

    def __enter__(self) -> "LfsObjectServer":
        threading.Thread(target=self._server.serve_forever, daemon=True).start()
        return self

    def __exit__(self, *exc: object) -> None:
        self._server.shutdown()
        self._server.server_close()


def same_host(endpoint: str, source: str) -> bool:
    """Whether an LFS endpoint is on the host the source repository is on."""
    if os.path.exists(source):
        return endpoint in (Path(source).resolve().as_uri(), "file://" + source)
    there = urllib.parse.urlsplit(endpoint)
    if "://" in source:
        here = urllib.parse.urlsplit(source)
        if here.scheme in ("http", "https"):
            return (here.scheme, here.hostname, here.port) == (
                there.scheme,
                there.hostname,
                there.port,
            )
        return here.hostname == there.hostname
    # user@host:path
    host = source.split(":", 1)[0].rpartition("@")[2]
    return host == there.hostname


def lfs_endpoint(
    runner: Runner, mirror: Path, access: GitAccess, allowed: Optional[str]
) -> str:
    """The LFS server to fetch the source's LFS objects from. The source's
    own files (`.lfsconfig`) can name any server; requests, and whatever
    credentials git adds to them, only go to the source's host or to the
    one the caller allows."""
    if allowed:
        return allowed
    _, out = git(runner, mirror, "lfs", "env", capture=True, env=access.env())
    match = re.search(r"^Endpoint=(\S+)", out, re.MULTILINE)
    if not match:
        raise Failure(f"{runner.stage}: `git lfs env` names no endpoint for the source")
    endpoint = match.group(1)
    if not same_host(endpoint, access.url):
        raise Failure(
            f"{runner.stage}: the source sends LFS requests to {endpoint}, which is not "
            f"where the source is ({access.url}). If its LFS objects are to be fetched "
            f"from there, pass --lfs-endpoint {endpoint}"
        )
    return endpoint


def fetch_lfs_objects(
    runner: Runner,
    mirror: Path,
    access: GitAccess,
    endpoint: str,
    allow_dangling: bool,
) -> Tuple[Path, str]:
    """Download every LFS object of the source into the mirror, from this
    LFS server. Returns the objects' directory and a summary."""
    env = add_git_config(access.env(), [("lfs.url", endpoint)])
    # git-lfs fails if the source lacks an object a pointer names.
    argv = ["lfs", "fetch", "--all", "origin"]
    code, _ = git(runner, mirror, *argv, check=not allow_dangling, env=env)
    objects = mirror / "lfs" / "objects"
    count = sum(1 for p in objects.rglob("*") if p.is_file()) if objects.is_dir() else 0
    missing = ", some are missing from the source" if code != 0 else ""
    return objects, f"{count} LFS objects from {endpoint}{missing}"


def refspec_matches(refspec: str, ref: str) -> bool:
    """Whether fetching with the refspec can produce the ref."""
    _, colon, dst = refspec.lstrip("+").partition(":")
    if refspec.startswith("^") or not colon or not dst:
        return False
    if "*" not in dst:
        return ref == dst
    before, _, after = dst.partition("*")
    return (
        len(ref) >= len(before) + len(after)
        and ref.startswith(before)
        and ref.endswith(after)
    )


def fetch_source(
    runner: Runner, access: GitAccess, mirror: Path, refspecs: Sequence[str]
) -> Tuple[str, str]:
    """Bring a bare copy of the source up to date, with exactly the refs the
    refspecs name. Returns a summary and the branch the source's HEAD
    names, which is empty if it names none."""
    source = access.url
    if os.path.exists(source):
        source = os.path.abspath(source)
    env = access.env()
    if not (mirror / "HEAD").exists():
        init = [runner.tool("git"), "init", "-q", "--bare", str(mirror)]
        runner.run(init, env=git_env(mirror))
    # Set rather than added: an interrupted run may have left any of it.
    git(runner, mirror, "config", "remote.origin.url", source)
    git(runner, mirror, "config", "--unset-all", "remote.origin.fetch", check=False)
    for refspec in refspecs:
        git(runner, mirror, "config", "--add", "remote.origin.fetch", refspec)
    quiet = ["-c", "gc.auto=0", "-c", "maintenance.auto=false"]
    fetch = ["fetch", "--prune", "--no-tags", "--force", "origin"]
    git(runner, mirror, *quiet, *fetch, env=env)
    refs = list_refs(runner, mirror)
    # What a run with other refspecs fetched is not part of this import.
    stale = [r for r in refs if not any(refspec_matches(s, r) for s in refspecs)]
    if stale:
        deletes = "".join(f"delete {ref}\n" for ref in stale).encode()
        git(runner, mirror, "update-ref", "--stdin", stdin=deletes)
        refs = {ref: value for ref, value in refs.items() if ref not in stale}
    if not refs:
        raise Failure(f"fetch: {source} has no refs matching {' '.join(refspecs)}")
    # A clone checks out the branch the source's HEAD names.
    argv = ["ls-remote", "--symref", "origin", "HEAD"]
    _, out = git(runner, mirror, *argv, capture=True, env=env)
    match = re.search(r"^ref: (refs/heads/\S+)\tHEAD$", out, re.MULTILINE)
    head = match.group(1) if match and match.group(1) in refs else ""
    if head:
        git(runner, mirror, "symbolic-ref", "HEAD", head)
    _, commits = git(runner, mirror, "rev-list", "--all", "--count", capture=True)
    tags = sum(1 for name in refs if name.startswith("refs/tags/"))
    return (
        f"{commits.strip()} commits, {len(refs)} refs ({tags} tags), HEAD {head or 'names no ref'}",
        head,
    )


def check_ref_names(refs: Iterable[str]) -> None:
    """Fail if Mononoke cannot store a ref as a bookmark."""
    bad = [
        ref
        for ref in refs
        if not ref.isascii() or len(ref) - len("refs/") > MAX_BOOKMARK_NAME
    ]
    if bad:
        shown = ", ".join(repr(ref) for ref in sorted(bad)[:5])
        raise Failure(
            f"check: Mononoke cannot store {len(bad)} refs of the source, whose names are not "
            f"ASCII or are longer than {MAX_BOOKMARK_NAME} characters: {shown}. Leave them out "
            "with --refspec, or rename them in the source"
        )


def check_source_objects(runner: Runner, mirror: Path) -> List[str]:
    """Fail if the source has objects that cannot be imported. Returns the
    kinds of complaint `git fsck --strict` has about it otherwise, which a
    faithful copy has too."""
    code, complaints = fsck(runner, mirror)
    if code == 0 and not complaints:
        return []
    # fsck reads every object of the mirror, also those that no ref of this
    # run reaches and that are therefore not imported.
    scratch = runner.work_dir / "compare"
    scratch.mkdir(parents=True, exist_ok=True)
    write_object_list(runner, mirror, scratch / "source.objects")
    flagged = {oid for _, oid in complaints}
    with open(scratch / "source.objects") as objects:
        reachable = {line.strip() for line in objects if line.strip() in flagged}
    kinds = sorted({kind for kind, oid in complaints if oid in reachable})
    for kind in kinds:
        if kind in UNIMPORTABLE:
            log = runner.log_dir / f"{runner.stage}.log"
            raise Failure(
                f"check: the source has {UNIMPORTABLE[kind]}, which cannot be imported "
                f"({kind}); leave the refs that reach it out with --refspec\n{tail(log, 5)}"
            )
    # Anything else that fsck fails on, such as a missing object.
    fsck_or_fail(runner, mirror, sorted({kind for kind, _ in complaints}))
    return kinds


class RefPlan(NamedTuple):
    """What an import does to the refs of a repo: each list holds
    (ref, commit before, commit after), with an empty string for none."""

    created: List[Tuple[str, str, str]]
    forward: List[Tuple[str, str, str]]
    rewound: List[Tuple[str, str, str]]
    missing: List[Tuple[str, str, str]]
    unchanged: int

    def summary(self) -> str:
        return (
            f"refs: {len(self.created)} new, {len(self.forward)} moved forward, "
            f"{len(self.rewound)} not fast-forward, {len(self.missing)} missing from "
            f"the source, {self.unchanged} unchanged"
        )


def plan_refs(runner: Runner, mirror: Path, repo_refs: Dict[str, str]) -> RefPlan:
    """Compare the refs of the repo with those of the mirror."""
    mirror_refs = list_ref_commits(runner, mirror)
    plan = RefPlan([], [], [], [], 0)
    unchanged = 0
    for ref, old in sorted(repo_refs.items()):
        new = mirror_refs.get(ref)
        if new is None:
            plan.missing.append((ref, old, ""))
        elif new == old:
            unchanged += 1
        else:
            argv = ["merge-base", "--is-ancestor", old or "unknown", new]
            code, _ = git(runner, mirror, *argv, check=False)
            (plan.forward if code == 0 else plan.rewound).append((ref, old, new))
    for ref in sorted(set(mirror_refs) - set(repo_refs)):
        plan.created.append((ref, "", mirror_refs[ref]))
    return plan._replace(unchanged=unchanged)


def describe_refs(refs: Sequence[Tuple[str, str, str]], limit: int = 20) -> str:
    lines = [
        f"    {ref}: {old[:12] or 'no Git commit'} -> {new[:12] or 'deleted'}"
        for ref, old, new in refs[:limit]
    ]
    if len(refs) > limit:
        lines.append(f"    ... {len(refs)} in all (report.json lists them)")
    return "\n".join(lines)


def kept_ref_commits(
    runner: Runner, repo: str, before: Dict[str, RepoRef]
) -> Dict[str, str]:
    """The Git commits of the refs an import was told to keep. Fails unless
    each of them is still on the commit it was on before the import."""
    if not before:
        return {}
    now = repo_refs(runner, repo)
    problems = ref_changes(before, {name: now[name] for name in before if name in now})
    problems += [
        f"    {name}: its commit has no Git id"
        for name in sorted(before)
        if name in now and now[name].bonsai == before[name].bonsai and not now[name].git
    ]
    if problems:
        raise Failure(
            f"{runner.stage}: refs of {repo} that the import was to keep are not as they "
            "were before it:\n" + "\n".join(problems[:20])
        )
    return {name: now[name].git for name in before}


def settle_lock(
    runner: Runner,
    repo: str,
    refs_before: Dict[str, RepoRef],
    head_before: Optional[str],
) -> str:
    """After a stage failed in a repo that accepted pushes until this run
    locked it: open it again if its refs are as they were, and leave it
    locked if this run changed them. Returns what to tell the operator."""
    reopen = ["admin", "git-source-of-truth", "-R", repo, "set", "mononoke"]
    command = f"`admin git-source-of-truth -R {repo} set mononoke`"
    try:
        changes = ref_changes(refs_before, repo_refs(runner, repo))
        head = git_head(runner, repo)
        if head != head_before:
            changes.append(
                f"    HEAD: {head_before or 'not set'} -> {head or 'not set'}"
            )
        if not changes:
            runner.run(runner.mononoke(*reopen))
            return (
                f"{repo} has the refs it had before this run, so it was opened again: "
                "it accepts pushes as before"
            )
    except Failure as failure:
        reason = str(failure).splitlines()[0]
        return (
            f"{repo} accepted pushes before this run and is locked now. Whether this run "
            f"changed its refs could not be read ({reason}). Reopen it with {command}"
        )
    more = [f"    ... {len(changes)} in all"] if len(changes) > 20 else []
    return (
        f"This run changed {len(changes)} refs of {repo} before it failed:\n"
        + "\n".join(changes[:20] + more)
        + f"\n{repo} accepted pushes before this run and stays locked. Run the import "
        f"again to finish it, or reopen the repo as it is with {command}"
    )


def gitimport_needs_service(mononoke_args: Sequence[str]) -> bool:
    """Whether to tell gitimport which service to load a deployment as. Left
    to itself it loads its own, which a deployment need not define; the
    admin tool and the walker load COMMAND."""

    def has(flag: str) -> bool:
        return any(a == flag or a.startswith(flag + "=") for a in mononoke_args)

    return has("--deployment") and not has("--service")


def served_refs(
    runner: Runner, access: GitAccess
) -> Tuple[Optional[str], Dict[str, str]]:
    """The ref a Git server serves `HEAD` as a symbolic ref to, and the refs
    it serves with the objects they name."""
    argv = ["ls-remote", "--symref", access.url]
    _, out = git(runner, runner.work_dir, *argv, capture=True, env=access.env())
    match = re.search(r"^ref: (\S+)\tHEAD$", out, re.MULTILINE)
    refs = {}
    for line in out.splitlines():
        value, _, name = line.partition("\t")
        if name.startswith("refs/") and not name.endswith("^{}"):
            refs[name] = value
    return (match.group(1) if match else None), refs


def wait_for_served_refs(
    runner: Runner, access: GitAccess, expected: Dict[str, str], patience: float
) -> Tuple[Optional[str], Dict[str, str]]:
    """Ask a Git server for its refs until they are the expected ones: a
    server takes a moment to see refs that another tool wrote."""
    deadline = time.monotonic() + patience
    pause = 0.25
    while True:
        head, refs = served_refs(runner, access)
        if refs == expected or time.monotonic() >= deadline:
            return head, refs
        time.sleep(pause)
        pause = min(pause * 2, 15.0)


def import_git(
    runner: Runner,
    args: argparse.Namespace,
    source: GitAccess,
    clone: Optional[GitAccess] = None,
) -> None:
    repo = args.repo
    mirror = runner.work_dir / "source.git"
    refspecs = args.refspec or DEFAULT_REFSPECS
    try:
        check_branch_name(args.default_branch)
    except Failure as failure:
        raise Failure(f"--default-branch: {failure}")

    def set_source_of_truth(state: str) -> None:
        argv = ["admin", "git-source-of-truth", "-R", repo, "set", state]
        runner.run(runner.mononoke(*argv))

    runner.begin("fetch")
    summary, head = fetch_source(runner, source, mirror, refspecs)
    runner.end(summary)

    runner.begin("check")
    config = repo_config(runner, repo)
    if not derives_git_data(derived_check(runner, repo)):
        raise Failure(
            f"check: {repo} does not derive Git data (git_commits and git_delta_manifests_v3), "
            "so Git clients could not read what is imported"
        )
    # Everything that would fail after the commits are in is looked for now.
    check_ref_names(list_refs(runner, mirror))
    found = source_of_truth(runner, repo)
    head_before = git_head(runner, repo)
    detail = f"source of truth: {found}"
    locked_here = found == "mononoke"
    if locked_here:
        # Nobody may push between this look at the refs and the import.
        set_source_of_truth("locked")
        detail += ", locked for the import"
    try:
        refs_before = repo_refs(runner, repo)
        git_ids = {name: ref.git for name, ref in refs_before.items()}
        plan = plan_refs(runner, mirror, git_ids)
        keeps = args.keep_missing_refs
        kept_before = {name: refs_before[name] for name, _, _ in plan.missing if keeps}

        def listed(refs: Sequence[Tuple[str, str, str]]) -> List[Dict[str, str]]:
            return [dict(zip(("ref", "from", "to"), ref)) for ref in refs]

        runner.report["refs"] = {
            "created": len(plan.created),
            "unchanged": plan.unchanged,
            "forward": listed(plan.forward),
            "rewound": listed(plan.rewound),
            "deleted": [] if keeps else listed(plan.missing),
            "kept": [
                {"ref": name, "commit": ref.git} for name, ref in kept_before.items()
            ],
        }
        refusals = []
        if plan.rewound and not args.allow_non_fast_forward:
            refusals.append(
                f"the import would move {len(plan.rewound)} refs of {repo} to commits that "
                "do not contain the commits they are on, which would then be on no ref:\n"
                f"{describe_refs(plan.rewound)}\nPass --allow-non-fast-forward to move them"
            )
        if plan.missing and not (keeps or args.delete_missing_refs):
            refusals.append(
                f"{repo} has {len(plan.missing)} refs that the source does not have:\n"
                f"{describe_refs(plan.missing)}\nPass --keep-missing-refs to keep them, "
                "or --delete-missing-refs to delete them"
            )
        if refusals:
            raise Failure("check: " + "\n".join(refusals) + "\nNothing was changed")
        fsck_kinds = check_source_objects(runner, mirror)
        fetches_lfs = config.interprets_lfs_pointers and not args.lfs_url
        endpoint = ""
        if fetches_lfs:
            endpoint = lfs_endpoint(runner, mirror, source, args.lfs_endpoint)
        if config.refuses_case_conflicts and not args.no_case_check:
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
    except Failure as failure:
        if locked_here:
            # Nothing was changed yet.
            try:
                set_source_of_truth("mononoke")
            except Failure:
                failure.args = (
                    f"{failure}\n{repo} accepted pushes before this run and could not be "
                    "opened again. Reopen it with "
                    f"`admin git-source-of-truth -R {repo} set mononoke`",
                )
        raise
    runner.report["fsck_tolerated"] = fsck_kinds
    runner.end(f"{detail}; {plan.summary()}")
    if fsck_kinds:
        runner.say(
            f"git fsck --strict complains about the source ({', '.join(fsck_kinds)}); "
            f"the copy may have the same complaints, and `verify` needs "
            f"{' '.join('--tolerate-fsck ' + kind for kind in fsck_kinds)} for this repo"
        )
    if plan.rewound:
        runner.say(
            f"moving refs that are not fast-forward:\n{describe_refs(plan.rewound)}"
        )
    deletes = bool(plan.missing) and args.delete_missing_refs
    if deletes:
        runner.say(
            f"deleting refs the source does not have:\n{describe_refs(plan.missing)}"
        )
    if kept_before:
        lines = [
            f"    {name}: {(ref.git or ref.bonsai)[:12]}"
            for name, ref in sorted(kept_before.items())
        ]
        more = [f"    ... {len(lines)} in all (report.json lists them)"]
        runner.say(
            "keeping refs the source does not have:\n"
            + "\n".join(lines[:20] + (more if len(lines) > 20 else []))
        )

    try:
        lfs_args: List[str] = []
        lfs_server = None
        if args.lfs_url:
            lfs_args = ["--lfs-server", args.lfs_url]
        elif fetches_lfs:
            runner.begin("lfs-fetch")
            objects, summary = fetch_lfs_objects(
                runner,
                mirror,
                source,
                endpoint,
                args.allow_dangling_lfs_pointers,
            )
            runner.end(summary)
            lfs_server = LfsObjectServer(objects)
            lfs_args = ["--lfs-server", lfs_server.url]
        else:
            runner.say(
                f"{repo} does not interpret LFS pointers: pointer files are imported as plain files"
            )
        if args.allow_dangling_lfs_pointers:
            lfs_args.append("--allow-dangling-lfs-pointers")

        runner.begin("import")
        argv = runner.mononoke("gitimport")
        if gitimport_needs_service(runner.mononoke_args):
            argv += ["--service", "COMMAND"]
        git_path = shutil.which(runner.tool("git")) or runner.tool("git")
        argv += ["--repo-name", repo, "--git-command-path", git_path, str(mirror)]
        argv += [
            "--generate-bookmarks",
            "--allow-content-refs",
            "--suppress-ref-mapping",
        ]
        # Only what the checks above let through.
        if plan.rewound:
            argv += ["--bypass-non-fast-forward"]
        if deletes:
            argv += ["--cleanup-mononoke-bookmarks"]
        if not head:
            argv += ["--skip-head-symref"]
        if args.concurrency:
            argv += ["--concurrency", str(args.concurrency)]
        argv += lfs_args + args.gitimport_arg + ["full-repo"]
        # gitimport runs git in the mirror.
        if lfs_server:
            runner.secrets.add(lfs_server.url.rsplit("/", 1)[-1])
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
            fsck_ignore=fsck_kinds,
        )
        runner.begin("compare")
        if unpacked is None:
            raise Failure(f"compare: there is no bundle of {repo} to compare")
        kept = kept_ref_commits(runner, repo, kept_before)
        runner.report["refs"]["kept"] = [
            {"ref": name, "commit": commit} for name, commit in kept.items()
        ]
        # A bundle carries the value of HEAD, not the ref it names.
        summary = compare_git(runner, mirror, unpacked, compare_head=False, kept=kept)
        stored_head = git_head(runner, repo)
        stored = f"refs/heads/{stored_head}"
        if head and head != stored:
            raise Failure(f"compare: HEAD of the source is {head}, of {repo} {stored}")
        runner.end(summary)
        # The source's refs and the kept ones, as a Git server shows them.
        expected = list_refs(runner, unpacked)
        shutil.rmtree(unpacked.parent, ignore_errors=True)

        if clone:
            runner.begin("clone")
            served, refs = wait_for_served_refs(
                runner, clone, expected, args.clone_wait
            )
            if stored in refs and served != stored:
                raise Failure(
                    f"clone: {clone.url} serves HEAD as {served or 'no symbolic ref'}, {repo} has "
                    f"{stored}: the Git servers loaded the repo before its HEAD changed. Restart "
                    f"them, or set the JustKnob {SYMREF_CACHE_KNOB} to true, and run again"
                )
            target = runner.work_dir / "clone.git"
            shutil.rmtree(target, ignore_errors=True)
            argv = ["clone", "-q", "--mirror", clone.url, str(target)]
            git(runner, runner.work_dir, *argv, env=clone.env())
            fsck_or_fail(runner, target, fsck_kinds)
            runner.end(
                compare_git(runner, mirror, target, compare_head=bool(head), kept=kept)
            )
            shutil.rmtree(target, ignore_errors=True)

        if args.mirror or not config.is_git:
            if locked_here and not args.mirror:
                # Not a repo this command opens; it is left as it was found.
                set_source_of_truth("mononoke")
            state = source_of_truth(runner, repo)
            if state != "mononoke":
                runner.say(
                    f"{repo} is closed to Git pushes (source of truth: {state}); "
                    f"open it with `admin git-source-of-truth -R {repo} set mononoke`"
                )
        else:
            runner.begin("open")
            runner.run(runner.mononoke("admin", "bootstrap-repo", "-R", repo))
            # Bootstrap leaves a state someone chose, such as `locked`, alone.
            if source_of_truth(runner, repo) != "mononoke":
                set_source_of_truth("mononoke")
            runner.end(f"source of truth: {source_of_truth(runner, repo)}")
    except Failure as failure:
        if locked_here:
            note = settle_lock(runner, repo, refs_before, head_before)
            failure.args = (f"{failure}\n{note}",)
        raise

    if head_before != stored_head:
        runner.report["head"] = {"from": head_before, "to": stored_head}
        runner.say(
            f"HEAD of {repo} changed from {head_before or 'not set'} to {stored_head}. Git servers "
            f"that had loaded {repo} serve the old one until they restart, unless the JustKnob "
            f"{SYMREF_CACHE_KNOB} is true"
        )


def redact_argv(argv: Sequence[str]) -> List[str]:
    """The command line without what may be secret: user names and
    passwords in URLs, and the values of git config options."""
    out: List[str] = []
    config_options = ("--git-config", "--source-git-config")
    for arg in argv:
        option, eq, value = arg.partition("=")
        if out and out[-1] in config_options:
            out.append(f"{option}{eq}***" if eq else "***")
        elif option in config_options and eq:
            key, eq2, _ = value.partition("=")
            out.append(f"{option}={key}{eq2}***")
        else:
            out.append(URL_USERINFO_RE.sub(r"\1***@", arg))
    return out


def config_pairs(values: Sequence[str], option: str) -> List[Tuple[str, str]]:
    pairs = []
    for value in values:
        key, eq, setting = value.partition("=")
        if not key or not eq:
            raise Failure(f"{option} takes KEY=VALUE")
        pairs.append((key, setting))
    return pairs


def read_secret(path: Optional[Path]) -> Optional[str]:
    if path is None:
        return None
    try:
        return path.read_text().strip()
    except OSError as e:
        raise Failure(f"cannot read {path}: {e}")


def parse_args(rest: Sequence[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        prog="mononoke_repo.py [MONONOKE ARGS...]",
        description=__doc__,
        formatter_class=argparse.RawTextHelpFormatter,
    )
    commands = parser.add_subparsers(dest="command", required=True)
    flag = {"action": "store_true"}
    many = {"action": "append", "default": []}

    p = commands.add_parser("verify", help="check that a repo's data is complete")
    p.add_argument("--repo", required=True, help="name of the repo")
    p.add_argument(
        "--work-dir",
        type=Path,
        help="directory for logs and scratch files (default: ./verify-REPO)",
    )
    p.add_argument(
        "--no-derive", **flag, help="fail on underived data instead of deriving it"
    )
    p.add_argument("--no-walk", **flag, help="skip the walk over every stored object")
    p.add_argument(
        "--no-git-bundle", **flag, help="skip bundling and unpacking a Git repo"
    )
    p.add_argument(
        "--deep",
        **flag,
        help="read every directory of the derived trees of every bookmark, not only their roots",
    )
    p.add_argument(
        "--allow-empty", **flag, help="pass a repo that has no bookmarks at all"
    )
    p.add_argument(
        "--expected-refs",
        type=Path,
        metavar="FILE",
        help="fail unless the repo has exactly the refs in FILE: lines of an id and a name,\n"
        "as `git ls-remote` prints (Git refs) or `admin bookmarks list` (bookmarks)",
    )
    p.add_argument(
        "--tolerate-fsck",
        **many,
        metavar="KIND",
        help="a kind of `git fsck --strict` complaint the repo is known to have, such as\n"
        "zeroPaddedFilemode; `import-git` names the ones its source has",
    )

    p = commands.add_parser(
        "import-git", help="import a Git repository into a repo of the config"
    )
    p.add_argument("--repo", required=True, help="name of the target repo")
    p.add_argument(
        "--source", required=True, help="URL or path of the Git repository to import"
    )
    p.add_argument("--source-user", help="user name for an http(s) source")
    p.add_argument(
        "--source-password-file",
        type=Path,
        metavar="FILE",
        help="file that holds the password or token for an http(s) source",
    )
    p.add_argument(
        "--source-git-config",
        **many,
        metavar="KEY=VALUE",
        help="git config for reaching the source, such as http.sslCAInfo; include.path\n"
        "names a file of them, which keeps a secret off the command line",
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
        **flag,
        help="leave the repo closed to pushes after the import",
    )
    p.add_argument(
        "--default-branch",
        default="main",
        help="branch HEAD names when the source's HEAD names none (default: main)",
    )
    p.add_argument(
        "--allow-non-fast-forward",
        **flag,
        help="move refs of the repo to commits that do not contain the ones they are on,\n"
        "which takes commits that only the repo has off those refs",
    )
    missing = p.add_mutually_exclusive_group()
    missing.add_argument(
        "--delete-missing-refs",
        **flag,
        help="delete the refs of the repo that the source does not have",
    )
    missing.add_argument(
        "--keep-missing-refs",
        "--no-prune",
        **flag,
        help="keep the refs of the repo that the source does not have, where they are",
    )
    p.add_argument("--no-walk", **flag, help="skip the walk over every stored object")
    p.add_argument(
        "--no-case-check",
        **flag,
        help="do not look for paths that differ only by case before importing",
    )
    p.add_argument("--concurrency", type=int, help="commits gitimport imports at once")
    p.add_argument(
        "--lfs-endpoint",
        metavar="URL",
        help="fetch the source's LFS objects from this LFS server, which is not on the\n"
        "source's host; by default only the source's host is asked",
    )
    p.add_argument(
        "--lfs-url",
        help="have gitimport fetch LFS objects as GET URL/SHA256 instead; a password in\n"
        "this URL is on gitimport's command line",
    )
    p.add_argument(
        "--allow-dangling-lfs-pointers",
        **flag,
        help="import LFS pointers without objects",
    )
    p.add_argument("--gitimport-arg", **many, help="extra argument for gitimport")
    p.add_argument(
        "--clone-url",
        help="also clone the repo from this URL of the Git server and compare it",
    )
    p.add_argument(
        "--clone-wait",
        type=float,
        default=120.0,
        metavar="SECONDS",
        help="how long to wait for the Git server to serve the imported refs (default: 120)",
    )
    p.add_argument("--clone-user", help="user name for the clone")
    p.add_argument(
        "--clone-password-file",
        type=Path,
        metavar="FILE",
        help="file that holds the password or token for the clone",
    )
    p.add_argument(
        "--git-config",
        **many,
        metavar="KEY=VALUE",
        help="git config for the clone, such as http.sslCert",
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
    return parser.parse_args(rest)


def run_command(
    runner: Runner, args: argparse.Namespace, accesses: Sequence[GitAccess]
) -> None:
    for access in accesses:
        if access.in_url:
            option = "--source" if access.name == "SOURCE" else "--clone-url"
            runner.say(
                f"note: the user name and password in {option} can be seen in the process "
                f"list of this machine; {option.split('-url')[0]}-user and "
                f"{option.split('-url')[0]}-password-file keep them out of it"
            )
    if args.command == "verify":
        expected = None
        if args.expected_refs:
            try:
                expected = parse_expected_refs(args.expected_refs.read_text())
            except OSError as e:
                raise Failure(f"cannot read {args.expected_refs}: {e}")
        unpacked = verify(
            runner,
            args.repo,
            not args.no_derive,
            not args.no_walk,
            not args.no_git_bundle,
            deep=args.deep,
            allow_empty=args.allow_empty,
            expected_refs=expected,
            fsck_ignore=args.tolerate_fsck,
        )
        if unpacked:
            shutil.rmtree(unpacked.parent, ignore_errors=True)
    elif args.command == "import-git":
        import_git(runner, args, *accesses)
    else:
        runner.begin("compare")
        runner.end(compare_git(runner, args.source.absolute(), args.other.absolute()))


def main(argv: Sequence[str]) -> int:
    mononoke_args, rest = split_args(argv)
    args = parse_args(rest)
    name = getattr(args, "repo", "git").replace("/", "_")
    work_dir = (
        args.work_dir or Path(f"{args.command.split('-')[0]}-{name}")
    ).absolute()
    secrets = Secrets()
    # Nothing this command writes, itself or through git, is for others.
    previous_umask = os.umask(0o077)
    runner = None
    try:
        accesses = []
        if args.command == "import-git":
            source_config = config_pairs(args.source_git_config, "--source-git-config")
            password = read_secret(args.source_password_file)
            accesses.append(
                GitAccess(
                    "SOURCE", args.source, args.source_user, password, source_config
                )
            )
            if args.clone_url:
                clone_config = config_pairs(args.git_config, "--git-config")
                password = read_secret(args.clone_password_file)
                accesses.append(
                    GitAccess(
                        "CLONE", args.clone_url, args.clone_user, password, clone_config
                    )
                )
            for access in accesses:
                for value in access.secrets():
                    secrets.add(value)
            match = URL_USERINFO_RE.match(args.lfs_url or "")
            if match:
                userinfo = args.lfs_url[match.end(1) : match.end() - 1]
                secrets.add(
                    urllib.parse.unquote(userinfo.partition(":")[2] or userinfo)
                )
        runner = Runner(work_dir, mononoke_args, secrets, previous_umask)
        runner.lock()
    except (Failure, OSError) as failure:
        os.umask(previous_umask)
        print(f"FAILED {secrets.scrub(str(failure))}", file=sys.stderr)
        return 1

    def interrupt(signum: int, frame: object) -> None:
        raise Interrupted(signum)

    signals = (signal.SIGINT, signal.SIGTERM, signal.SIGHUP)
    handlers = {signum: signal.signal(signum, interrupt) for signum in signals}
    error = None
    code = 1
    try:
        run_command(runner, args, accesses)
    except Interrupted as stop:
        error = f"{runner.stage or 'start'}: {stop}"
        code = 128 + stop.signum
    except Failure as failure:
        error = str(failure)
    finally:
        for signum, handler in handlers.items():
            signal.signal(signum, handler)
    report = {
        "command": args.command,
        "argv": redact_argv(rest),
        "error": error and secrets.scrub(error),
    }
    try:
        runner.write_report(work_dir / "report.json", report)
    finally:
        os.umask(previous_umask)
        runner.unlock()
    if error:
        runner.say(f"FAILED {error}", error=True)
        return code
    runner.say(f"PASSED {args.command}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
