# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""Reports: JSON and JUnit XML for machines, Markdown for people."""

from __future__ import annotations

import datetime
import json
import xml.etree.ElementTree as ET
from pathlib import Path

from .runner import ERROR, FAIL, PASS, SKIP, XFAIL, XPASS, Outcome, Run

ORDER = (FAIL, ERROR, XPASS, XFAIL, SKIP, PASS)


def as_dict(
    run: Run, outcomes: list[Outcome], passed: bool, reasons: list[str], ledger_path
) -> dict:
    counts = {status: sum(o.status == status for o in outcomes) for status in ORDER}
    return {
        "target": run.target.name,
        "description": run.target.description,
        "run_id": run.runid,
        "started": run.started.isoformat(timespec="seconds"),
        "finished": datetime.datetime.now(datetime.timezone.utc).isoformat(
            timespec="seconds"
        ),
        "passed": passed,
        "reasons": reasons,
        "counts": counts,
        "ledger": str(ledger_path) if ledger_path else None,
        "server": run.server,
        "clients": [
            {
                "name": e.alias,
                "kind": e.kind,
                "image": e.image,
                "version": e.version,
                **e.details,
            }
            for e in run.envs
        ],
        "scenarios": [
            {
                "id": o.id,
                "scenario": o.scenario,
                "client": o.client,
                "status": o.status,
                "seconds": round(o.seconds, 3),
                "message": o.message,
                "notes": o.notes,
                "what": o.doc,
                "ledger": (
                    {
                        "reason": o.ledger.reason,
                        "owner": o.ledger.owner,
                        "expires": o.ledger.expires.isoformat(),
                    }
                    if o.ledger
                    else None
                ),
            }
            for o in outcomes
        ],
        "scale": run.scale,
    }


def junit(report: dict, outcomes: list[Outcome]) -> ET.ElementTree:
    counts = report["counts"]
    suite = ET.Element(
        "testsuite",
        name=f"conformance:{report['target']}",
        tests=str(len(outcomes)),
        failures=str(counts[FAIL]),
        errors=str(counts[ERROR]),
        skipped=str(counts[SKIP] + counts[XFAIL]),
        time=f"{sum(o.seconds for o in outcomes):.3f}",
        timestamp=report["started"],
    )
    props = ET.SubElement(suite, "properties")
    for client in report["clients"]:
        ET.SubElement(
            props,
            "property",
            name=f"client.{client['name']}",
            value=client.get("describe") or client["version"],
        )
    for key, value in report["server"].items():
        ET.SubElement(props, "property", name=f"server.{key}", value=json.dumps(value))
    for o in outcomes:
        case = ET.SubElement(
            suite,
            "testcase",
            classname=f"conformance.{o.scenario.rsplit('.', 1)[0]}",
            name=o.id,
            time=f"{o.seconds:.3f}",
        )
        if o.status == FAIL:
            ET.SubElement(case, "failure", message=_line(o.message)).text = _xml_safe(
                o.message
            )
        elif o.status == ERROR:
            ET.SubElement(case, "error", message=_line(o.message)).text = _xml_safe(
                o.message
            )
        elif o.status == SKIP:
            ET.SubElement(case, "skipped", message=_line(o.message))
        elif o.status == XFAIL:
            ET.SubElement(
                case,
                "skipped",
                message=f"expected failure ({o.ledger.reason}): {_line(o.message)}",
            )
        if o.status in (FAIL, ERROR, XPASS) and (o.log or o.notes):
            note = (
                "expected to fail per the ledger, but passed\n"
                if o.status == XPASS
                else ""
            )
            ET.SubElement(case, "system-out").text = _xml_safe(note + o.log[-20000:])
    return ET.ElementTree(suite)


def _line(text: str) -> str:
    return _xml_safe((text.splitlines() or [""])[0][:500])


def _xml_safe(text: str) -> str:
    return "".join(c if c in "\t\n\r" or ord(c) >= 0x20 else "?" for c in text)


def markdown(report: dict) -> str:
    c = report["counts"]
    verdict = "PASSED" if report["passed"] else "FAILED"
    out = [
        f"# Conformance run: {report['target']} — {verdict}",
        "",
        f"Run `{report['run_id']}`, {report['started']} to {report['finished']} (UTC).",
        "",
        f"| passed | failed | errors | expected failures | unexpected passes | skipped |",
        f"|---|---|---|---|---|---|",
        f"| {c[PASS]} | {c[FAIL]} | {c[ERROR]} | {c[XFAIL]} | {c[XPASS]} | {c[SKIP]} |",
        "",
    ]
    if report["reasons"]:
        out += (
            ["## Why the run failed", ""] + [f"- {r}" for r in report["reasons"]] + [""]
        )
    out += ["## Versions", "", "| component | version |", "|---|---|"]
    for client in report["clients"]:
        out.append(
            f"| client `{client['name']}` | {client.get('describe') or client['version']} |"
        )
    for key, value in report["server"].items():
        out.append(
            f"| server {key} | {_cell(value if isinstance(value, str) else json.dumps(value))} |"
        )
    out.append("")

    def section(title: str, status: str, with_ledger: bool = False) -> None:
        rows = [s for s in report["scenarios"] if s["status"] == status]
        if not rows:
            return
        out.extend([f"## {title}", ""])
        for s in rows:
            line = f"- `{s['id']}`: {_cell(s['message']) or s['what']}"
            if with_ledger and s["ledger"]:
                led = s["ledger"]
                line += f" — ledger: {led['reason']} (owner {led['owner']}, expires {led['expires']})"
            out.append(line)
        out.append("")

    section("Failures", FAIL)
    section("Errors", ERROR)
    section("Expected failures that now pass (remove the ledger entry)", XPASS, True)
    section("Expected failures", XFAIL, True)
    section("Skipped", SKIP)
    notes = [(s["id"], n) for s in report["scenarios"] for n in s["notes"]]
    if notes:
        out += ["## Notes", ""] + [f"- `{sid}`: {_cell(n)}" for sid, n in notes] + [""]
    if report["scale"]:
        out += [
            "## Scale probe (informational, never gates)",
            "",
            "| client | commits | files | objects | pack MiB | push s | clone s | shallow clone s |",
            "|---|---|---|---|---|---|---|---|",
        ]
        for row in report["scale"]:
            if "error" in row:
                out.append(
                    f"| {row['client']} | {row['commits']} | {row['files']} | error: {_cell(row['error'])} |||||"
                )
                continue
            out.append(
                f"| {row['client']} | {row['commits']} | {row['files']} | {row['objects']} "
                f"| {row['pack_mib']:.1f} | {row['push_s']:.2f} | {row['clone_s']:.2f} "
                f"| {row['shallow_clone_s']:.2f} |"
            )
        out.append("")
    out += ["## Passed", ""] + [
        f"- `{s['id']}` ({s['seconds']:.1f}s)"
        for s in report["scenarios"]
        if s["status"] == PASS
    ]
    return "\n".join(out) + "\n"


def _cell(text: str) -> str:
    return " ".join(str(text).split()).replace("|", "\\|")[:600]


def write_reports(
    run: Run, outcomes: list[Outcome], passed: bool, reasons: list[str], ledger_path
) -> dict:
    report = as_dict(run, outcomes, passed, reasons, ledger_path)
    out: Path = run.outdir
    (out / "report.json").write_text(json.dumps(report, indent=2) + "\n")
    junit(report, outcomes).write(
        out / "junit.xml", encoding="utf-8", xml_declaration=True
    )
    (out / "summary.md").write_text(markdown(report))
    return report
