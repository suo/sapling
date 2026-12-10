# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""Proof that the harness can fail.

A scenario that passes against a broken server is worse than no scenario.
The self-test breaks the reference server in known ways and requires the
matching scenarios to fail, while unrelated ones keep passing; and it
checks the client-side verifiers against deliberately damaged repositories.
"""

from __future__ import annotations

import dataclasses
import shutil
from pathlib import Path

from .config import Target, User
from .errors import HarnessError, ScenarioFailure, require_outside_repository
from .images import image_specs
from .ledger import Ledger
from .podman import Engine
from .reference import FAULTS, Reference, reference_image
from .registry import Context
from .runner import FAIL, PASS, Run, envs_from_specs


@dataclasses.dataclass
class Case:
    fault: str
    must_fail: tuple[str, ...]
    must_pass: tuple[str, ...]


# For each fault: scenarios that have to notice it, and scenarios it does
# not concern, which have to keep passing (so a failure means something).
CASES = (
    Case(
        "auth-accept-any",
        ("security.token.wrong", "security.token.expired"),
        ("security.token.missing",),
    ),
    Case(
        "authz-open-read", ("security.authz.no-access",), ("security.authz.read-only",)
    ),
    Case(
        "authz-reader-can-push",
        ("security.authz.read-only", "security.authz.read-only-lfs"),
        ("security.authz.no-access",),
    ),
    Case(
        "trust-identity-header",
        ("security.identity-header",),
        ("security.token.missing",),
    ),
    Case(
        "plain-http",
        ("security.transport.plain-http",),
        ("security.transport.tls-only-port",),
    ),
    Case(
        "drop-ref",
        ("roundtrip.full", "roundtrip.refs", "git.clone.full"),
        ("roundtrip.history",),
    ),
    Case("lose-push", ("resilience.concurrent-push",), ("git.push.new-branch",)),
    Case("no-filter", ("git.clone.partial",), ("git.clone.full",)),
    Case("no-h2", ("git.http.2-clone", "git.http.2-push"), ("git.http.1.1-clone",)),
)


def local_target(tmp: Path, **overrides) -> Target:
    """A target that is never contacted, for checks that need no server."""
    target = Target(
        name="selftest",
        path=tmp / "none.toml",
        git_urls=["https://127.0.0.1:9/git/{repo}.git"],
    )
    for key, value in overrides.items():
        setattr(target, key, value)
    return target


def check_fsck(ctx: Context) -> list[str]:
    """`Git.fsck` must reject damaged and merely questionable repositories."""
    git = ctx.git
    problems = []

    def rejected(repo: str) -> bool:
        try:
            git.fsck(repo)
        except ScenarioFailure:
            return True
        return False

    # A healthy repository passes.
    good = git.ws.path("good")
    git("init", "--quiet", good)
    git.commit_file(good, "a.txt", "a\n", "first")
    git.commit_file(good, "b.txt", "b\n", "second")
    if rejected(good):
        problems.append("fsck rejected a healthy repository")

    # One object's bytes replaced by another's: the hash no longer matches.
    bad = git.ws.path("corrupt")
    git.sh(["cp", "-r", good, bad])
    blob_a = git.rev_parse(bad, "HEAD:a.txt")
    blob_b = git.rev_parse(bad, "HEAD:b.txt")
    objects = git.container.host_path(f"{bad}/.git/objects")
    victim = objects / blob_a[:2] / blob_a[2:]
    victim.chmod(0o644)
    shutil.copyfile(objects / blob_b[:2] / blob_b[2:], victim)
    if not rejected(bad):
        problems.append("fsck accepted a repository with a corrupt object")

    # A missing object.
    gone = git.ws.path("missing")
    git.sh(["cp", "-r", good, gone])
    (git.container.host_path(f"{gone}/.git/objects") / blob_a[:2] / blob_a[2:]).unlink()
    if not rejected(gone):
        problems.append("fsck accepted a repository with a missing object")

    # A zero-padded file mode: only a warning without --strict.
    odd = git.ws.path("strict")
    git.sh(["cp", "-r", good, odd])
    tree = b"0100644 a.txt\0" + bytes.fromhex(blob_a)
    raw = git.ws.write("padded.tree", tree)
    oid = git.sh(
        [
            "sh",
            "-c",
            f"git -C '{odd}' hash-object -t tree -w --literally --stdin < '{raw}'",
        ]
    ).out.strip()
    commit = git("-C", odd, "commit-tree", oid, "-m", "padded mode").out.strip()
    git("-C", odd, "update-ref", "refs/heads/padded", commit)
    lenient = git("-C", odd, "fsck", "--no-dangling", "--no-progress", check=False)
    if not lenient.ok:
        problems.append("harness bug: the strict-only case fails plain fsck too")
    if not rejected(odd):
        problems.append("fsck --strict accepted a zero-padded file mode")
    return problems


def check_corpus(ctx: Context) -> list[str]:
    """The corpus is the same repository whichever git builds it."""
    from . import corpus
    from .oracle import snapshot

    snap = snapshot(
        ctx.git, corpus.materialize(ctx.git, corpus.build(corpus.SHAPES), "corpus")
    )
    got = corpus.digest(snap.refs, snap.objects)
    if got != corpus.FULL_DIGEST:
        return [f"corpus digest is {got}, expected {corpus.FULL_DIGEST}"]
    return []


def check_sl_config(ctx: Context) -> list[str]:
    """The released `sl` must accept the configuration the harness writes."""
    sl = ctx.sl
    problems = []
    for key, want in (
        ("edenapi.url", ctx.target.slapi_url),
        ("remotenames.selectivepulldefault", ctx.target.sl_bookmark),
        ("push.edenapi", "true"),
    ):
        got = sl("config", key, check=False).out.strip()
        if got != want:
            problems.append(f"sl config {key} is {got!r}, expected {want!r}")
    headers = sl("config", "edenapi.headers", check=False).out
    if "Bearer " not in headers:
        problems.append("the token header is not in edenapi.headers")
    # Nothing listens there. The clone must get as far as the network: the
    # client aborts earlier when no [auth] group matches the repository path.
    res = sl(
        "clone",
        ctx.target.sl_repo_url.replace("{repo}", "none"),
        sl.ws.path("clone"),
        check=False,
        timeout=120,
    )
    if res.ok:
        problems.append("sl clone of a server that does not exist succeeded")
    if "No certificates have been found" in res.out + res.err:
        problems.append("sl refuses the repository path without a client certificate")
    return problems


def local_checks(
    engine: Engine, envs, out: Path, name_prefix: str
) -> list[tuple[str, bool, str]]:
    rows = []
    git_envs = [e for e in envs if e.kind == "git"]
    sl_envs = [e for e in envs if e.kind == "sl"]
    run = Run(
        local_target(out), git_envs, engine, out / "local-git", name_prefix=name_prefix
    )
    try:
        for env in git_envs:
            ctx = Context(run, f"selftest-fsck-{env.alias}", env, run.next_index())
            problems = check_fsck(ctx)
            ctx.close()
            rows.append(
                (
                    f"fsck verifier rejects damaged repositories [{env.alias}]",
                    not problems,
                    "; ".join(problems),
                )
            )
            ctx = Context(run, f"selftest-corpus-{env.alias}", env, run.next_index())
            problems = check_corpus(ctx)
            ctx.close()
            rows.append(
                (
                    f"synthetic corpus has its pinned object IDs [{env.alias}]",
                    not problems,
                    "; ".join(problems),
                )
            )
    finally:
        run.cleanup()
    target = local_target(
        out,
        slapi_url="https://127.0.0.1:9/edenapi/",
        sl_repo_url="mononoke://127.0.0.1:9/{repo}",
        auth_scheme="bearer",
        sapling_auth_scheme="bearer",
        users={"writer": User("writer", "writer", "selftest-token-0123456789")},
    )
    run = Run(target, sl_envs, engine, out / "local-sl", name_prefix=name_prefix)
    try:
        for env in sl_envs:
            ctx = Context(run, f"selftest-sl-{env.alias}", env, run.next_index())
            problems = check_sl_config(ctx)
            ctx.close()
            rows.append(
                (
                    f"released sl accepts the generated client configuration [{env.alias}]",
                    not problems,
                    "; ".join(problems),
                )
            )
    finally:
        run.cleanup()
    return rows


# The `sl` scenarios that need no login. Sapling's in-process repository
# implements them all, so each has to pass there.
SL_SCENARIOS = (
    "sl.clone",
    "sl.pull",
    "sl.push.simple",
    "sl.push.rebase",
    "sl.push.conflict",
    "sl.bookmark.create-delete",
    "sl.lazy.log-cat-goto",
)


def run_sl_reference(ref: Reference, envs, engine: Engine, out: Path, name_prefix: str):
    from .cli import execute
    from .config import load_target

    sl_envs = [e for e in envs if e.kind == "sl"]
    target_path = ref.sapling_target(sl_envs[0].image)
    outcomes, _, _, _ = execute(
        load_target(target_path),
        Ledger([]),
        sl_envs,
        engine,
        out,
        only=list(SL_SCENARIOS),
        name_prefix=name_prefix,
        progress=lambda line: None,
    )
    rows = []
    for name in SL_SCENARIOS:
        got = [o for o in outcomes if o.scenario == name]
        ok = bool(got) and all(o.status == PASS for o in got)
        detail = "; ".join(
            f"{o.client}: {o.status}"
            + (f" ({o.message.splitlines()[0][:160]})" if o.message else "")
            for o in got
        )
        rows.append((name, ok, detail or "did not run"))
    return rows


def run_case(
    case: Case, target_path: Path, envs, engine: Engine, out: Path, name_prefix: str
):
    from .cli import execute
    from .config import load_target

    outcomes, _, _, _ = execute(
        load_target(target_path),
        Ledger([]),
        [e for e in envs if e.kind == "git"],
        engine,
        out,
        only=list(case.must_fail + case.must_pass),
        name_prefix=name_prefix,
        progress=lambda line: None,
    )
    rows = []
    for name, want in [(n, FAIL) for n in case.must_fail] + [
        (n, PASS) for n in case.must_pass
    ]:
        got = [o for o in outcomes if o.scenario == name]
        ok = bool(got) and all(o.status == want for o in got)
        detail = (
            "; ".join(
                f"{o.client}: {o.status}"
                + (f" ({o.message.splitlines()[0][:160]})" if o.message else "")
                for o in got
            )
            or "did not run"
        )
        rows.append((case.fault, name, want, ok, detail))
    return rows


def cmd_selftest(args) -> int:
    engine = Engine(args.engine)
    specs = image_specs(args.versions)
    envs = envs_from_specs(specs, [])
    out = args.out.resolve()
    require_outside_repository(out, "the output directory")
    out.mkdir(parents=True, exist_ok=True)
    cases = [c for c in CASES if not args.fault or c.fault in args.fault]
    if args.local_only:
        cases = []
    untested = set(FAULTS) - {c.fault for c in CASES}
    if untested:
        raise HarnessError(f"faults without a self-test case: {sorted(untested)}")

    lines = ["# Harness self-test", ""]
    ok = True
    if not args.fault:
        lines += [
            "## Client-side verifiers",
            "",
            "| check | result | detail |",
            "|---|---|---|",
        ]
        for label, passed, detail in local_checks(engine, envs, out, args.name_prefix):
            ok &= passed
            lines.append(f"| {label} | {'ok' if passed else 'NOT OK'} | {detail} |")
            print(f"{'ok    ' if passed else 'NOT OK'} {label} {detail}", flush=True)
        lines.append("")

    ref = Reference(engine, args.state, args.name_prefix, args.base_port)
    if not args.fault:
        lines += [
            "## Sapling scenarios against Sapling's in-process repository",
            "",
            "| scenario | result | detail |",
            "|---|---|---|",
        ]
        for name, passed, detail in run_sl_reference(
            ref, envs, engine, out / "sl-reference", args.name_prefix
        ):
            ok &= passed
            lines.append(f"| `{name}` | {'ok' if passed else 'NOT OK'} | {detail} |")
            print(
                f"{'ok    ' if passed else 'NOT OK'} {name} must pass: {detail}",
                flush=True,
            )
        lines.append("")
    if not cases:
        (out / "selftest.md").write_text("\n".join(lines))
        print(f"\nself-test {'passed' if ok else 'FAILED'} (no server started)")
        return 0 if ok else 1
    image = reference_image(engine, args.versions, network=args.build_network)
    lines += [
        "## Reference server broken on purpose",
        "",
        "| fault | scenario | must | result | what the scenario reported |",
        "|---|---|---|---|---|",
    ]
    try:
        for case in cases:
            target_path = ref.up(image, [case.fault])
            for fault, name, want, passed, detail in run_case(
                case, target_path, envs, engine, out / case.fault, args.name_prefix
            ):
                ok &= passed
                detail = detail.replace("|", "\\\\|")
                lines.append(
                    f"| {fault} ({FAULTS[fault]}) | `{name}` | {want} | "
                    f"{'ok' if passed else 'NOT OK'} | {detail} |"
                )
                print(
                    f"{'ok    ' if passed else 'NOT OK'} {fault}: {name} must {want}: {detail}",
                    flush=True,
                )
    finally:
        ref.down()
    lines += ["", f"Result: {'the harness caught every fault' if ok else 'FAILED'}", ""]
    (out / "selftest.md").write_text("\n".join(lines))
    print(f"\nself-test {'passed' if ok else 'FAILED'}; report: {out / 'selftest.md'}")
    return 0 if ok else 1


def add_parser(sub) -> None:
    st = sub.add_parser(
        "selftest", help="prove that the scenarios catch a broken server"
    )
    st.add_argument(
        "--state",
        type=Path,
        required=True,
        help="directory for the reference server's state",
    )
    st.add_argument("--out", type=Path, required=True, help="output directory")
    st.add_argument(
        "--fault",
        action="append",
        default=[],
        choices=sorted(FAULTS),
        help="only these faults (repeatable)",
    )
    st.add_argument(
        "--local-only",
        action="store_true",
        help="only the client-side checks; no reference server",
    )
    st.add_argument("--base-port", type=int, default=18443)
    st.add_argument("--name-prefix", default="conformance-")
    st.add_argument("--build-network", help="network mode for the image build")
    st.set_defaults(func=cmd_selftest)
