# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""Tests for render_config.py: `python3 -m unittest` in this directory."""

import copy
import json
import tempfile
import unittest
from pathlib import Path

import render_config
import thrift_schema
from thrift_schema import Type

# A development bundle, so that it may keep its data in local files.
SPEC = {
    "deployment": "test",
    "development": True,
    "repos": [
        {"name": "app", "id": 1, "scheme": "git"},
        {"name": "tools/build", "id": 2, "scheme": "sapling"},
    ],
    "storage": {
        "blobstore": {"blob_files": {"path": "/data/blobs"}},
        "mutable_blobstore": {"blob_files": {"path": "/data/mutable"}},
        "metadata": {"local": {"local_db_path": "/data/sqlite"}},
    },
}


# What a deployment's storage looks like.
CLOUD_STORAGE = {
    "object_store": {"url": "s3://bucket/prefix/", "region": "us-east-1"},
    "metadata": {
        "mysql": {
            "host": "db",
            "database": "mononoke",
            "user_file": "/secrets/username",
            "password_file": "/secrets/password",
        }
    },
}


def spec(**changes):
    out = copy.deepcopy(SPEC)
    out.update(changes)
    return out


def problems(input_spec):
    try:
        render_config.render(input_spec)
    except render_config.ConfigError as e:
        return e.problems
    return []


class Schema(unittest.TestCase):
    IDL = """
    include "thrift/annotation/rust.thrift"
    namespace py x.y
    enum Colour { RED = 1, BLUE = 2 }
    typedef map<string, Inner> inner_map
    @rust.Exhaustive
    struct Inner {
      1: string name;
      // 2: deleted
      3: optional i16 port;
    } (rust.exhaustive)
    union Choice { 1: Inner one; 2: list<i64> many; }
    struct Outer {
      1: Inner inner;
      2: optional Choice choice;
      3: map<Colour, bool> by_colour;
      4: inner_map named;
      @rust.Box
      5: Choice required_choice;
      6: bool flag = true;
    }
    """

    def setUp(self):
        self.schema = thrift_schema.Parser(self.IDL).parse()

    def test_parse(self):
        self.assertEqual(self.schema.enums["Colour"], {"RED": 1, "BLUE": 2})
        outer = self.schema.structs["Outer"]
        self.assertEqual(
            list(outer.fields), ["inner", "choice", "by_colour", "named", "required_choice", "flag"]
        )
        self.assertTrue(outer.fields["choice"].optional)
        self.assertTrue(self.schema.structs["Choice"].is_union)

    def test_complete_writes_what_the_rust_types_write(self):
        self.assertEqual(
            thrift_schema.complete(self.schema, Type("Outer"), {"choice": {"one": {}}}),
            {
                "inner": {"name": ""},
                "choice": {"one": {"name": ""}},
                "by_colour": {},
                "named": {},
                "required_choice": {},
                "flag": False,
            },
        )

    def test_validate(self):
        def check(value):
            return thrift_schema.validate(self.schema, Type("Outer"), value)

        self.assertEqual(check({"inner": {"name": "a", "port": 80}, "by_colour": {"1": True}}), [])
        self.assertEqual(len(check({"inner": {"nam": "a"}})), 1)
        self.assertEqual(len(check({"inner": {"port": 70000}})), 1)
        self.assertEqual(len(check({"inner": {"port": True}})), 1)
        self.assertEqual(len(check({"choice": {"one": {}, "many": []}})), 1)
        self.assertEqual(len(check({"choice": {}})), 1)
        self.assertEqual(len(check({"by_colour": {"3": True}})), 1)
        self.assertEqual(len(check({"by_colour": {"RED": True}})), 1)
        self.assertEqual(len(check({"named": {"x": {"name": 1}}})), 1)

    def test_the_tree_schema_parses(self):
        schemas = render_config.Schemas()
        for name in ("Deployment", "RepoSpec", "RawRepoConfig", "RawStorageConfig"):
            self.assertIn(name, schemas.repos.structs)
        self.assertEqual(schemas.enum("MononokeService", "COMMAND"), 1)
        self.assertIn("ObservabilityConfig", schemas.observability.structs)


