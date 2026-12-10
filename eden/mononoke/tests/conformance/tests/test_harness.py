# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""Unit tests of the harness's own logic. No containers, no network:
python3 -m unittest discover -s tests
"""

import datetime
import socket
import sys
import tempfile
import threading
import time
import unittest
import xml.etree.ElementTree as ET
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

from conformance import corpus, pktline  # noqa: E402
from conformance.auth import SCHEMES, Identity, secret_strings  # noqa: E402
from conformance.config import load_target  # noqa: E402
from conformance.errors import HarnessError  # noqa: E402
from conformance.gitclient import parse_header_blocks  # noqa: E402
from conformance.ledger import Entry, Ledger, load_ledger  # noqa: E402
from conformance.oracle import Snapshot, advertised, differences  # noqa: E402
from conformance.proxy import FaultProxy  # noqa: E402
from conformance.runner import (  # noqa: E402
    ERROR,
    FAIL,
    PASS,
    SKIP,
    XFAIL,
    XPASS,
    Outcome,
    apply_ledger,
    verdict,
)

TODAY = datetime.date(2026, 6, 1)


def entry(scenario="s.one", client="*", expires=datetime.date(2026, 12, 31), match=""):
    return Entry(scenario, client, "reason", "owner", expires, match)


class LedgerTest(unittest.TestCase):
    def outcomes(self, *statuses, message="boom"):
        return [
            Outcome("s.one", f"c{i}", s, message if s == FAIL else "")
            for i, s in enumerate(statuses)
        ]

    def test_unexpected_failure_fails_the_run(self):
        outcomes = self.outcomes(PASS, FAIL)
        apply_ledger(outcomes, Ledger([]))
        passed, reasons = verdict(outcomes, [], strict=False)
        self.assertFalse(passed)
        self.assertIn("s.one[c1]", reasons[0])

    def test_expected_failure_does_not_fail_the_run(self):
        outcomes = self.outcomes(FAIL, PASS)
        apply_ledger(outcomes, Ledger([entry(client="c0")]))
        self.assertEqual([o.status for o in outcomes], [XFAIL, PASS])
        self.assertTrue(verdict(outcomes, [], strict=False)[0])

    def test_expected_failure_that_passes_is_reported(self):
        outcomes = self.outcomes(PASS)
        apply_ledger(outcomes, Ledger([entry()]))
        self.assertEqual(outcomes[0].status, XPASS)
        self.assertTrue(verdict(outcomes, [], strict=False)[0])

    def test_expired_entry_fails_the_run(self):
        ledger = Ledger([entry(expires=datetime.date(2026, 5, 31))])
        problems = ledger.problems(TODAY, {"s.one"}, {"c0"})
        self.assertEqual(len(problems), 1)
        self.assertIn("expired", problems[0])
        outcomes = self.outcomes(FAIL)
        apply_ledger(outcomes, ledger)
        self.assertFalse(verdict(outcomes, problems, strict=False)[0])

    def test_entry_expiring_today_is_still_valid(self):
        self.assertEqual(
            Ledger([entry(expires=TODAY)]).problems(TODAY, {"s.one"}, set()), []
        )

    def test_unknown_names_and_duplicates_are_problems(self):
        ledger = Ledger([entry("s.typo"), entry(client="nobody"), entry(), entry()])
        problems = " ".join(ledger.problems(TODAY, {"s.one"}, {"c0"}))
        for word in ("unknown scenario", "unknown client", "listed twice"):
            self.assertIn(word, problems)

    def test_a_different_failure_is_not_expected(self):
        outcomes = self.outcomes(FAIL, message="something else broke")
        apply_ledger(outcomes, Ledger([entry(match="filter was ignored")]))
        self.assertEqual(outcomes[0].status, FAIL)
        self.assertFalse(verdict(outcomes, [], strict=False)[0])

    def test_errors_and_skips_are_never_expected(self):
        outcomes = self.outcomes(ERROR, SKIP)
        apply_ledger(outcomes, Ledger([entry()]))
        self.assertEqual([o.status for o in outcomes], [ERROR, SKIP])
        self.assertFalse(verdict(outcomes, [], strict=False)[0])

    def test_strict_fails_on_skips_and_empty_runs_fail(self):
        outcomes = self.outcomes(PASS, SKIP)
        self.assertTrue(verdict(outcomes, [], strict=False)[0])
        self.assertFalse(verdict(outcomes, [], strict=True)[0])
        self.assertFalse(verdict([], [], strict=False)[0])
        self.assertFalse(verdict(self.outcomes(SKIP, SKIP), [], strict=False)[0])

    def test_exact_client_wins_over_wildcard(self):
        ledger = Ledger([entry(client="*"), entry(client="c0", match="exact")])
        self.assertEqual(ledger.find("s.one", "c0").match, "exact")
        self.assertEqual(ledger.find("s.one", "c1").match, "")
        self.assertIsNone(ledger.find("s.two", "c0"))

    def test_load_rejects_incomplete_entries(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "ledger.toml"
            path.write_text(
                '[[expected_failure]]\nscenario = "s.one"\nclient = "*"\n'
                'reason = "r"\nexpires = 2027-01-01\n'
            )
            with self.assertRaisesRegex(HarnessError, "owner is required"):
                load_ledger(path)
            path.write_text(
                '[[expected_failure]]\nscenario = "s.one"\nclient = "*"\n'
                'reason = "r"\nowner = "o"\nexpires = "soon"\n'
            )
            with self.assertRaisesRegex(HarnessError, "must be a date"):
                load_ledger(path)
            path.write_text(
                '[[expected_failure]]\nscenario = "s.one"\nclient = "*"\n'
                'reason = "r"\nowner = "o"\nexpires = 2027-01-01\n'
            )
            self.assertEqual(
                load_ledger(path).entries[0].expires, datetime.date(2027, 1, 1)
            )

    def test_the_shipped_ledger_loads(self):
        load_ledger(Path(__file__).resolve().parent.parent / "ledger.toml")


class OracleTest(unittest.TestCase):
    def test_equal_snapshots_have_no_differences(self):
        snap = Snapshot({"refs/heads/main": "a" * 40}, {"a" * 40, "b" * 40})
        self.assertEqual(
            differences(snap, Snapshot(dict(snap.refs), set(snap.objects))), []
        )

    def test_every_kind_of_difference_is_reported(self):
        want = Snapshot(
            {"refs/heads/main": "a" * 40, "refs/tags/v1": "b" * 40},
            {"a" * 40, "b" * 40, "c" * 40},
        )
        got = Snapshot(
            {"refs/heads/main": "d" * 40, "refs/heads/extra": "a" * 40},
            {"a" * 40, "d" * 40},
        )
        text = " ".join(differences(want, got))
        for word in (
            "1 ref(s) missing: refs/tags/v1",
            "1 unexpected ref(s): refs/heads/extra",
            "point elsewhere",
            "2 object(s) missing",
            "1 unexpected object(s)",
        ):
            self.assertIn(word, text)

    def test_advertised_drops_peeled_and_foreign_refs(self):
        listing = {
            "HEAD": "a",
            "refs/heads/main": "a",
            "refs/tags/v1": "b",
            "refs/tags/v1^{}": "a",
            "refs/pull/1/head": "c",
            "refs/heads/rt/x": "d",
        }
        self.assertEqual(
            set(advertised(listing)),
            {"refs/heads/main", "refs/tags/v1", "refs/heads/rt/x"},
        )
        self.assertEqual(set(advertised(listing, "rt/")), {"refs/heads/rt/x"})


class CorpusTest(unittest.TestCase):
    def test_generation_is_deterministic(self):
        one, two = corpus.build(corpus.SHAPES), corpus.build(corpus.SHAPES)
        self.assertEqual(one.stream, two.stream)
        self.assertEqual(one.fingerprint(), two.fingerprint())

    def test_seed_and_prefix_change_the_corpus(self):
        base = corpus.build(("history",), corpus.Params(commits=5, files=3))
        other = corpus.build(
            ("history",), corpus.Params(commits=5, files=3, seed="other")
        )
        prefixed = corpus.build(
            ("history",), corpus.Params(commits=5, files=3), prefix="p/"
        )
        self.assertNotEqual(base.stream, other.stream)
        self.assertIn(b"commit refs/heads/p/main\n", prefixed.stream)
        self.assertNotIn(b"commit refs/heads/main\n", prefixed.stream)

    def test_every_shape_builds_alone(self):
        for shape in corpus.SHAPES:
            built = corpus.build(
                (shape,), corpus.Params(commits=8, files=4, large_file_kb=8)
            )
            self.assertTrue(built.stream.endswith(b"done\n"), shape)
        self.assertTrue(corpus.build(("lfs",)).lfs_objects)
        with self.assertRaises(HarnessError):
            corpus.build(("nonsense",))

    def test_path_quoting(self):
        self.assertEqual(
            corpus.quote_path(b"dir/plain-name.txt"), b"dir/plain-name.txt"
        )
        self.assertEqual(corpus.quote_path(b"with space"), b'"with space"')
        self.assertEqual(corpus.quote_path(b'q"\\\n\xff'), b'"q\\"\\\\\\012\\377"')

    def test_lfs_pointer(self):
        oid, pointer = corpus.lfs_pointer(b"hello")
        self.assertEqual(
            oid, "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        )
        self.assertEqual(
            pointer.decode().splitlines()[1:], [f"oid sha256:{oid}", "size 5"]
        )


class PktLineTest(unittest.TestCase):
    def test_round_trip(self):
        data = pktline.pkt(b"hello\n") + pktline.FLUSH + pktline.pkt(b"world")
        self.assertEqual(pktline.parse(data), [b"hello\n", b"world"])
        self.assertEqual(pktline.parse(b"<html>not pkt-line</html>"), [])

    def test_receive_pack_request(self):
        req = pktline.receive_pack_request("a" * 40, "b" * 40, "refs/heads/x")
        (line,) = pktline.parse(req)
        self.assertTrue(
            line.startswith(b"a" * 40 + b" " + b"b" * 40 + b" refs/heads/x\0")
        )
        self.assertTrue(req.endswith(pktline.FLUSH))

    def test_report_status(self):
        body = (
            pktline.pkt(b"unpack ok\n")
            + pktline.pkt(b"ok refs/heads/a\n")
            + pktline.pkt(b"ng refs/heads/b stale info\n")
            + pktline.FLUSH
        )
        self.assertEqual(
            pktline.report_status(body),
            {"unpack": "ok", "refs/heads/a": "ok", "refs/heads/b": "ng stale info"},
        )
        self.assertEqual(pktline.report_status(b"Forbidden"), {})

    def test_capabilities(self):
        v0 = (
            pktline.pkt(b"# service=git-upload-pack\n")
            + pktline.FLUSH
            + pktline.pkt(b"0" * 40 + b" HEAD\0multi_ack agent=git/2.50.0\n")
            + pktline.pkt(b"1" * 40 + b" refs/heads/main\n")
            + pktline.FLUSH
        )
        self.assertEqual(pktline.capabilities(v0)["agent"], "git/2.50.0")
        v2 = (
            pktline.pkt(b"version 2\n")
            + pktline.pkt(b"agent=server/1.0\n")
            + pktline.pkt(b"fetch=shallow filter\n")
            + pktline.FLUSH
        )
        caps = pktline.capabilities(v2)
        self.assertEqual(
            (caps["agent"], caps["fetch"]), ("server/1.0", "shallow filter")
        )


class AuthTest(unittest.TestCase):
    ident = Identity("writer", "wr@iter", "s3cr3t/tok en")

    def test_basic(self):
        basic = SCHEMES["basic"]
        creds = basic.git_credentials(self.ident, ["https://h:1"])
        self.assertEqual(creds, "https://wr%40iter:s3cr3t%2Ftok%20en@h:1\n")
        self.assertIn("helper = store", basic.git_config(self.ident, ["https://h:1"]))
        self.assertEqual(
            basic.git_credentials(Identity("anonymous"), ["https://h:1"]), ""
        )

    def test_bearer_is_scoped_to_the_target_origin(self):
        config = SCHEMES["bearer"].git_config(self.ident, ["https://h:1"])
        self.assertIn('[http "https://h:1/"]', config)
        self.assertIn("extraHeader = Authorization: Bearer s3cr3t/tok en", config)
        headers = SCHEMES["bearer"].sapling_config(self.ident)["edenapi"]["headers"]
        self.assertEqual(headers, '{"Authorization": "Bearer s3cr3t/tok en"}')

    def test_every_form_of_a_secret_is_known(self):
        forms = secret_strings(self.ident)
        self.assertIn("s3cr3t/tok en", forms)
        self.assertIn("s3cr3t%2Ftok%20en", forms)
        self.assertEqual(len(forms), 3)
        self.assertEqual(secret_strings(Identity("anonymous")), [])


class ConfigTest(unittest.TestCase):
    def load(self, text):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "target.toml"
            path.write_text(text)
            return load_target(path)

    def test_minimal(self):
        target = self.load('[git]\nurls = ["https://h/{repo}.git"]\n')
        self.assertEqual(target.git_url("r"), "https://h/r.git")
        self.assertEqual(target.has("git"), "")
        self.assertNotEqual(target.has("sapling"), "")
        self.assertNotEqual(target.has("endpoints:2"), "")
        self.assertNotEqual(target.has("hook:disrupt"), "")
        self.assertNotEqual(target.has("token-auth"), "")
        self.assertNotEqual(target.has("token-auth:sapling"), "")
        self.assertNotEqual(target.has("open-urls"), "")

    def test_git_and_sapling_can_use_different_schemes(self):
        target = self.load(
            '[git]\nurls = ["https://h/{repo}"]\n[auth]\nscheme = "mtls"\n'
            'sapling_scheme = "bearer"\n[users.writer]\ntoken = "abcdefgh"\n'
        )
        self.assertNotEqual(target.has("token-auth"), "")
        self.assertEqual(target.has("token-auth:sapling"), "")

    def test_every_scenario_requirement_is_a_known_capability(self):
        from conformance import scenarios  # noqa: F401
        from conformance.registry import SCENARIOS

        target = self.load('[git]\nurls = ["https://h/{repo}.git"]\n')
        self.assertGreater(len(SCENARIOS), 50)
        for sc in SCENARIOS.values():
            for capability in sc.requires:
                target.has(capability)  # raises on an unknown capability

    def test_typos_are_errors(self):
        with self.assertRaisesRegex(HarnessError, "unknown keys"):
            self.load('[git]\nurl = ["https://h/{repo}.git"]\n')
        with self.assertRaisesRegex(HarnessError, "unknown role"):
            self.load(
                '[git]\nurls = ["https://h/{repo}"]\n[users.admin]\ntoken = "x"\n'
            )
        with self.assertRaisesRegex(HarnessError, "placeholder"):
            self.load('[git]\nurls = ["https://h/fixed.git"]\n')
        with self.assertRaisesRegex(HarnessError, "users.writer"):
            self.load('[git]\nurls = ["https://h/{repo}"]\n[auth]\nscheme = "basic"\n')

    def test_sapling_repo_url_defaults_to_the_slapi_host(self):
        target = self.load('[sapling]\nslapi_url = "https://h:8443/edenapi/"\n')
        self.assertEqual(target.sl_repo_url, "mononoke://h:8443/{repo}")

    def test_example_targets_parse(self):
        import tomllib

        for path in (Path(__file__).resolve().parent.parent / "targets").glob("*.toml"):
            tomllib.loads(path.read_text())


class WorkDirectoryTest(unittest.TestCase):
    def test_directories_inside_a_repository_are_refused(self):
        from conformance.errors import require_outside_repository

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            require_outside_repository(root / "out", "the output directory")
            for marker in (".git", ".sl", ".hg"):
                repo = root / f"repo{marker}"
                (repo / marker).mkdir(parents=True)
                for inside in (repo, repo / "a" / "b"):
                    with self.assertRaisesRegex(HarnessError, "inside the repository"):
                        require_outside_repository(inside, "the output directory")
            # A worktree's .git is a file, not a directory.
            worktree = root / "worktree"
            worktree.mkdir()
            (worktree / ".git").write_text("gitdir: elsewhere\n")
            with self.assertRaises(HarnessError):
                require_outside_repository(
                    worktree / "conformance-out", "the output directory"
                )

    def test_the_harness_refuses_to_run_inside_its_own_checkout(self):
        from conformance.cli import main

        here = Path(__file__).resolve().parent.parent
        if not any((p / ".git").exists() for p in here.parents):
            self.skipTest("not in a checkout")
        with tempfile.TemporaryDirectory() as tmp:
            target = Path(tmp) / "t.toml"
            target.write_text('[git]\nurls = ["https://127.0.0.1:9/{repo}.git"]\n')
            code = main(
                [
                    "--engine",
                    "true",
                    "run",
                    "--target",
                    str(target),
                    "--out",
                    str(here / "conformance-out" / "x"),
                ]
            )
        self.assertEqual(code, 2)
        self.assertFalse((here / "conformance-out").exists())


class MiscTest(unittest.TestCase):
    def test_header_blocks(self):
        raw = (
            b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 401 Unauthorized\r\n"
            b'WWW-Authenticate: Basic realm="x"\r\nContent-Length: 0\r\n\r\n'
        )
        self.assertEqual(
            parse_header_blocks(raw),
            [("WWW-Authenticate", 'Basic realm="x"'), ("Content-Length", "0")],
        )


class ProxyTest(unittest.TestCase):
    def setUp(self):
        self.server = socket.socket()
        self.server.bind(("127.0.0.1", 0))
        self.server.listen(4)
        self.received = bytearray()
        threading.Thread(target=self.serve, daemon=True).start()

    def tearDown(self):
        self.server.close()

    def serve(self):
        while True:
            try:
                conn, _ = self.server.accept()
            except OSError:
                return
            with conn:
                while data := conn.recv(65536):
                    self.received += data
                conn.sendall(b"done")

    def connect(self, proxy):
        sock = socket.create_connection(("127.0.0.1", int(proxy.url.rsplit(":", 1)[1])))
        port = self.server.getsockname()[1]
        sock.sendall(b"CONNECT 127.0.0.1:%d HTTP/1.1\r\nHost: x\r\n\r\n" % port)
        self.assertTrue(sock.recv(4096).startswith(b"HTTP/1.1 200"))
        return sock

    def test_tunnel_passes_bytes_both_ways(self):
        with FaultProxy() as proxy:
            sock = self.connect(proxy)
            sock.sendall(b"x" * 100_000)
            sock.shutdown(socket.SHUT_WR)
            self.assertEqual(sock.recv(16), b"done")
            self.assertEqual(len(self.received), 100_000)
            self.assertEqual(proxy.uploaded, 100_000)

    def test_cut_resets_the_connection_midway(self):
        with FaultProxy(cut_after=50_000) as proxy:
            sock = self.connect(proxy)
            with self.assertRaises(OSError):
                for _ in range(100):
                    sock.sendall(b"x" * 10_000)
                    time.sleep(0.01)
                sock.recv(16)
                raise OSError("connection closed")
            self.assertTrue(proxy.cut.is_set())
            self.assertLess(len(self.received), 100_000)

    def test_throttle_slows_the_upload(self):
        with FaultProxy(upload_bps=200_000) as proxy:
            sock = self.connect(proxy)
            start = time.monotonic()
            sock.sendall(b"x" * 100_000)
            sock.shutdown(socket.SHUT_WR)
            self.assertEqual(sock.recv(16), b"done")
            self.assertGreater(time.monotonic() - start, 0.3)
            self.assertTrue(proxy.wait_uploaded(100_000, timeout=1))


class ReportTest(unittest.TestCase):
    def test_reports_are_written_and_well_formed(self):
        from conformance.config import Target
        from conformance.report import write_reports
        from conformance.runner import ClientEnv, Run

        with tempfile.TemporaryDirectory() as tmp:
            target = Target(
                name="unit",
                path=Path(tmp) / "t.toml",
                git_urls=["https://h/{repo}.git"],
            )
            run = Run(
                target, [ClientEnv("git-latest", "git", "img", "9.9")], None, Path(tmp)
            )
            run.server["agent"] = "server/1.0"
            outcomes = [
                Outcome("a.pass", "git-latest", PASS, seconds=1.0),
                Outcome(
                    "a.fail", "git-latest", FAIL, "it broke\x00badly", log="$ git push"
                ),
                Outcome("a.skip", "git-latest", SKIP, "no hook"),
                Outcome(
                    "a.xfail", "git-latest", XFAIL, "known", ledger=entry("a.xfail")
                ),
            ]
            report = write_reports(
                run, outcomes, False, ["1 unexpected failure(s)"], None
            )
            self.assertEqual(report["counts"][FAIL], 1)
            suite = ET.parse(Path(tmp) / "junit.xml").getroot()
            self.assertEqual(
                (suite.get("tests"), suite.get("failures"), suite.get("skipped")),
                ("4", "1", "2"),
            )
            summary = (Path(tmp) / "summary.md").read_text()
            for text in (
                "FAILED",
                "a.fail[git-latest]",
                "server/1.0",
                "9.9",
                "no hook",
            ):
                self.assertIn(text, summary)


if __name__ == "__main__":
    unittest.main()
