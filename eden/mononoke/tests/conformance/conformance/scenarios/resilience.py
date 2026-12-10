# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""Behaviour under failure and contention.

Server-side disruption comes from hooks in the target file, so the same
scenario kills a local process, deletes a pod, or restarts a cloud
instance. Client-side faults come from a proxy the client is pointed at.
"""

from __future__ import annotations

import dataclasses
import shutil
import threading
import time

from ..corpus import noise
from ..errors import HarnessError
from ..oracle import ref_differences
from ..proxy import FaultProxy
from ..registry import Context, scenario
from .common import expect_on_server, push, remote_tracking, server_ref, working_clone

MIB = 1024 * 1024


def branch_with_payload(ctx: Context, size: int) -> tuple[str, str, str, str]:
    """A pushed branch plus one unpushed commit of `size` incompressible bytes."""
    git = ctx.git
    repo = ctx.fixture("bulk").repo
    path, branch = working_clone(ctx, repo=repo)
    ref = f"refs/heads/{branch}"
    push(git, path, f"{branch}:{ref}")
    first = git.rev_parse(path, "HEAD")
    git.container.host_path(f"{path}/payload.dat").write_bytes(
        noise(ctx.unique("payload"), size)
    )
    git("-C", path, "add", "payload.dat")
    git("-C", path, "commit", "--quiet", "-m", f"{branch}: payload")
    return path, branch, first, git.rev_parse(path, "HEAD")


def through(ctx: Context, proxy: FaultProxy):
    # HTTP/1.1 keeps one upload on one connection, which the proxy counts.
    return ctx.git.with_config(f"[http]\n\tproxy = {proxy.url}\n\tversion = HTTP/1.1\n")


@scenario("resilience.push.connection-lost")
def push_connection_lost(ctx: Context):
    """A push whose connection dies midway changes nothing, and a retry lands it."""
    url = ctx.fixture("bulk").repo.url
    path, branch, first, tip = branch_with_payload(ctx, 8 * MIB)
    ref = f"refs/heads/{branch}"
    with FaultProxy(cut_after=2 * MIB) as proxy:
        res = push(through(ctx, proxy), path, f"{branch}:{ref}", check=False)
        if not proxy.cut.is_set():
            raise HarnessError("the proxy never cut the connection; nothing was tested")
    ctx.check(not res.ok, "the client reported success for a push that was cut off")
    ctx.equal(server_ref(ctx, url, ref), first, f"{ref} after the interrupted push")
    # The repository still serves what it had.
    expect_on_server(ctx, url, ref, path, first)
    push(ctx.git, path, f"{branch}:{ref}", what="retry of the interrupted push")
    expect_on_server(ctx, url, ref, path, tip)


def wait_for_server(ctx: Context, url: str) -> float:
    """Seconds until the endpoint answers again, or a failure."""
    deadline = time.monotonic() + ctx.target.recovery_timeout_s
    start = time.monotonic()
    while time.monotonic() < deadline:
        if ctx.peer("ls-remote", url, "HEAD", check=False, timeout=30).ok:
            return time.monotonic() - start
        time.sleep(1)
    ctx.fail(
        f"{url} did not answer within {ctx.target.recovery_timeout_s}s of the disruption"
    )


@scenario("resilience.push.server-disrupted", requires=("hook:disrupt",))
def push_server_disrupted(ctx: Context):
    """A server instance dies during a push: the branch ends at the old or the
    new commit, an acknowledged push is never lost, and a retry lands it."""
    url = ctx.fixture("bulk").repo.url
    path, branch, first, tip = branch_with_payload(ctx, 16 * MIB)
    ref = f"refs/heads/{branch}"
    outcome = {}
    with FaultProxy(upload_bps=MIB) as proxy:
        slow = through(ctx, proxy)

        def run_push():
            outcome["res"] = push(slow, path, f"{branch}:{ref}", check=False)

        pusher = threading.Thread(target=run_push)
        pusher.start()
        if not proxy.wait_uploaded(3 * MIB, timeout=120):
            pusher.join()
            raise HarnessError("the push never got going; nothing was tested")
        # At 1 MiB/s the rest of the upload takes many seconds: the push is
        # in flight when the hook starts. A server that drains requests
        # before it stops may still complete it.
        in_flight = pusher.is_alive()
        hook = ctx.run.hook(ctx.target.disrupt[0])
        pusher.join()
    if not hook.ok:
        raise HarnessError(
            f"the disrupt hook failed ({hook.rc}): {hook.err.strip()[-300:]}"
        )
    if not in_flight:
        raise HarnessError(
            "the push finished before the disruption; nothing was tested"
        )

    recovered = wait_for_server(ctx, url)
    res = outcome["res"]
    now = server_ref(ctx, url, ref)
    if res.ok:
        ctx.equal(now, tip, f"{ref} after a push acknowledged during the disruption")
    else:
        ctx.check(
            now in (first, tip),
            f"{ref} is at {now} after the disrupted push: neither the old nor the new commit",
        )
    ctx.note(
        f"push {'succeeded' if res.ok else 'failed'} during the disruption, branch at the "
        f"{'new' if now == tip else 'old'} commit, endpoint back after {recovered:.1f}s"
    )
    push(ctx.git, path, f"{branch}:{ref}", what="retry after the disruption")
    expect_on_server(ctx, url, ref, path, tip)


@dataclasses.dataclass
class Worker:
    index: int
    git: object
    path: str
    acked: list[tuple[str, str]] = dataclasses.field(default_factory=list)
    errors: list[str] = dataclasses.field(default_factory=list)
    attempts: int = 0
    gave_up: str = ""


REJECTION_WORDS = (
    "rejected",
    "fetch first",
    "non-fast-forward",
    "failed to lock",
    "incorrect old value",
    "cannot lock ref",
    "stale info",
    "remote rejected",
)


@scenario("resilience.concurrent-push", requires=("endpoints:2",), per_client=False)
def concurrent_push(ctx: Context):
    """Many clients push to one branch through two endpoints: every
    acknowledged commit is in the final history exactly once, in one line."""
    repo = ctx.fixture("scratch").repo
    target = ctx.target
    branch = ctx.unique("contended")
    ref = f"refs/heads/{branch}"
    path, _ = working_clone(ctx)
    base = ctx.git.rev_parse(path, "HEAD")
    push(ctx.git, path, f"HEAD:{ref}")

    envs = ctx.run.envs_of("git")
    workers = []
    for i in range(target.concurrent_clients):
        git = ctx.git_in(envs[i % len(envs)])
        wpath = git.clone(
            repo.urls[i % len(repo.urls)],
            f"worker{i}",
            "--single-branch",
            "--no-tags",
            "--branch",
            branch,
        )
        workers.append(Worker(i, git, wpath))

    def work(w: Worker) -> None:
        try:
            for k in range(target.pushes_per_client):
                marker = f"marker-w{w.index}-k{k}"
                w.git.commit_file(w.path, f"w{w.index}/{k}.txt", f"{marker}\n", marker)
                for attempt in range(60):
                    # Alternate endpoints so every client uses both.
                    url = repo.urls[(w.index + attempt + k) % len(repo.urls)]
                    w.attempts += 1
                    res = w.git(
                        "-C", w.path, "push", "--quiet", url, f"HEAD:{ref}", check=False
                    )
                    if res.ok:
                        w.acked.append((marker, w.git.rev_parse(w.path, "HEAD")))
                        break
                    if not any(word in res.err for word in REJECTION_WORDS):
                        w.errors.append(res.err.strip()[-200:])
                    w.git("-C", w.path, "fetch", "--quiet", url, ref)
                    w.git("-C", w.path, "rebase", "--quiet", "FETCH_HEAD")
                else:
                    w.gave_up = f"{marker} was still rejected after 60 attempts"
                    return
        except Exception as e:  # reported below, from the main thread
            w.gave_up = f"{type(e).__name__}: {e}"

    threads = [threading.Thread(target=work, args=(w,)) for w in workers]
    for t in threads:
        t.start()
    for t in threads:
        t.join()

    gave_up = [f"worker {w.index}: {w.gave_up}" for w in workers if w.gave_up]
    ctx.check(
        not gave_up, "clients could not land their commits: " + "; ".join(gave_up[:3])
    )
    acked = [pair for w in workers for pair in w.acked]
    ctx.equal(
        len(acked),
        target.concurrent_clients * target.pushes_per_client,
        "acknowledged pushes",
    )

    # Every endpoint must agree on the outcome.
    tips = {url: server_ref(ctx, url, ref) for url in repo.urls}
    ctx.check(len(set(tips.values())) == 1, f"endpoints disagree about {ref}: {tips}")
    tip = tips[repo.url]
    peer = ctx.peer
    final = peer.clone(
        repo.url, "final", "--single-branch", "--no-tags", "--branch", branch
    )
    ctx.equal(peer.rev_parse(final, "HEAD"), tip, "tip of a fresh clone")
    log = peer(
        "-C", final, "log", "--format=%H|%P|%s", f"{base}..{tip}"
    ).out.splitlines()
    commits = [line.split("|", 2) for line in log]
    merges = [c[0] for c in commits if len(c[1].split()) != 1]
    ctx.check(not merges, f"the history is not a single line: {merges[:3]}")
    in_history = {c[0] for c in commits}
    subjects = [c[2] for c in commits]

    lost = [f"{marker} ({oid[:12]})" for marker, oid in acked if oid not in in_history]
    ctx.check(
        not lost,
        f"{len(lost)} acknowledged push(es) are not in the history: {lost[:5]}",
    )
    repeated = sorted({s for s in subjects if subjects.count(s) > 1})
    ctx.check(not repeated, f"commits appear more than once: {repeated[:5]}")
    ctx.equal(
        sorted(subjects),
        sorted(marker for marker, _ in acked),
        "commits in the history",
    )
    files = set(peer("-C", final, "ls-tree", "-r", "--name-only", tip).out.splitlines())
    want = {
        f"w{w.index}/{k}.txt" for w in workers for k in range(target.pushes_per_client)
    }
    ctx.check(
        want <= files, f"files missing from the final tree: {sorted(want - files)[:5]}"
    )

    attempts = sum(w.attempts for w in workers)
    errors = [e for w in workers for e in w.errors]
    ctx.note(
        f"{len(acked)} pushes landed in {attempts} attempts from {len(workers)} clients "
        f"over {len(repo.urls)} endpoints"
    )
    if errors:
        ctx.note(
            f"{len(errors)} push attempt(s) failed with something other than a rejection, "
            f"e.g. {errors[0]!r}"
        )


@dataclasses.dataclass
class CloneResult:
    endpoint: int
    start: float
    end: float
    ok: bool
    problems: list[str]


@scenario(
    "resilience.clone-during-rolling-restart",
    requires=("hook:rolling_restart",),
    per_client=False,
)
def clone_during_rolling_restart(ctx: Context):
    """Clones keep working through a rolling restart; none is silently wrong."""
    seed = ctx.fixture("seed")
    target = ctx.target
    results: list[CloneResult] = []
    lock = threading.Lock()
    stop = threading.Event()
    envs = ctx.run.envs_of("git")

    def loop(n: int) -> None:
        git = ctx.git_in(envs[n % len(envs)])
        endpoint = n % len(seed.repo.urls)
        count = 0
        while not stop.is_set():
            count += 1
            name = f"loop{n}-{count}"
            start = time.monotonic()
            res = git(
                "clone",
                "--quiet",
                seed.repo.urls[endpoint],
                git.ws.path(name),
                check=False,
                timeout=300,
            )
            problems = []
            if res.ok:
                path = git.ws.path(name)
                try:
                    git.fsck(path)
                except Exception as e:
                    problems.append(str(e))
                problems += ref_differences(
                    seed.snap.refs, remote_tracking(git.refs(path))
                )
                if git.objects(path) != seed.snap.objects:
                    problems.append("object set differs from the source")
            with lock:
                results.append(
                    CloneResult(endpoint, start, time.monotonic(), res.ok, problems)
                )
            shutil.rmtree(git.ws.host(name), ignore_errors=True)

    threads = [
        threading.Thread(target=loop, args=(n,)) for n in range(2 * len(seed.repo.urls))
    ]
    for t in threads:
        t.start()
    try:
        deadline = time.monotonic() + 120
        while sum(r.ok for r in results) < len(threads):
            if time.monotonic() > deadline:
                ctx.fail("clones do not succeed even before the restart")
            time.sleep(0.2)
        began = time.monotonic()
        hook = ctx.run.hook(target.rolling_restart, timeout=1800)
        ended = time.monotonic()
        # Every endpoint must serve again after the restart.
        deadline = ended + target.recovery_timeout_s
        while True:
            back = {r.endpoint for r in results if r.ok and r.start > ended}
            if len(back) == len(seed.repo.urls):
                break
            if time.monotonic() > deadline:
                missing = sorted(set(range(len(seed.repo.urls))) - back)
                ctx.fail(
                    f"endpoint(s) {missing} did not serve a clone within "
                    f"{target.recovery_timeout_s}s after the restart"
                )
            time.sleep(0.2)
    finally:
        stop.set()
        for t in threads:
            t.join()
    if not hook.ok:
        raise HarnessError(
            f"the rolling_restart hook failed ({hook.rc}): {hook.err.strip()[-300:]}"
        )

    during = [r for r in results if r.end > began and r.start < ended]
    if not during:
        raise HarnessError("no clone overlapped the restart; nothing was tested")
    wrong = [r for r in results if r.ok and r.problems]
    ctx.check(
        not wrong,
        f"{len(wrong)} clone(s) reported success but are wrong: {wrong[0].problems[:2] if wrong else ''}",
    )
    failed = [r for r in during if not r.ok]
    fraction = len(failed) / len(during)
    ctx.note(
        f"{len(failed)} of {len(during)} clones overlapping the {ended - began:.1f}s "
        f"restart failed; {len(results)} clones in total"
    )
    ctx.check(
        fraction <= target.max_clone_failure_fraction,
        f"{len(failed)} of {len(during)} clones failed during the rolling restart "
        f"(allowed fraction: {target.max_clone_failure_fraction})",
    )
