#!/usr/bin/env python3
# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""Tests of mononoke_repo.py that need git but no Mononoke.

python3 -m unittest test_mononoke_repo
"""

import hashlib
import json
import os
import subprocess
import sys
import tempfile
import unittest
import unittest.mock
import urllib.error
import urllib.request
from pathlib import Path

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import mononoke_repo  # noqa: E402
from mononoke_repo import Failure, Runner  # noqa: E402

GIT_ENV = {
    "GIT_AUTHOR_NAME": "test",
    "GIT_AUTHOR_EMAIL": "test@example.com",
    "GIT_COMMITTER_NAME": "test",
    "GIT_COMMITTER_EMAIL": "test@example.com",
    "GIT_CONFIG_GLOBAL": "/dev/null",
    "GIT_CONFIG_SYSTEM": "/dev/null",
}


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
            self.runner, str(source), mirror, mononoke_repo.DEFAULT_REFSPECS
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
            self.runner, str(source), mirror, mononoke_repo.DEFAULT_REFSPECS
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
            self.runner, str(source), mirror, ["+refs/heads/trunk:refs/heads/trunk"]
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
                self.runner, str(other), mirror, mononoke_repo.DEFAULT_REFSPECS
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
                str(empty),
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


if __name__ == "__main__":
    unittest.main()
