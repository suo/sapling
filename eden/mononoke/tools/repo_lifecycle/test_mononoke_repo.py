#!/usr/bin/env python3
# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""Tests of mononoke_repo.py that need git but no Mononoke.

python3 -m unittest test_mononoke_repo
"""

import contextlib
import hashlib
import io
import json
import os
import signal
import socket
import stat
import subprocess
import sys
import tempfile
import time
import unittest
import unittest.mock
import urllib.error
import urllib.request
from pathlib import Path

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import mononoke_repo  # noqa: E402
from mononoke_repo import Failure, GitAccess, RepoRef, Runner  # noqa: E402

GIT_ENV = {
    "GIT_AUTHOR_NAME": "test",
    "GIT_AUTHOR_EMAIL": "test@example.com",
    "GIT_COMMITTER_NAME": "test",
    "GIT_COMMITTER_EMAIL": "test@example.com",
    "GIT_CONFIG_GLOBAL": "/dev/null",
    "GIT_CONFIG_SYSTEM": "/dev/null",
}


B1, B2 = "a" * 64, "b" * 64
G1, G2 = "c" * 40, "d" * 40


class TempDirTest(unittest.TestCase):
    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.tmp = Path(tmp.name)
        self.runner = Runner(self.tmp / "work", ["--config", "/etc/mononoke"])
        self.runner.begin("test")
        patch = unittest.mock.patch.dict(os.environ, GIT_ENV)
        patch.start()
        self.addCleanup(patch.stop)

    def git(self, repo: Path, *args: str) -> str:
        out = subprocess.run(
            ["git", "-C", str(repo), *args], check=True, capture_output=True, text=True
        )
        return out.stdout.strip()

    def make_repo(self, name: str) -> Path:
        repo = self.tmp / name
        subprocess.run(["git", "init", "-q", "-b", "trunk", str(repo)], check=True)
        for i in range(3):
            (repo / f"file{i}").write_text(f"content {i}\n")
            self.git(repo, "add", ".")
            self.git(repo, "commit", "-q", "-m", f"commit {i}")
        self.git(repo, "tag", "-a", "-m", "release", "v1")
        self.git(repo, "tag", "light", "HEAD~1")
        self.git(repo, "branch", "side", "HEAD~2")
        return repo


class ArgumentTest(unittest.TestCase):
    def test_mononoke_args_come_before_the_command(self) -> None:
        self.assertEqual(
            mononoke_repo.split_args(
                ["--config", "/c", "--deployment", "d", "verify", "--repo", "r"]
            ),
            (["--config", "/c", "--deployment", "d"], ["verify", "--repo", "r"]),
        )
        self.assertEqual(
            mononoke_repo.split_args(["import-git", "--repo", "verify"])[0], []
        )

    def test_without_a_command_everything_goes_to_the_parser(self) -> None:
        self.assertEqual(mononoke_repo.split_args(["--help"]), ([], ["--help"]))

    def test_cache_mode_is_added_unless_given(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            self.assertIn("--cache-mode=disabled", Runner(Path(tmp), []).mononoke_args)
            given = Runner(Path(tmp), ["--cache-mode=local-only"]).mononoke_args
            self.assertEqual(given, ["--cache-mode=local-only"])

    def test_tools_come_from_the_environment(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            runner = Runner(Path(tmp), ["--deployment", "d"])
            with unittest.mock.patch.dict(
                os.environ, {"MONONOKE_ADMIN": "/opt/admin", "GIT": "/opt/git"}
            ):
                self.assertEqual(
                    runner.mononoke("admin", "list-repos"),
                    [
                        "/opt/admin",
                        "--deployment",
                        "d",
                        "--cache-mode=disabled",
                        "list-repos",
                    ],
                )
                self.assertEqual(runner.tool("git"), "/opt/git")
            with unittest.mock.patch.dict(os.environ, {"MONONOKE_WALKER": ""}):
                self.assertEqual(runner.tool("walker"), "walker")

    def test_gitimport_is_told_its_service_only_for_a_deployment(self) -> None:
        needs = mononoke_repo.gitimport_needs_service
        self.assertTrue(needs(["--config", "/c", "--deployment", "d"]))
        self.assertTrue(needs(["--deployment=d"]))
        self.assertFalse(needs(["--deployment", "d", "--service", "GITIMPORT"]))
        self.assertFalse(needs(["--deployment", "d", "--service=GITIMPORT"]))
        self.assertFalse(needs(["--config-tier", "t"]))


class ParseTest(unittest.TestCase):
    def test_repo_config(self) -> None:
        text = json.dumps(
            {
                "default_commit_identity_scheme": 3,
                "repo_config": {"git_configs": {"git_lfs_interpret_pointers": True}},
            }
        )
        self.assertEqual(
            mononoke_repo.parse_repo_config(text),
            mononoke_repo.RepoConfig(True, True, True),
        )
        text = json.dumps(
            {
                "default_commit_identity_scheme": 2,
                "repo_config": {"pushrebase": {"casefolding_check": False}},
            }
        )
        self.assertEqual(
            mononoke_repo.parse_repo_config(text),
            mononoke_repo.RepoConfig(False, False, False),
        )

    def test_path_prefixes(self) -> None:
        self.assertEqual(list(mononoke_repo.path_prefixes("a")), ["a"])
        self.assertEqual(
            list(mononoke_repo.path_prefixes("a/b/c")), ["a", "a/b", "a/b/c"]
        )

    def test_derived_check(self) -> None:
        text = (
            "fsnodes: derived\n"
            "git_commits: not derived for 2 of 7 bookmark commits\n"
            "Error: repo lacks 1 of 2 derived data types for some bookmark\n"
        )
        self.assertEqual(
            mononoke_repo.parse_derived_check(text), {"fsnodes": 0, "git_commits": 2}
        )
        self.assertEqual(mononoke_repo.parse_derived_check(""), {})

    def test_a_repo_of_any_scheme_can_derive_git_data(self) -> None:
        types = ["git_commits", "git_delta_manifests_v3", "hgchangesets"]
        self.assertTrue(mononoke_repo.derives_git_data(types))
        self.assertFalse(mononoke_repo.derives_git_data(types[1:]))
        self.assertFalse(mononoke_repo.derives_git_data(["git_commits", "unodes"]))

    def test_repo_refs(self) -> None:
        listing = f"bonsai={B1} git={G1} heads/main\n{B2} tags/no git id\n"
        self.assertEqual(
            mononoke_repo.parse_repo_refs(listing),
            {
                "refs/heads/main": RepoRef(B1, G1),
                "refs/tags/no git id": RepoRef(B2, ""),
            },
        )
        # A line that is not understood must not make a ref look absent.
        with self.assertRaises(Failure):
            mononoke_repo.parse_repo_refs(f"{G1} heads/main\n")

    def test_ref_changes(self) -> None:
        before = {"refs/heads/a": RepoRef(B1, ""), "refs/heads/gone": RepoRef(B2, "")}
        now = {"refs/heads/a": RepoRef(B1, G1), "refs/heads/new": RepoRef(B2, G2)}
        self.assertEqual(
            mononoke_repo.ref_changes(before, now),
            [
                f"    refs/heads/gone: {B2[:12]} -> absent",
                f"    refs/heads/new: absent -> {G2[:12]}",
            ],
        )
        moved = {**before, "refs/heads/a": RepoRef(B2, G2)}
        self.assertEqual(
            mononoke_repo.ref_changes(before, moved),
            [f"    refs/heads/a: {B1[:12]} -> {G2[:12]}"],
        )
        self.assertEqual(mononoke_repo.ref_changes(before, dict(before)), [])

    def test_keeping_and_deleting_missing_refs_contradict(self) -> None:
        argv = ["import-git", "--repo", "r", "--source", "s"]
        mononoke_repo.parse_args(argv + ["--keep-missing-refs"])
        mononoke_repo.parse_args(argv + ["--delete-missing-refs"])
        err = io.StringIO()
        with self.assertRaises(SystemExit), contextlib.redirect_stderr(err):
            mononoke_repo.parse_args(
                argv + ["--keep-missing-refs", "--delete-missing-refs"]
            )
        self.assertIn("not allowed with argument", err.getvalue())

    def test_sorted_diff(self) -> None:
        diff = list(
            mononoke_repo.sorted_diff(["a", "c", "d", "f"], ["b", "c", "e", "f", "g"])
        )
        self.assertEqual(
            diff, [("-", "a"), ("+", "b"), ("-", "d"), ("+", "e"), ("+", "g")]
        )
        self.assertEqual(list(mononoke_repo.sorted_diff([], [])), [])
        self.assertEqual(list(mononoke_repo.sorted_diff(["a"], [])), [("-", "a")])


class RunnerTest(TempDirTest):
    def test_output_goes_to_the_stage_log(self) -> None:
        code, out = self.runner.run(["sh", "-c", "echo to-log; echo to-log-too >&2"])
        self.assertEqual((code, out), (0, ""))
        log = (self.runner.log_dir / "test.log").read_text()
        self.assertIn("to-log\n", log)
        self.assertIn("to-log-too\n", log)

    def test_captured_stdout_is_returned(self) -> None:
        self.assertEqual(
            self.runner.run(["sh", "-c", "echo out; echo err >&2"], capture=True),
            (0, "out\n"),
        )

    def test_a_failing_command_fails_the_stage_with_its_output(self) -> None:
        with self.assertRaises(Failure) as raised:
            self.runner.run(["sh", "-c", "echo the reason >&2; exit 3"])
        self.assertIn("test: sh exited with 3", str(raised.exception))
        self.assertIn("the reason", str(raised.exception))
        self.assertEqual(self.runner.run(["sh", "-c", "exit 3"], check=False)[0], 3)

    def test_a_missing_program_fails_the_stage(self) -> None:
        with self.assertRaises(Failure):
            self.runner.run(["/nonexistent/program"])

    def test_report_records_time_and_memory_of_each_stage(self) -> None:
        self.runner.run(["sh", "-c", "true"])
        self.runner.end("done")
        self.runner.write_report(self.tmp / "report.json", {"command": "x"})
        report = json.loads((self.tmp / "report.json").read_text())
        self.assertEqual(report["command"], "x")
        (stage,) = report["stages"]
        self.assertEqual((stage["name"], stage["detail"]), ("test", "done"))
        self.assertGreater(stage["max_rss_kb"], 0)
        self.assertGreaterEqual(stage["seconds"], 0)


class FetchTest(TempDirTest):
    def test_fetch_mirrors_branches_and_tags_and_follows_the_source(self) -> None:
        source = self.make_repo("source")
        self.git(source, "update-ref", "refs/pull/1/head", "HEAD")
        mirror = self.tmp / "mirror.git"
        summary, head = mononoke_repo.fetch_source(
            self.runner,
            GitAccess("SOURCE", str(source)),
            mirror,
            mononoke_repo.DEFAULT_REFSPECS,
        )
        self.assertEqual(head, "refs/heads/trunk")
        self.assertEqual(summary, "3 commits, 4 refs (2 tags), HEAD refs/heads/trunk")
        refs = mononoke_repo.list_refs(self.runner, mirror)
        self.assertEqual(
            sorted(refs),
            ["refs/heads/side", "refs/heads/trunk", "refs/tags/light", "refs/tags/v1"],
        )
        # The annotated tag is kept as a tag object.
        self.assertEqual(
            refs["refs/tags/v1"], self.git(source, "rev-parse", "refs/tags/v1")
        )
        self.assertEqual(
            mononoke_repo.head_ref(self.runner, mirror), "refs/heads/trunk"
        )

        # A second fetch picks up new, moved and deleted refs.
        self.git(source, "branch", "-D", "side")
        self.git(source, "tag", "-f", "light", "HEAD")
        self.git(source, "checkout", "-q", "-b", "next")
        self.git(source, "commit", "-q", "--allow-empty", "-m", "more")
        _, head = mononoke_repo.fetch_source(
            self.runner,
            GitAccess("SOURCE", str(source)),
            mirror,
            mononoke_repo.DEFAULT_REFSPECS,
        )
        self.assertEqual(head, "refs/heads/next")
        refs = mononoke_repo.list_refs(self.runner, mirror)
        self.assertEqual(
            sorted(refs),
            ["refs/heads/next", "refs/heads/trunk", "refs/tags/light", "refs/tags/v1"],
        )
        self.assertEqual(
            refs["refs/tags/light"], self.git(source, "rev-parse", "refs/heads/trunk")
        )

    def test_refspecs_choose_the_refs(self) -> None:
        source = self.make_repo("source")
        mirror = self.tmp / "mirror.git"
        mononoke_repo.fetch_source(
            self.runner,
            GitAccess("SOURCE", str(source)),
            mirror,
            ["+refs/heads/trunk:refs/heads/trunk"],
        )
        self.assertEqual(
            list(mononoke_repo.list_refs(self.runner, mirror)), ["refs/heads/trunk"]
        )

    def test_git_never_acts_on_an_enclosing_repository(self) -> None:
        outer = self.make_repo("outer")
        refs = self.git(outer, "for-each-ref")
        # A work directory inside a checkout, with a mirror that is not (or
        # is no longer) a repository.
        mirror = outer / "work" / "source.git"
        mirror.mkdir(parents=True)
        (mirror / "HEAD").write_text("ref: refs/heads/trunk\n")
        code, _ = mononoke_repo.git(
            self.runner, mirror, "rev-parse", "--git-dir", capture=True, check=False
        )
        self.assertNotEqual(code, 0)
        with self.assertRaises(Failure):
            mononoke_repo.write_object_list(self.runner, mirror, self.tmp / "objects")
        other = self.make_repo("other")
        with self.assertRaises(Failure):
            mononoke_repo.fetch_source(
                self.runner,
                GitAccess("SOURCE", str(other)),
                mirror,
                mononoke_repo.DEFAULT_REFSPECS,
            )
        self.assertEqual(self.git(outer, "for-each-ref"), refs)
        self.assertFalse((outer / ".git" / "refs" / "remotes").exists())
        self.assertNotIn("origin", self.git(outer, "config", "--list"))

    def test_a_source_without_matching_refs_fails(self) -> None:
        empty = self.tmp / "empty"
        subprocess.run(["git", "init", "-q", str(empty)], check=True)
        with self.assertRaises(Failure):
            mononoke_repo.fetch_source(
                self.runner,
                GitAccess("SOURCE", str(empty)),
                self.tmp / "m.git",
                mononoke_repo.DEFAULT_REFSPECS,
            )


class CaseConflictTest(TempDirTest):
    def commit(self, repo: Path, message: str) -> str:
        self.git(repo, "add", "-A")
        self.git(repo, "commit", "-q", "-m", message)
        return self.git(repo, "rev-parse", "HEAD")

    def test_added_paths(self) -> None:
        repo = self.make_repo("source")
        (repo / "dir").mkdir()
        (repo / "dir" / "a b").write_text("a\n")
        (repo / "dir" / "c").write_text("c\n")
        added = self.commit(repo, "two files")
        (repo / "dir" / "c").write_text("changed\n")
        changed = self.commit(repo, "no new path")
        paths = dict(mononoke_repo.added_paths(self.runner, repo))
        self.assertEqual(paths[added], ["dir/a b", "dir/c"])
        self.assertNotIn(changed, paths)
        self.assertEqual(sorted(sum(paths.values(), [])).count("file0"), 1)

    def test_history_without_case_conflicts(self) -> None:
        repo = self.make_repo("source")
        # A rename that changes case only, and one name in two directories.
        self.git(repo, "mv", "file0", "FILE0")
        self.commit(repo, "rename")
        (repo / "dir").mkdir()
        (repo / "dir" / "file1").write_text("other\n")
        (repo / "Dir2").mkdir()
        (repo / "Dir2" / "FILE1").write_text("other\n")
        self.commit(repo, "same name elsewhere")
        self.assertIsNone(mononoke_repo.find_case_conflict(self.runner, repo))

    def test_a_case_conflict_in_history_is_found(self) -> None:
        repo = self.make_repo("source")
        (repo / "docs").mkdir()
        (repo / "docs" / "guide").write_text("one\n")
        self.commit(repo, "docs")
        (repo / "Docs").mkdir()
        (repo / "Docs" / "other").write_text("two\n")
        conflicting = self.commit(repo, "a directory that differs by case")
        self.git(repo, "rm", "-q", "-r", "Docs")
        self.commit(repo, "the conflict is gone from the latest commit")
        found = mononoke_repo.find_case_conflict(self.runner, repo)
        self.assertEqual(found[0], conflicting)
        self.assertEqual(sorted(found[1:]), ["Docs", "docs"])

    def test_a_case_conflict_made_by_a_merge_is_found(self) -> None:
        repo = self.make_repo("source")
        self.git(repo, "checkout", "-q", "-b", "left")
        (repo / "Notes").write_text("left\n")
        self.commit(repo, "left")
        self.git(repo, "checkout", "-q", "-b", "right", "trunk")
        (repo / "notes").write_text("right\n")
        self.commit(repo, "right")
        self.git(repo, "merge", "-q", "--no-edit", "left")
        merge = self.git(repo, "rev-parse", "HEAD")
        found = mononoke_repo.find_case_conflict(self.runner, repo)
        self.assertEqual(found[0], merge)
        self.assertEqual(sorted(found[1:]), ["Notes", "notes"])


class CompareTest(TempDirTest):
    def clone(self, source: Path, name: str) -> Path:
        clone = self.tmp / name
        subprocess.run(
            ["git", "clone", "-q", "--mirror", str(source), str(clone)], check=True
        )
        return clone

    def test_identical_repositories_compare_equal(self) -> None:
        source = self.make_repo("source")
        clone = self.clone(source, "clone.git")
        summary = mononoke_repo.compare_git(self.runner, source, clone)
        self.assertEqual(summary, "4 refs and 10 objects identical")

    def test_a_differing_ref_is_reported(self) -> None:
        source = self.make_repo("source")
        clone = self.clone(source, "clone.git")
        self.git(clone, "update-ref", "refs/heads/side", "refs/heads/trunk")
        self.git(clone, "update-ref", "-d", "refs/tags/light")
        with self.assertRaises(Failure) as raised:
            mononoke_repo.compare_git(self.runner, source, clone)
        self.assertIn("ref refs/heads/side: source ", str(raised.exception))
        self.assertIn("ref refs/tags/light: source ", str(raised.exception))
        self.assertIn(", other absent", str(raised.exception))

    def test_a_missing_and_an_extra_object_are_reported(self) -> None:
        source = self.make_repo("source")
        clone = self.clone(source, "clone.git")
        (source / "new").write_text("new\n")
        self.git(source, "add", "new")
        self.git(source, "commit", "-q", "-m", "new")
        with self.assertRaises(Failure) as raised:
            mononoke_repo.compare_git(self.runner, source, clone)
        self.assertIn("missing from other", str(raised.exception))
        with self.assertRaises(Failure) as raised:
            mononoke_repo.compare_git(self.runner, clone, source)
        self.assertIn("only in other", str(raised.exception))

    def push_branch(self, bare: Path, name: str) -> str:
        """Give a bare repository a branch with a commit of its own."""
        user = self.tmp / f"user-{name}"
        subprocess.run(["git", "clone", "-q", str(bare), str(user)], check=True)
        self.git(user, "checkout", "-q", "-b", name)
        (user / name).write_text("only here\n")
        self.git(user, "add", name)
        self.git(user, "commit", "-q", "-m", name)
        self.git(user, "push", "-q", "origin", name)
        return self.git(user, "rev-parse", "HEAD")

    def test_kept_refs_are_expected_where_they_were(self) -> None:
        source = self.make_repo("source")
        clone = self.clone(source, "clone.git")
        commit = self.push_branch(clone, "only-here")
        with self.assertRaises(Failure) as raised:
            mononoke_repo.compare_git(self.runner, source, clone)
        self.assertIn("ref refs/heads/only-here: source absent", str(raised.exception))
        self.assertIn("only in other", str(raised.exception))
        kept = {"refs/heads/only-here": commit}
        self.assertEqual(
            mononoke_repo.compare_git(self.runner, source, clone, kept=kept),
            "4 refs and 10 objects identical; "
            "1 kept refs unchanged, which alone reach 3 objects",
        )

    def test_a_kept_annotated_tag_is_compared_by_its_commit(self) -> None:
        source = self.make_repo("source")
        clone = self.clone(source, "clone.git")
        self.git(clone, "tag", "-a", "-m", "kept", "kept-tag", "refs/heads/side")
        kept = {"refs/tags/kept-tag": self.git(source, "rev-parse", "refs/heads/side")}
        self.assertEqual(
            mononoke_repo.compare_git(self.runner, source, clone, kept=kept),
            "4 refs and 10 objects identical; "
            "1 kept refs unchanged, which alone reach 1 objects",
        )

    def test_a_kept_ref_that_moved_or_is_gone_is_reported(self) -> None:
        source = self.make_repo("source")
        clone = self.clone(source, "clone.git")
        commit = self.push_branch(clone, "only-here")
        elsewhere = self.git(source, "rev-parse", "refs/heads/trunk")
        with self.assertRaises(Failure) as raised:
            mononoke_repo.compare_git(
                self.runner, source, clone, kept={"refs/heads/only-here": elsewhere}
            )
        self.assertIn(
            f"kept ref refs/heads/only-here: was on {elsewhere}, other {commit}",
            str(raised.exception),
        )
        self.git(clone, "update-ref", "-d", "refs/heads/only-here")
        with self.assertRaises(Failure) as raised:
            mononoke_repo.compare_git(
                self.runner, source, clone, kept={"refs/heads/only-here": commit}
            )
        self.assertIn(
            f"kept ref refs/heads/only-here: was on {commit}, other absent",
            str(raised.exception),
        )

    def test_everything_besides_the_kept_refs_still_has_to_match(self) -> None:
        source = self.make_repo("source")
        clone = self.clone(source, "clone.git")
        kept = {"refs/heads/only-here": self.push_branch(clone, "only-here")}
        # A ref that is neither the source's nor kept.
        stray = self.push_branch(clone, "stray")
        with self.assertRaises(Failure) as raised:
            mononoke_repo.compare_git(self.runner, source, clone, kept=kept)
        self.assertIn(
            f"ref refs/heads/stray: source absent, other {stray}", str(raised.exception)
        )
        self.git(clone, "update-ref", "-d", "refs/heads/stray")
        mononoke_repo.compare_git(self.runner, source, clone, kept=kept)
        # A ref of the source that reaches what only the kept ref may reach.
        self.git(clone, "update-ref", "refs/heads/side", "refs/heads/only-here")
        with self.assertRaises(Failure) as raised:
            mononoke_repo.compare_git(self.runner, source, clone, kept=kept)
        self.assertIn("ref refs/heads/side: source ", str(raised.exception))
        self.assertIn("only in other", str(raised.exception))
        # A ref of the source that is gone, with what only it reached.
        self.git(clone, "update-ref", "refs/heads/side", "refs/heads/trunk~2")
        self.git(clone, "update-ref", "-d", "refs/tags/v1")
        with self.assertRaises(Failure) as raised:
            mononoke_repo.compare_git(self.runner, source, clone, kept=kept)
        self.assertIn("ref refs/tags/v1: source ", str(raised.exception))
        self.assertIn("missing from other", str(raised.exception))

    def test_head_is_compared_on_request(self) -> None:
        source = self.make_repo("source")
        clone = self.clone(source, "clone.git")
        self.git(clone, "symbolic-ref", "HEAD", "refs/heads/side")
        mononoke_repo.compare_git(self.runner, source, clone, compare_head=False)
        with self.assertRaises(Failure) as raised:
            mononoke_repo.compare_git(self.runner, source, clone)
        self.assertIn(
            "HEAD: source 'refs/heads/trunk', other 'refs/heads/side'",
            str(raised.exception),
        )


class LfsObjectServerTest(TempDirTest):
    def test_objects_are_served_by_their_sha256(self) -> None:
        content = b"large file\n"
        oid = hashlib.sha256(content).hexdigest()
        path = self.tmp / "objects" / oid[0:2] / oid[2:4] / oid
        path.parent.mkdir(parents=True)
        path.write_bytes(content)
        (self.tmp / "secret").write_text("secret")
        with mononoke_repo.LfsObjectServer(self.tmp / "objects") as server:
            self.assertTrue(server.url.startswith("http://127.0.0.1:"))
            self.assertEqual(
                urllib.request.urlopen(f"{server.url}/{oid}").read(), content
            )
            for missing in ("0" * 64, "../secret", f"{oid}/../../../../secret", "x"):
                with self.assertRaises(urllib.error.HTTPError) as raised:
                    urllib.request.urlopen(f"{server.url}/{missing}")
                self.assertEqual(raised.exception.code, 404)


SECRETS = (
    "SECRETPW123",
    "CLONESECRET456",
    "HDRSECRET789",
    "SRCHDRSECRET",
    "FILESECRET0",
)


def run_main(*argv: str):
    """Run the command in this process. Returns its exit code and what it
    printed."""
    out, err = io.StringIO(), io.StringIO()
    with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
        code = mononoke_repo.main(list(argv))
    return code, out.getvalue() + err.getvalue()


class SecretsTest(TempDirTest):
    def everything_written(self, work: Path) -> str:
        text = []
        for path in sorted(work.rglob("*")):
            mode = path.lstat().st_mode
            self.assertEqual(stat.S_IMODE(mode) & 0o077, 0, f"{path} is not private")
            if path.is_file():
                text.append(path.read_text(errors="replace"))
        return "\n".join(text)

    def test_no_output_holds_a_planted_secret(self) -> None:
        work = self.tmp / "import"
        code, printed = run_main(
            *("import-git", "--repo", "r", "--work-dir", str(work)),
            *("--source", "http://ci-user:SECRETPW123@127.0.0.1:9/x.git"),
            *("--source-git-config", "http.extraHeader=X-Token: SRCHDRSECRET"),
            *("--clone-url", "https://deploy:CLONESECRET456@127.0.0.1:9/r.git"),
            *("--git-config", "http.extraHeader=Authorization: Bearer HDRSECRET789"),
        )
        self.assertEqual(code, 1)
        self.assertIn("FAILED fetch", printed)
        self.assertEqual(stat.S_IMODE(work.stat().st_mode), 0o700)
        written = self.everything_written(work)
        self.assertIn("127.0.0.1:9/x.git", written)
        for secret in SECRETS + ("ci-user", "deploy:"):
            self.assertNotIn(secret, printed)
            self.assertNotIn(secret, written)
        report = json.loads((work / "report.json").read_text())
        self.assertIn("http://***@127.0.0.1:9/x.git", report["argv"])
        self.assertIn("http.extraHeader=***", report["argv"])

    def test_a_password_file_keeps_the_secret_off_the_command_line(self) -> None:
        work = self.tmp / "import"
        (self.tmp / "password").write_text("FILESECRET0\n")
        code, printed = run_main(
            *("import-git", "--repo", "r", "--work-dir", str(work)),
            *("--source", "http://127.0.0.1:9/x.git", "--source-user", "ci-user"),
            *("--source-password-file", str(self.tmp / "password")),
        )
        self.assertEqual(code, 1)
        self.assertNotIn("FILESECRET0", printed + self.everything_written(work))
        self.assertNotIn("can be seen in the process list", printed)

    def test_git_gets_the_password_for_the_source_host_only(self) -> None:
        access = GitAccess("SOURCE", "http://ci-user:SECRETPW123@127.0.0.1:9/x.git")
        self.assertEqual(access.url, "http://127.0.0.1:9/x.git")
        self.assertTrue(access.in_url)
        self.assertEqual(access.secrets(), ["SECRETPW123"])

        def fill(host: str) -> subprocess.CompletedProcess:
            return subprocess.run(
                ["git", "credential", "fill"],
                input=f"protocol=http\nhost={host}\n\n",
                env=access.env(),
                capture_output=True,
                text=True,
            )

        filled = fill("127.0.0.1:9").stdout
        self.assertIn("username=ci-user\n", filled)
        self.assertIn("password=SECRETPW123\n", filled)
        for other in ("127.0.0.1:10", "elsewhere.example"):
            self.assertNotIn("SECRETPW123", fill(other).stdout)

    def test_urls_that_hold_no_password_are_left_alone(self) -> None:
        for url in (
            "/srv/git/x.git",
            "git@host.example:group/x.git",
            "https://h.example/x",
        ):
            access = GitAccess("SOURCE", url)
            self.assertEqual(
                (access.url, access.in_url, access.secrets()), (url, False, [])
            )

    def test_command_lines_are_redacted(self) -> None:
        self.assertEqual(
            mononoke_repo.redact_argv(
                [
                    *("--source", "https://u:p@h.example/x.git"),
                    *("--git-config", "http.extraHeader=Authorization: Bearer T"),
                    "--source-git-config=http.proxyAuth=secret",
                    "--lfs-url=https://u:p@lfs.example/objects",
                    *("--repo", "user@host:path"),
                ]
            ),
            [
                *("--source", "https://***@h.example/x.git"),
                *("--git-config", "http.extraHeader=***"),
                "--source-git-config=http.proxyAuth=***",
                "--lfs-url=https://***@lfs.example/objects",
                *("--repo", "user@host:path"),
            ],
        )

    def test_what_commands_print_is_logged_without_secrets(self) -> None:
        self.runner.secrets.add("PLANTED-SECRET")
        script = (
            "echo out PLANTED-SECRET; echo err https://u:pw@h.example/x >&2; exit 3"
        )
        with self.assertRaises(Failure) as raised:
            self.runner.run(["sh", "-c", script])
        log = (self.runner.log_dir / "test.log").read_text()
        self.assertIn("out ***\n", log)
        self.assertIn("err https://***@h.example/x\n", log)
        for text in (log, str(raised.exception)):
            self.assertNotIn("PLANTED-SECRET", text)
            self.assertNotIn("u:pw", text)


class PasswordTest(TempDirTest):
    """Fetching from a server that asks for a password."""

    def serve(self, directory: Path, user: str, password: str):
        import base64
        import functools
        import http.server
        import threading

        wanted = "Basic " + base64.b64encode(f"{user}:{password}".encode()).decode()
        seen = []

        class Handler(http.server.SimpleHTTPRequestHandler):
            def do_GET(self) -> None:
                seen.append(self.headers.get("Authorization"))
                if self.headers.get("Authorization") != wanted:
                    self.send_response(401)
                    self.send_header("WWW-Authenticate", 'Basic realm="test"')
                    self.send_header("Content-Length", "0")
                    self.end_headers()
                    return
                super().do_GET()

            def log_message(self, *args: object) -> None:
                pass

        handler = functools.partial(Handler, directory=str(directory))
        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        return f"127.0.0.1:{server.server_address[1]}", seen

    def test_the_password_reaches_the_server_and_nothing_else(self) -> None:
        source = self.make_repo("source")
        served = self.tmp / "served"
        subprocess.run(
            ["git", "clone", "-q", "--bare", str(source), str(served / "repo.git")],
            check=True,
        )
        self.git(served / "repo.git", "update-server-info")
        host, seen = self.serve(served, "ci-user", "SECRETPW123")
        self.runner.secrets.add("SECRETPW123")
        cases = {
            "file": GitAccess(
                "SOURCE", f"http://{host}/repo.git", "ci-user", "SECRETPW123"
            ),
            "url": GitAccess("SOURCE", f"http://ci-user:SECRETPW123@{host}/repo.git"),
        }
        for name, access in cases.items():
            mirror = self.tmp / f"mirror-{name}.git"
            _, head = mononoke_repo.fetch_source(
                self.runner, access, mirror, mononoke_repo.DEFAULT_REFSPECS
            )
            self.assertEqual(head, "refs/heads/trunk")
            self.assertEqual(len(mononoke_repo.list_refs(self.runner, mirror)), 4)
            self.assertEqual(
                self.git(mirror, "config", "remote.origin.url"),
                f"http://{host}/repo.git",
            )
        self.assertIn(None, seen, "git asks for the password only when the server does")
        wrong = GitAccess(
            "SOURCE", f"http://{host}/repo.git", "ci-user", "not-the-password"
        )
        self.runner.secrets.add("not-the-password")
        with self.assertRaises(Failure):
            mononoke_repo.fetch_source(
                self.runner, wrong, self.tmp / "m.git", mononoke_repo.DEFAULT_REFSPECS
            )
        for path in self.tmp.rglob("*"):
            if path.is_file() and served not in path.parents:
                text = path.read_text(errors="replace")
                self.assertNotIn("SECRETPW123", text, path)
                self.assertNotIn("not-the-password", text, path)


class RunnerInputTest(TempDirTest):
    def test_stdin_and_merged_output(self) -> None:
        code, out = self.runner.run(
            ["sh", "-c", "cat; echo err >&2"],
            capture=True,
            merge_stderr=True,
            stdin=b"from stdin\n",
        )
        self.assertEqual((code, out), (0, "from stdin\nerr\n"))
        self.assertIn(
            "from stdin\nerr\n", (self.runner.log_dir / "test.log").read_text()
        )


class InterruptTest(TempDirTest):
    def test_an_interrupted_run_stops_its_tools_and_holds_the_work_directory(
        self,
    ) -> None:
        work, pid_file = self.tmp / "import", self.tmp / "pid"
        fake_git = self.tmp / "fake-git"
        fake_git.write_text(f'#!/bin/sh\necho $$ > "{pid_file}"\nexec sleep 300\n')
        fake_git.chmod(0o755)
        tool = str(Path(mononoke_repo.__file__).resolve())
        argv = [sys.executable, "-B", tool, "import-git", "--repo", "r"]
        argv += ["--source", str(self.tmp), "--work-dir", str(work)]
        first = subprocess.Popen(
            argv,
            env={**os.environ, "GIT": str(fake_git)},
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
        )
        self.addCleanup(first.kill)
        deadline = time.monotonic() + 30
        while not (pid_file.exists() and pid_file.read_text().strip()):
            self.assertLess(time.monotonic(), deadline, "the tool never ran git")
            time.sleep(0.05)
        tool_pid = int(pid_file.read_text())

        # A second run cannot use the work directory meanwhile.
        code, printed = run_main(
            "import-git",
            "--repo",
            "r",
            "--source",
            str(self.tmp),
            "--work-dir",
            str(work),
        )
        self.assertEqual(code, 1)
        self.assertIn("is in use by another run", printed)
        self.assertFalse((work / "report.json").exists())

        first.send_signal(signal.SIGTERM)
        output, _ = first.communicate(timeout=60)
        self.assertEqual(first.returncode, 128 + signal.SIGTERM)
        self.assertIn("FAILED fetch: interrupted by SIGTERM; the tools it ran", output)
        with self.assertRaises(ProcessLookupError):
            os.kill(tool_pid, 0)
        report = json.loads((work / "report.json").read_text())
        self.assertIn("interrupted by SIGTERM", report["error"])


class CheckTest(TempDirTest):
    def test_branch_names(self) -> None:
        for name in ("main", "release/1.2", "a-b_c"):
            mononoke_repo.check_branch_name(name)
        for name in (
            "",
            "has space",
            "../../etc",
            "a\nb",
            "-x",
            "a..b",
            "x.lock",
            "caf\u00e9",
        ):
            with self.assertRaises(Failure, msg=name):
                mononoke_repo.check_branch_name(name)

    def test_ref_names_mononoke_cannot_store(self) -> None:
        mononoke_repo.check_ref_names(["refs/heads/main", "refs/tags/v1.0"])
        for bad in ("refs/heads/\u00fcn\u00ef", "refs/heads/" + "x" * 600):
            with self.assertRaises(Failure) as raised:
                mononoke_repo.check_ref_names(["refs/heads/main", bad])
            self.assertIn("Leave them out with --refspec", str(raised.exception))

    def test_objects_that_cannot_be_imported_are_found_first(self) -> None:
        repo = self.make_repo("source")
        self.assertEqual(mononoke_repo.check_source_objects(self.runner, repo), [])
        blob = self.git(repo, "rev-parse", "HEAD:file0")
        tree = subprocess.run(
            ["git", "-C", str(repo), "mktree"],
            input=f"100644 blob {blob}\t.git\n100644 blob {blob}\ta\n",
            capture_output=True,
            text=True,
            check=True,
        ).stdout.strip()
        commit = self.git(repo, "commit-tree", "-m", "dotgit", tree)
        self.git(repo, "update-ref", "refs/heads/dotgit", commit)
        with self.assertRaises(Failure) as raised:
            mononoke_repo.check_source_objects(self.runner, repo)
        self.assertIn("a tree entry named `.git`", str(raised.exception))
        # Once no ref reaches it, it is not part of what is imported.
        self.git(repo, "update-ref", "-d", "refs/heads/dotgit")
        self.assertEqual(mononoke_repo.check_source_objects(self.runner, repo), [])

    def test_expected_refs_are_read_as_git_prints_them(self) -> None:
        text = "1111\tHEAD\n2222\trefs/heads/main\n3333 refs/tags/v1\n4444\trefs/tags/v1^{}\n# x\n"
        self.assertEqual(
            mononoke_repo.parse_expected_refs(text),
            {"refs/heads/main": "2222", "refs/tags/v1": "3333"},
        )


class LockTest(TempDirTest):
    """What happens to a repo this run locked when a later stage fails."""

    LISTING = f"bonsai={B1} git={G1} heads/main\n"

    def fake_admin(
        self, bookmarks: str, head: str = "main", fail: bool = False
    ) -> None:
        """An `admin` that answers from what it is given here, and records
        how it is called."""
        (self.tmp / "bookmarks").write_text(bookmarks)
        script = self.tmp / "admin"
        script.write_text(
            "#!/bin/sh\n"
            f'echo "$@" >> "{self.tmp}/calls"\n'
            'case "$*" in\n'
            f'  *" bookmarks "*) cat "{self.tmp}/bookmarks"; exit {int(fail)};;\n'
            f'  *" git-symref "*) echo "The symbolic ref HEAD points to branch {head}";;\n'
            "esac\n"
        )
        script.chmod(0o755)
        patch = unittest.mock.patch.dict(os.environ, {"MONONOKE_ADMIN": str(script)})
        patch.start()
        self.addCleanup(patch.stop)

    def calls(self) -> str:
        calls = self.tmp / "calls"
        return calls.read_text() if calls.exists() else ""

    def settle(self) -> str:
        before = mononoke_repo.parse_repo_refs(self.LISTING)
        return mononoke_repo.settle_lock(self.runner, "r", before, "main")

    def test_a_repo_whose_refs_are_as_before_is_opened_again(self) -> None:
        self.fake_admin(self.LISTING)
        self.assertIn("so it was opened again", self.settle())
        self.assertIn("git-source-of-truth -R r set mononoke\n", self.calls())

    def test_a_repo_whose_refs_the_run_changed_stays_locked(self) -> None:
        self.fake_admin(self.LISTING + f"bonsai={B2} git={G2} tags/v2\n")
        note = self.settle()
        self.assertIn(
            "This run changed 1 refs of r before it failed:\n"
            f"    refs/tags/v2: absent -> {G2[:12]}\n",
            note,
        )
        self.assertIn("stays locked", note)
        self.assertIn("with `admin git-source-of-truth -R r set mononoke`", note)
        self.assertNotIn("set mononoke", self.calls())

    def test_a_changed_head_counts_as_a_changed_ref(self) -> None:
        self.fake_admin(self.LISTING, head="trunk")
        note = self.settle()
        self.assertIn("    HEAD: main -> trunk\n", note)
        self.assertIn("stays locked", note)
        self.assertNotIn("set mononoke", self.calls())

    def test_a_repo_whose_refs_cannot_be_read_stays_locked(self) -> None:
        self.fake_admin(self.LISTING, fail=True)
        note = self.settle()
        self.assertIn("is locked now", note)
        self.assertIn("could not be read", note)
        self.assertIn("with `admin git-source-of-truth -R r set mononoke`", note)
        self.assertNotIn("set mononoke", self.calls())

    def test_kept_refs_have_to_be_where_they_were(self) -> None:
        kept = mononoke_repo.kept_ref_commits
        name = "refs/heads/only-here"
        self.assertEqual(kept(self.runner, "r", {}), {})
        self.assertEqual(self.calls(), "", "nothing to keep, nothing to ask")

        self.fake_admin(self.LISTING + f"bonsai={B2} git={G2} heads/only-here\n")
        self.assertEqual(kept(self.runner, "r", {name: RepoRef(B2, G2)}), {name: G2})
        # Its commit got its Git id when the repo's data was derived.
        self.assertEqual(kept(self.runner, "r", {name: RepoRef(B2, "")}), {name: G2})
        with self.assertRaises(Failure) as raised:
            kept(self.runner, "r", {name: RepoRef(B1, G1)})
        self.assertIn(f"    {name}: {G1[:12]} -> {G2[:12]}", str(raised.exception))

        self.fake_admin(self.LISTING)
        with self.assertRaises(Failure) as raised:
            kept(self.runner, "r", {name: RepoRef(B2, G2)})
        self.assertIn(f"    {name}: {G2[:12]} -> absent", str(raised.exception))

        self.fake_admin(self.LISTING + f"{B2} heads/only-here\n")
        with self.assertRaises(Failure) as raised:
            kept(self.runner, "r", {name: RepoRef(B2, "")})
        self.assertIn(f"    {name}: its commit has no Git id", str(raised.exception))


class RefPlanTest(TempDirTest):
    def test_refs_an_import_would_rewind_or_delete_are_told_apart(self) -> None:
        source = self.make_repo("source")
        mirror = self.tmp / "mirror.git"
        mononoke_repo.fetch_source(
            self.runner,
            GitAccess("SOURCE", str(source)),
            mirror,
            mononoke_repo.DEFAULT_REFSPECS,
        )
        tip = self.git(source, "rev-parse", "refs/heads/trunk")
        parent = self.git(source, "rev-parse", "refs/heads/trunk~1")
        first = self.git(source, "rev-parse", "refs/heads/side")
        repo_refs = {
            # Behind the source; ahead of it; on a commit the source lacks.
            "refs/heads/trunk": parent,
            "refs/heads/side": tip,
            "refs/tags/light": "1" * 40,
            # An annotated tag is compared by its commit.
            "refs/tags/v1": tip,
            "refs/heads/team-work": first,
            "refs/main": "",
        }
        plan = mononoke_repo.plan_refs(self.runner, mirror, repo_refs)
        self.assertEqual(plan.forward, [("refs/heads/trunk", parent, tip)])
        self.assertEqual(
            plan.rewound,
            [("refs/heads/side", tip, first), ("refs/tags/light", "1" * 40, parent)],
        )
        self.assertEqual(
            plan.missing, [("refs/heads/team-work", first, ""), ("refs/main", "", "")]
        )
        self.assertEqual((plan.created, plan.unchanged), ([], 1))
        empty = mononoke_repo.plan_refs(self.runner, mirror, {})
        self.assertEqual(len(empty.created), 4)
        self.assertEqual((empty.forward, empty.rewound, empty.missing), ([], [], []))


class ResumeTest(TempDirTest):
    def fetch(
        self, source: Path, mirror: Path, refspecs=mononoke_repo.DEFAULT_REFSPECS
    ):
        access = GitAccess("SOURCE", str(source))
        return mononoke_repo.fetch_source(self.runner, access, mirror, refspecs)

    def test_a_run_killed_right_after_creating_the_mirror_resumes(self) -> None:
        source, mirror = self.make_repo("source"), self.tmp / "mirror.git"
        subprocess.run(["git", "init", "-q", "--bare", str(mirror)], check=True)
        _, head = self.fetch(source, mirror)
        self.assertEqual(head, "refs/heads/trunk")

    def test_narrower_refspecs_drop_what_wider_ones_fetched(self) -> None:
        source, mirror = self.make_repo("source"), self.tmp / "mirror.git"
        self.fetch(source, mirror)
        self.assertEqual(len(mononoke_repo.list_refs(self.runner, mirror)), 4)
        self.fetch(source, mirror, ["+refs/heads/trunk:refs/heads/trunk"])
        self.assertEqual(
            list(mononoke_repo.list_refs(self.runner, mirror)), ["refs/heads/trunk"]
        )

    def test_refspecs(self) -> None:
        matches = mononoke_repo.refspec_matches
        self.assertTrue(matches("+refs/heads/*:refs/heads/*", "refs/heads/a/b"))
        self.assertTrue(matches("refs/heads/main:refs/heads/trunk", "refs/heads/trunk"))
        self.assertFalse(matches("+refs/heads/*:refs/heads/*", "refs/tags/v1"))
        self.assertFalse(matches("^refs/heads/x", "refs/heads/x"))
        self.assertFalse(matches("refs/heads/main", "refs/heads/main"))


@unittest.skipUnless(
    subprocess.run(["git", "lfs", "version"], capture_output=True).returncode == 0,
    "needs git-lfs",
)
class LfsEndpointTest(TempDirTest):
    def test_the_source_cannot_send_the_importer_to_another_host(self) -> None:
        listener = socket.socket()
        self.addCleanup(listener.close)
        listener.bind(("127.0.0.1", 0))
        listener.listen()
        listener.settimeout(0.5)
        elsewhere = f"http://127.0.0.1:{listener.getsockname()[1]}/evil-lfs"
        source = self.make_repo("source")
        (source / ".lfsconfig").write_text(f"[lfs]\n\turl = {elsewhere}\n")
        self.git(source, "add", ".lfsconfig")
        self.git(source, "commit", "-q", "-m", "point LFS elsewhere")
        mirror = self.tmp / "mirror.git"
        access = GitAccess("SOURCE", str(source))
        mononoke_repo.fetch_source(
            self.runner, access, mirror, mononoke_repo.DEFAULT_REFSPECS
        )
        with self.assertRaises(Failure) as raised:
            mononoke_repo.lfs_endpoint(self.runner, mirror, access, None)
        self.assertIn(f"sends LFS requests to {elsewhere}", str(raised.exception))
        self.assertEqual(
            mononoke_repo.lfs_endpoint(self.runner, mirror, access, elsewhere),
            elsewhere,
        )
        self.assertIn("--lfs-endpoint", str(raised.exception))
        with self.assertRaises(socket.timeout):
            listener.accept()

    def test_same_host(self) -> None:
        same = mononoke_repo.same_host
        self.assertTrue(
            same("https://h.example/g/p.git/info/lfs", "https://h.example/g/p.git")
        )
        self.assertFalse(same("https://evil.example/lfs", "https://h.example/g/p.git"))
        self.assertFalse(same("http://h.example/lfs", "https://h.example/g/p.git"))
        self.assertFalse(
            same("https://h.example:8443/lfs", "https://h.example/g/p.git")
        )
        self.assertTrue(
            same("https://h.example/g/p.git/info/lfs", "git@h.example:g/p.git")
        )
        self.assertFalse(
            same("https://evil.example/lfs", "ssh://git@h.example/g/p.git")
        )
        self.assertTrue(same(self.tmp.resolve().as_uri(), str(self.tmp)))
        self.assertFalse(same("http://127.0.0.1:1/x", str(self.tmp)))


class LfsTokenTest(TempDirTest):
    def test_objects_are_served_only_with_the_token(self) -> None:
        content = b"large file\n"
        oid = hashlib.sha256(content).hexdigest()
        path = self.tmp / "objects" / oid[0:2] / oid[2:4] / oid
        path.parent.mkdir(parents=True)
        path.write_bytes(content)
        with mononoke_repo.LfsObjectServer(self.tmp / "objects") as server:
            base = server.url.rsplit("/", 1)[0]
            self.assertEqual(
                urllib.request.urlopen(f"{server.url}/{oid}").read(), content
            )
            for url in (f"{base}/{oid}", f"{base}/wrong-token/{oid}"):
                with self.assertRaises(urllib.error.HTTPError) as raised:
                    urllib.request.urlopen(url)
                self.assertEqual(raised.exception.code, 404)


if __name__ == "__main__":
    unittest.main()