class Render(unittest.TestCase):
    def test_bundle_layout(self):
        files = render_config.render(SPEC)
        self.assertEqual(
            sorted(files),
            [
                "acls.json",
                "bundle.json",
                "config/deployments/test.json",
                "config/repos/app.json",
                "config/repos/tools/build.json",
                "configerator/just_knobs.json",
                "configerator/scm/mononoke/lfs_server/lfs_server",
                "configerator/scm/mononoke/observability/observability_config",
                "configerator/scm/mononoke/redaction/redaction_sets",
                "configerator/scm/mononoke/repos/commitsyncmaps/all",
                "configerator/scm/mononoke/repos/commitsyncmaps/current",
            ],
        )
        self.assertEqual(render_config.validate(files), [])

    def test_deployment_mirrors_monolode(self):
        files = render_config.render(SPEC)
        deployment = json.loads(files["config/deployments/test.json"])
        # COMMAND, SLAPI_SERVER, GIT_SERVER, LFS_SERVER, GITIMPORT.
        self.assertEqual(deployment["service_groups"], {"all": [1, 2, 4, 5, 24]})
        self.assertEqual(deployment["services"]["4"], {"legacy_tier": "test"})
        self.assertEqual(
            deployment["repos"][1],
            {
                "repo_name": "tools/build",
                "repo_id": 2,
                "spec_path": "tools/build",
                "is_deep_sharded": False,
                "service_groups": ["all"],
                "enabled": True,
            },
        )
        git_types = deployment["presets"]["git"]["derived_data_config"]["types"]
        hg_types = deployment["presets"]["hg"]["derived_data_config"]["types"]
        self.assertEqual(set(hg_types) - set(git_types), set(render_config.HG_DERIVED_DATA_TYPES))
        self.assertIn("r5", git_types["git_delta_manifests_v3"]["regenerations"])
        self.assertNotIn("null", files["config/deployments/test.json"])

    def test_repo_specs(self):
        files = render_config.render(SPEC)
        self.assertEqual(
            json.loads(files["config/repos/app.json"]),
            {
                "repo_id": 1,
                "repo_name": "app",
                "hipster_acl": "default",
                "enabled": True,
                "readonly": False,
                "default_commit_identity_scheme": 3,
                "tiers": [],
                "t_shirt_size": 0,
                "sharding_regions": 1,
                "preset": "git",
            },
        )
        sapling = json.loads(files["config/repos/tools/build.json"])
        self.assertEqual(sapling["default_commit_identity_scheme"], 2)
        self.assertEqual(sapling["preset"], "hg")

    def test_git_repos_take_paths_that_differ_by_case(self):
        files = render_config.render(SPEC)
        presets = json.loads(files["config/deployments/test.json"])["presets"]
        # As stock Git servers do; a Sapling repo keeps the check.
        self.assertEqual(presets["git"]["pushrebase"], {"casefolding_check": False})
        self.assertNotIn("pushrebase", presets["hg"])
        strict = render_config.render(
            spec(presets={"git": {"pushrebase": {"casefolding_check": True}}})
        )
        presets = json.loads(strict["config/deployments/test.json"])["presets"]
        self.assertTrue(presets["git"]["pushrebase"]["casefolding_check"])

    def test_default_branch(self):
        for bad in ([dict(SPEC["repos"][0], default_branch="a b")],
                    [dict(SPEC["repos"][1], default_branch="main")]):
            with self.assertRaises(render_config.ConfigError):
                render_config.render(spec(repos=bad))

    def test_lfs_server_enforces_acls(self):
        files = render_config.render(SPEC)
        config = json.loads(files["configerator/scm/mononoke/lfs_server/lfs_server"])
        self.assertTrue(config["enforce_acl_check"])
        self.assertFalse(config["enforce_authentication"])
        self.assertEqual(config["loadshedding_limits"], [])
        deployment = json.loads(files["config/deployments/test.json"])
        for preset in deployment["presets"].values():
            self.assertTrue(preset["enforce_lfs_acl_check"])
        strict = render_config.render(spec(lfs_server={"enforce_authentication": True}))
        config = json.loads(strict["configerator/scm/mononoke/lfs_server/lfs_server"])
        self.assertTrue(config["enforce_authentication"] and config["enforce_acl_check"])
        self.assertTrue(problems(spec(lfs_server={"no_such_field": 1})))
        # Neither half of the LFS ACL check can be turned off.
        for bad in (
            spec(lfs_server={"enforce_acl_check": False}),
            spec(presets={"git": {"enforce_lfs_acl_check": False}}),
            spec(repos=[dict(SPEC["repos"][0], config={"enforce_lfs_acl_check": False})]),
        ):
            found = problems(bad)
            self.assertTrue(any("acl_check" in p for p in found), found)

    def test_pinned_knobs_cannot_be_turned_off(self):
        constraints = json.loads(render_config.KNOB_REVIEW.read_text())["constraints"]
        enforcing = [name for name, rule in constraints.items() if rule.get("one_of") == [True]]
        self.assertGreater(len(enforcing), 15)
        for name in enforcing:
            found = problems(spec(knobs={name: False}))
            self.assertTrue(any(name in p for p in found), (name, found))
        # Nor in a bundle edited after it was rendered.
        files = dict(render_config.render(SPEC))
        knobs = json.loads(files["configerator/just_knobs.json"])
        knobs["bools"]["scm/mononoke:mononoke_enforce_draft_acl"] = False
        files["configerator/just_knobs.json"] = json.dumps(knobs)
        found = render_config.validate(files)
        self.assertTrue(any("mononoke_enforce_draft_acl" in p for p in found), found)
        # A knob that gates nothing can be overridden.
        render_config.render(spec(knobs={"scm/mononoke:pushrebase_max_commits_per_request": 7}))

    def test_storage_that_loses_or_exposes_data_is_refused(self):
        # What a development bundle may do, a deployment's may not.
        production = spec(development=False)
        found = problems(production)
        for words in ("blobs in local files", "metadata in local files", '"development": true'):
            self.assertTrue(any(words in p for p in found), (words, found))
        emulator = dict(CLOUD_STORAGE, object_store={"url": "gs://b", "endpoint": "http://gcs:4443", "anonymous": True})
        found = problems(spec(development=False, storage=emulator))
        self.assertTrue(any("reached with credentials" in p for p in found), found)
        self.assertTrue(any("reached over TLS" in p for p in found), found)
        render_config.render(spec(storage=emulator))
        render_config.render(spec(development=False, storage=CLOUD_STORAGE))
        # The marker travels with the bundle, so validate judges alike.
        files = dict(render_config.render(SPEC))
        self.assertEqual(render_config.validate(files), [])
        del files["bundle.json"]
        self.assertTrue(render_config.validate(files))
        # Nothing expires ephemeral blobs, in any bundle.
        for development in (True, False):
            ephemeral = dict(
                CLOUD_STORAGE,
                ephemeral_blobstore={
                    "blobstore": {"object_store": {"url": "s3://bucket/ephemeral_blobs"}},
                    "metadata": {"local": {"local_db_path": "/x"}},
                    "initial_bubble_lifespan_secs": 8640000,
                    "bubble_expiration_grace_secs": 3600,
                    "bubble_deletion_mode": 0,
                },
            )
            found = problems(spec(development=development, storage=ephemeral))
            self.assertTrue(any("do not expire ephemeral blobs" in p for p in found), found)
            self.assertFalse(any("has no field" in p for p in found), found)

    def test_acl_actions_are_the_ones_the_servers_check(self):
        def acls(actions, **more):
            return dict({"repos": {"default": {"actions": actions}}}, **more)

        everything = {
            action: ["USER:a"]
            for action in ("read", "draft", "write", "bypass_readonly", "write_no_hooks", "mirror_upload", "create")
        }
        render_config.render(spec(acls=acls(everything)))
        found = problems(spec(acls=acls({"raed": ["USER:a"], "write": []})))
        self.assertTrue(any("no action 'raed'" in p for p in found), found)
        # A service name is an action once it is declared.
        self.assertTrue(problems(spec(acls=acls({"read": [], "write": [], "ci_bot": ["USER:a"]}))))
        render_config.render(
            spec(acls=acls({"read": [], "write": [], "ci_bot": ["USER:a"]}, extra_actions=["ci_bot"]))
        )
        self.assertTrue(problems(spec(acls=acls({"read": []}, extra_actions="ci_bot"))))
        # No wildcards, and nobody who acts on behalf of another.
        found = problems(spec(acls=acls({"read": ["USER:*"], "write": []})))
        self.assertTrue(any("no wildcards" in p for p in found), found)
        tiers = {"tiers": {"t": {"actions": {"trusted_parties": ["USER:a"]}}}}
        found = problems(spec(acls=dict(acls({"read": [], "write": []}), **tiers)))
        self.assertTrue(any("on behalf of another" in p for p in found), found)
        workspaces = {"workspaces": {"w": {"actions": {"maintainers": ["USER:a"]}}}}
        render_config.render(spec(acls=dict(acls({"read": [], "write": []}), **workspaces)))
        workspaces["workspaces"]["w"]["actions"]["owner"] = ["USER:a"]
        self.assertTrue(problems(spec(acls=dict(acls({"read": [], "write": []}), **workspaces))))

    def test_settings_that_open_access_are_refused(self):
        unsafe = {
            "enable_http_control_api": spec(common={"enable_http_control_api": True}),
            "global_allowlist": spec(
                common={"global_allowlist": [{"identity_type": "USER", "identity_data": "x"}]}
            ),
            "edenapi_dumper_scuba_table": spec(common={"edenapi_dumper_scuba_table": "t"}),
            "trusted_parties_allowlist": spec(
                common={"trusted_parties_allowlist": [{"identity_type": "USER", "identity_data": "x"}]}
            ),
            "trusted_parties_hipster_tier": spec(common={"trusted_parties_hipster_tier": "proxies"}),
            "all_hooks_bypassed": spec(
                presets={"git": {"hook_manager_params": {"all_hooks_bypassed": True}}}
            ),
            "remote_mode": spec(
                presets={
                    "git": {
                        "pushrebase": {
                            "remote_mode": {"remote_land_service": {"host_port": "land:1"}}
                        }
                    }
                }
            ),
            "repos[0]": spec(
                repos=[
                    dict(
                        SPEC["repos"][0],
                        config={"pushrebase": {"remote_mode": {"remote_land_service": {"tier": "t"}}}},
                    )
                ]
            ),
            "is not granted write": spec(
                acls={
                    "repos": {
                        "default": {
                            "actions": {"read": ["USER:a"], "draft": ["USER:a"], "write": []}
                        }
                    }
                }
            ),
        }
        for expected, bad in unsafe.items():
            found = problems(bad)
            self.assertTrue(found, expected)
            self.assertTrue(
                any(expected in p or "remote_mode" in p for p in found), (expected, found)
            )
        # The safe spellings pass.
        render_config.render(
            spec(
                common={"enable_http_control_api": False, "global_allowlist": []},
                presets={"git": {"pushrebase": {"remote_mode": {"local": {}}}}},
                acls={
                    "repos": {
                        "default": {
                            "actions": {
                                "read": ["USER:a", "USER:b"],
                                "draft": ["USER:a"],
                                "write": ["USER:a"],
                            }
                        }
                    }
                },
            )
        )

    def test_default_acl_grants_nothing(self):
        acls = json.loads(render_config.render(SPEC)["acls.json"])
        self.assertEqual(acls, {"repos": {"default": {"actions": {"read": [], "write": []}}}})

    def test_overrides(self):
        files = render_config.render(
            spec(
                knobs={"scm/mononoke:pushrebase_max_commits_per_request": 7},
                common={"scuba_local_path_censored": "/var/log/censored"},
                presets={"git": {"filestore": {"concurrency": 4}}},
            )
        )
        knobs = json.loads(files["configerator/just_knobs.json"])
        self.assertEqual(knobs["ints"]["scm/mononoke:pushrebase_max_commits_per_request"], 7)
        deployment = json.loads(files["config/deployments/test.json"])
        self.assertEqual(deployment["common"]["scuba_local_path_censored"], "/var/log/censored")
        self.assertIn("redaction_config", deployment["common"])
        self.assertEqual(
            deployment["presets"]["git"]["filestore"], {"chunk_size": 786432, "concurrency": 4}
        )

    def test_pending_schema_names_are_reported(self):
        with tempfile.TemporaryDirectory() as tmp:
            pending = Path(tmp) / "pending.json"
            pending.write_text(
                json.dumps({"fields": {"RawBlobstoreObjectStore": {"storage_class": "string"}}})
            )
            schemas = render_config.Schemas(pending=pending)
        self.assertEqual(schemas.pending, ["RawBlobstoreObjectStore.storage_class"])
        storage = copy.deepcopy(CLOUD_STORAGE)
        files = render_config.render(spec(development=False, storage=storage))
        self.assertEqual(render_config.pending_in_use(files, schemas), [])
        path = "config/deployments/test.json"
        deployment = json.loads(files[path])
        store = deployment["storage"]["repodata"]["blobstore"]["object_store"]
        store["storage_class"] = "x"
        files[path] = json.dumps(deployment)
        self.assertEqual(
            render_config.pending_in_use(files, schemas),
            ["RawBlobstoreObjectStore.storage_class"],
        )

    def test_storage_shorthands(self):
        storage = copy.deepcopy(CLOUD_STORAGE)
        files = render_config.render(spec(development=False, storage=storage))
        repodata = json.loads(files["config/deployments/test.json"])["storage"]["repodata"]
        # Each blobstore gets its own sub-prefix, as monolode names them.
        self.assertEqual(
            repodata["blobstore"],
            {"object_store": {"url": "s3://bucket/prefix/blobs", "region": "us-east-1"}},
        )
        self.assertEqual(
            repodata["mutable_blobstore"]["object_store"]["url"], "s3://bucket/prefix/mutable_blobs"
        )
        metadata = repodata["metadata"]["oss_remote"]
        self.assertEqual(
            metadata["primary"],
            {
                "host": "db",
                "port": 3306,
                "database": "mononoke",
                "password_secret": "file:///secrets/password",
                "user_secret": "file:///secrets/username",
            },
        )
        self.assertEqual(metadata["primary"], metadata["commit_graph"])
        # The bookmarks tables cannot share a database with the rest.
        self.assertEqual(metadata["bookmarks"]["database"], "mononoke_bookmarks")
        # The tree's schema alone accepts it: nothing in it is pending.
        self.assertEqual(render_config.pending_in_use(files), [])
        strict = render_config.Schemas(pending=None)
        self.assertEqual(render_config.validate(files, strict), [])

        mistakes = {
            "already given": {**storage, "blobstore": {"blob_files": {"path": "/x"}}},
            "needs a url": {**storage, "object_store": {"region": "us-east-1"}},
            "has no field": {**storage, "object_store": {"url": "gs://b", "regoin": "x"}},
            "absolute": {
                **storage,
                "metadata": {"mysql": {**storage["metadata"]["mysql"], "user_file": "user"}},
            },
            "32767": {
                **storage,
                "metadata": {"mysql": {**storage["metadata"]["mysql"], "port": 33060}},
            },
        }
        for expected, bad in mistakes.items():
            found = problems(spec(storage=bad))
            self.assertTrue(any(expected in p for p in found), (expected, found))

    def test_bad_input_is_refused(self):
        cases = {
            "deployment": spec(deployment="a/b"),
            "used twice": spec(repos=[SPEC["repos"][0], {"name": "x", "id": 1, "scheme": "git"}]),
            "scheme": spec(repos=[{"name": "x", "id": 3, "scheme": "svn"}]),
            "not a repo name": spec(repos=[{"name": "../x", "id": 3, "scheme": "git"}]),
            "path prefix": spec(
                repos=[
                    {"name": "a", "id": 3, "scheme": "git"},
                    {"name": "a/b", "id": 4, "scheme": "git"},
                ]
            ),
            "no ACL": spec(repos=[{"name": "x", "id": 3, "scheme": "git", "acl": "nope"}]),
            "not in the production knob file": spec(knobs={"scm/mononoke:no_such_knob": 1}),
            "is not bool": spec(knobs={"scm/mononoke:request_log_enabled": 1}),
            "TYPE:data": spec(acls={"repos": {"default": {"actions": {"read": ["alice"]}}}}),
            "has no variant": spec(
                storage={**SPEC["storage"], "blobstore": {"no_such_store": {"url": "gs://b"}}}
            ),
            "storage.metadata.mysql": spec(
                storage={**SPEC["storage"], "metadata": {"mysql": {"host": "db"}}}
            ),
            "storage.metadata": spec(storage={"blobstore": {}, "mutable_blobstore": {}}),
            "unknown key": spec(repo=[]),
        }
        for expected, bad in cases.items():
            found = problems(bad)
            self.assertTrue(any(expected in p for p in found), (expected, found))

    def test_validate_catches_a_broken_bundle(self):
        files = render_config.render(SPEC)

        def broken(path, edit):
            changed = dict(files)
            if edit is None:
                del changed[path]
            else:
                value = json.loads(changed[path])
                edit(value)
                changed[path] = json.dumps(value)
            return render_config.validate(changed)

        self.assertTrue(broken("config/repos/app.json", None))
        self.assertTrue(broken("config/repos/app.json", lambda v: v.update(repo_id=9)))
        self.assertTrue(broken("config/repos/app.json", lambda v: v.update(preset="nope")))
        self.assertTrue(broken("config/repos/app.json", lambda v: v.update(typo=1)))
        self.assertTrue(broken("config/deployments/test.json", lambda v: v["storage"].clear()))
        self.assertTrue(broken("config/deployments/test.json", lambda v: v["services"].pop("1")))
        self.assertTrue(broken("configerator/scm/mononoke/redaction/redaction_sets", None))
        self.assertTrue(
            broken(
                "configerator/scm/mononoke/observability/observability_config",
                lambda v: v["enabled_experiments_jk"].append(
                    {"jk_name": "a/b:c", "switch_values": [], "consistent_hashing": 0}
                ),
            )
        )

    def test_command_line(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            (tmp / "in.json").write_text(json.dumps(SPEC))
            out = tmp / "bundle"
            values = tmp / "values.json"
            argv = ["render", str(tmp / "in.json"), "--out", str(out), "--helm-values", str(values)]
            self.assertEqual(render_config.main(argv), 0)
            self.assertEqual(render_config.main(["validate", str(out)]), 0)
            bundle = json.loads(values.read_text())["configBundle"]
            self.assertEqual(bundle["deployment"], "test")
            self.assertIn("config/repos/tools/build.json", bundle["files"])
            self.assertNotIn("bundle.json", bundle["files"])
            self.assertTrue(bundle["development"])
            self.assertEqual(bundle["gitDefaultBranches"], {})
            self.assertNotIn("seed", bundle)

            # A Git repo's own default branch reaches the chart, which runs
            # `admin bootstrap-repo` with it.
            repos = [dict(SPEC["repos"][0], default_branch="release/1.0"), SPEC["repos"][1]]
            (tmp / "in.json").write_text(json.dumps(spec(repos=repos)))
            self.assertEqual(render_config.main(argv), 0)
            bundle = json.loads(values.read_text())["configBundle"]
            self.assertEqual(bundle["gitDefaultBranches"], {"app": "release/1.0"})

            # A repo removed from the input leaves no spec behind.
            (tmp / "in.json").write_text(json.dumps(spec(repos=SPEC["repos"][:1])))
            self.assertEqual(render_config.main(argv), 0)
            self.assertFalse((out / "config/repos/tools/build.json").exists())
            self.assertEqual(render_config.main(["validate", str(out)]), 0)

    def test_toml_input(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            (tmp / "in.toml").write_text(
                """
                deployment = "test"
                development = true
                [[repos]]
                name = "app"
                id = 1
                scheme = "git"
                [storage]
                blobstore = { blob_files = { path = "/data/blobs" } }
                mutable_blobstore = { blob_files = { path = "/data/mutable" } }
                metadata = { local = { local_db_path = "/data/sqlite" } }
                """
            )
            self.assertEqual(
                render_config.main(["render", str(tmp / "in.toml"), "--out", str(tmp / "b")]), 0
            )

    def test_server_flags(self):
        self.assertEqual(
            render_config.server_flags("/etc/mononoke", "prod"),
            [
                "--config", "/etc/mononoke/config",
                "--deployment", "prod",
                "--local-configerator-path", "/etc/mononoke/configerator",
                "--just-knobs-config-path", "just_knobs.json",
                "--acl-file", "/etc/mononoke/acls.json",
                "--cache-mode=disabled",
            ],
        )


if __name__ == "__main__":
    unittest.main()
