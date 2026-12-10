# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""Command line of the conformance harness."""

from __future__ import annotations

import argparse
import datetime
import sys
from pathlib import Path

from . import MIN_PYTHON, reference, selftest
from .config import load_target
from .errors import HarnessError, require_outside_repository
from .images import DEFAULT_VERSIONS, build_images, image_specs
from .ledger import load_ledger
from .podman import Engine
from .registry import ALL_CLIENTS, SCENARIOS, Context
from .report import write_reports
from .runner import Run, apply_ledger, envs_from_specs, run_all, select, verdict

HERE = Path(__file__).resolve().parent.parent
DEFAULT_LEDGER = HERE / "ledger.toml"

PROOFS = {
    "git": (
        "set -e; export HOME=/tmp/proof; mkdir -p $HOME; "
        "git --version; git lfs version; curl --version | head -n 1; "
        "git config --global user.name proof; git config --global user.email proof@example.com; "
        "git init -q -b main /tmp/proof/repo; cd /tmp/proof/repo; echo hello > file; "
        "git add file; git commit -q -m 'local commit'; git log --format='%H %s'; "
        "git fsck --strict"
    ),
    "sl": (
        "set -e; export HOME=/tmp/proof; mkdir -p $HOME; "
        "sl --version | head -n 1; sl init /tmp/proof/repo; cd /tmp/proof/repo; "
        "echo hello > file; sl add file; "
        "sl commit -m 'local commit' --config 'ui.username=proof <proof@example.com>'; "
        "sl log -T '{node} {desc}\\n'; test ! -e .eden"
    ),
}


def cmd_images(args) -> int:
    engine = Engine(args.engine)
    specs = image_specs(args.versions)
    if not args.check_only:
        build_images(
            engine, specs, network=args.build_network, jobs=args.jobs, force=args.force
        )
    failed = False
    for spec in specs:
        # No network: an image must work from what it contains.
        res = engine.run(
            [
                "run",
                "--rm",
                "--network",
                "none",
                spec.tag,
                "sh",
                "-c",
                PROOFS[spec.kind],
            ]
        )
        print(f"--- {spec.alias} ({spec.tag}): {'ok' if res.ok else 'FAILED'}")
        print((res.out + res.err).rstrip())
        failed |= not res.ok
    return 1 if failed else 0


def cmd_list(args) -> int:
    for sc in SCENARIOS.values():
        needs = ", ".join(sc.requires[1:])
        clients = sc.kind if sc.per_client else f"{sc.kind}, once"
        print(
            f"{sc.name:36} [{clients}] {sc.doc}"
            + (f"  (needs: {needs})" if needs else "")
        )
    return 0


def describe_clients(run: Run) -> None:
    commands = {
        "git": "git --version; git lfs version; curl --version | head -n 1",
        "sl": "sl --version | head -n 1",
    }
    for env in run.envs:
        res = run.container(env).exec(["sh", "-c", commands[env.kind]])
        env.details["describe"] = "; ".join(res.out.strip().splitlines())
        env.details["image_id"] = run.engine.image_id(env.image)[:19]


def describe_server(run: Run) -> None:
    """What the server says about itself, from outside."""
    from . import pktline

    target = run.target
    if target.server_version:
        res = run.hook(target.server_version, timeout=60)
        run.server["version (from hook)"] = (res.out or res.err).strip()[:300]
    git_repos = [r for r in run.repos if r.kind == "git"]
    envs = run.envs_of("git")
    if not (git_repos and envs):
        return
    ctx = Context(run, "server-info", envs[0], run.next_index())
    try:
        for n, url in enumerate(git_repos[0].urls):
            res = ctx.git.curl(url + "/info/refs?service=git-upload-pack")
            caps = pktline.capabilities(res.body)
            info = {
                "agent": caps.get("agent", ""),
                "server header": ", ".join(res.header("Server")),
                "http": res.version,
                "status": res.status,
            }
            run.server[f"git endpoint {n}"] = ", ".join(
                f"{k}: {v}" for k, v in info.items() if v
            )
    finally:
        ctx.close()


def execute(
    target,
    ledger,
    envs,
    engine: Engine,
    outdir: Path,
    *,
    only: list[str],
    exclude: list[str] = (),
    name_prefix: str = "conformance-",
    keep_work: bool = False,
    network: str = "host",
    strict: bool = False,
    client_env: dict[str, str] | None = None,
    scale_ladder: list[tuple[int, int]] | None = None,
    today: datetime.date | None = None,
    known_clients: set[str] | None = None,
    progress=print,
):
    """Run the selected scenarios and write the reports.

    Returns (outcomes, passed, reasons, report).
    """
    from . import scale as scale_probe

    instances = select(envs, only, list(exclude))
    if not instances:
        raise HarnessError("no scenario matches the selection")
    require_outside_repository(outdir, "the output directory")
    outdir.mkdir(parents=True, exist_ok=True)
    clients = (known_clients or {e.alias for e in envs}) | {ALL_CLIENTS}
    problems = ledger.problems(today or datetime.date.today(), set(SCENARIOS), clients)
    run = Run(
        target,
        envs,
        engine,
        outdir,
        name_prefix=name_prefix,
        keep_work=keep_work,
        network=network,
        client_env=client_env,
    )
    try:
        describe_clients(run)
        outcomes = run_all(run, instances, progress=progress)
        apply_ledger(outcomes, ledger)
        if scale_ladder:
            scale_probe.run_probe(run, scale_ladder)
        describe_server(run)
    finally:
        run.cleanup()
    passed, reasons = verdict(outcomes, problems, strict)
    report = write_reports(run, outcomes, passed, reasons, ledger.path)
    return outcomes, passed, reasons, report


def cmd_run(args) -> int:
    target = load_target(args.target)
    ledger = load_ledger(args.ledger)
    specs = image_specs(args.versions)
    envs = envs_from_specs(specs, args.client)
    engine = Engine(args.engine)
    missing = [e.image for e in envs if not engine.image_exists(e.image)]
    if missing:
        raise HarnessError(
            f"client images not built: {', '.join(missing)} (run `images` first)"
        )
    stamp = datetime.datetime.now().strftime("%Y%m%d-%H%M%S")
    outdir = (args.out or Path("conformance-out") / f"{target.name}-{stamp}").resolve()
    print(f"target {target.name}: output in {outdir}", flush=True)
    outcomes, passed, reasons, report = execute(
        target,
        ledger,
        envs,
        engine,
        outdir,
        only=args.only,
        exclude=args.exclude,
        name_prefix=args.name_prefix,
        keep_work=args.keep_work,
        network=args.network,
        strict=args.strict,
        scale_ladder=args.scale_ladder if args.scale else None,
        today=args.today,
        known_clients={s.alias for s in specs},
        client_env=dict(item.split("=", 1) for item in args.client_env),
        progress=lambda line: print(line, flush=True),
    )
    counts = ", ".join(f"{n} {status}" for status, n in report["counts"].items() if n)
    print(f"\n{'PASSED' if passed else 'FAILED'}: {counts}")
    for reason in reasons:
        print(f"  - {reason}")
    print(f"reports: {outdir}/summary.md, report.json, junit.xml")
    return 0 if passed else 1


def parse_ladder(text: str) -> list[tuple[int, int]]:
    try:
        return [tuple(int(n) for n in step.split("x")) for step in text.split(",")]
    except ValueError:
        raise argparse.ArgumentTypeError("expected COMMITSxFILES[,COMMITSxFILES...]")


def main(argv: list[str] | None = None) -> int:
    if sys.version_info < MIN_PYTHON:
        print("conformance needs Python %d.%d or newer" % MIN_PYTHON, file=sys.stderr)
        return 2
    parser = argparse.ArgumentParser(
        prog="conformance",
        description="Black-box conformance tests for a Mononoke deployment.",
    )
    parser.add_argument("--engine", default="podman", help="container engine binary")
    parser.add_argument(
        "--versions",
        type=Path,
        default=DEFAULT_VERSIONS,
        help="pinned client versions (default: images/versions.toml)",
    )
    sub = parser.add_subparsers(dest="command", required=True)

    images = sub.add_parser(
        "images", help="build the client images and prove they work"
    )
    images.add_argument("--force", action="store_true", help="rebuild existing images")
    images.add_argument(
        "--check-only", action="store_true", help="only prove the images"
    )
    images.add_argument(
        "--build-network", help="network mode for the build (e.g. host)"
    )
    images.add_argument("--jobs", type=int, default=8, help="parallel compile jobs")
    images.set_defaults(func=cmd_images)

    listing = sub.add_parser("list", help="list scenarios")
    listing.set_defaults(func=cmd_list)

    run = sub.add_parser("run", help="run scenarios against a target")
    run.add_argument(
        "--target", type=Path, required=True, help="target description (TOML)"
    )
    run.add_argument(
        "--ledger",
        type=Path,
        default=DEFAULT_LEDGER,
        help="expected-failure ledger (default: ledger.toml)",
    )
    run.add_argument("--out", type=Path, help="output directory")
    run.add_argument(
        "--only",
        action="append",
        default=[],
        metavar="GLOB",
        help="run only scenarios matching GLOB (repeatable)",
    )
    run.add_argument("--exclude", action="append", default=[], metavar="GLOB")
    run.add_argument(
        "--client",
        action="append",
        default=[],
        metavar="NAME",
        help="use only this client environment (repeatable)",
    )
    run.add_argument(
        "--strict",
        action="store_true",
        help="a skipped scenario fails the run (use for release gating)",
    )
    run.add_argument("--scale", action="store_true", help="also run the scale probe")
    run.add_argument(
        "--scale-ladder",
        type=parse_ladder,
        default=parse_ladder("100x50,1000x200,5000x1000"),
        metavar="CxF,...",
        help="commits x files per step of the scale probe",
    )
    run.add_argument(
        "--keep-work",
        action="store_true",
        help="keep client work directories and created repositories",
    )
    run.add_argument(
        "--name-prefix", default="conformance-", help="container name prefix"
    )
    run.add_argument(
        "--network", default="host", help="network of the client containers"
    )
    run.add_argument(
        "--public-corpus",
        type=Path,
        metavar="FILE",
        help="also round-trip the pinned public repositories listed in FILE",
    )
    run.add_argument(
        "--public-proxy",
        metavar="URL",
        help="HTTP proxy for downloading the public repositories",
    )
    run.add_argument(
        "--client-env",
        action="append",
        default=[],
        metavar="KEY=VALUE",
        help="environment variable for the client containers (repeatable)",
    )
    run.add_argument(
        "--today",
        type=datetime.date.fromisoformat,
        help="date used for ledger expiry (default: today)",
    )
    run.set_defaults(func=cmd_run)

    reference.add_parser(sub)
    selftest.add_parser(sub)

    args = parser.parse_args(argv)
    from . import scenarios  # noqa: F401  (registers the scenarios)

    if getattr(args, "public_corpus", None):
        from .scenarios import public

        public.register(args.public_corpus, args.public_proxy)
    try:
        return args.func(args)
    except HarnessError as e:
        print(f"conformance: {e}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
