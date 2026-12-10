#!/usr/bin/env python3
# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""
Render and check the config bundle a Mononoke deployment loads.

    render_config.py render INPUT --out DIR [--helm-values FILE]
    render_config.py validate DIR [--admin PATH]

`render` turns a small declarative input (repos, storage, access) into the
files the servers read: the Deployment and one RepoSpec per repo under
`config/`, the files they read by config path under `configerator/`
(JustKnobs, redaction sets, observability, commit sync maps), and
`acls.json`. `--helm-values` also writes the bundle as a values file for
the Helm chart.

`validate` checks a bundle without a server: every file against the Thrift
schema in this tree, the cross-references a server resolves when it loads
the deployment, and the settings and knobs that decide who gets in, which
must have their enforcing values. `--admin` also loads it with the admin
tool, which runs the servers' own parser.

Both refuse, unless the input says `"development": true`, a bundle that
keeps data in local files or reaches an object store without credentials.

The generated config mirrors `tools/monolode/src/config.rs`, the config a
local deployment runs with: the same presets, derived data types and
side files. What differs is listed in README.md.
"""

from __future__ import annotations

import argparse
import copy
import hashlib
import json
import re
import shutil
import subprocess
import sys
from pathlib import Path
from typing import Any
from typing import Optional

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent / "knobs"))

import check_knobs  # noqa: E402
import thrift_schema  # noqa: E402
from thrift_schema import Type  # noqa: E402

REPO_ROOT = HERE.parents[3]
SCHEMA_DIR = REPO_ROOT / "configerator/structs/scm/mononoke"
DEFAULT_KNOBS = HERE.parent / "knobs/just_knobs.json"
KNOB_REVIEW = HERE.parent / "knobs/knob_review.json"
PENDING_SCHEMA = HERE / "pending_schema.json"

# Config paths of the side files, relative to --local-configerator-path.
REDACTION_SETS = "scm/mononoke/redaction/redaction_sets"
OBSERVABILITY = "scm/mononoke/observability/observability_config"
COMMIT_SYNC_MAPS = ("scm/mononoke/repos/commitsyncmaps/all", "scm/mononoke/repos/commitsyncmaps/current")
# The LFS server's own config, which it is pointed at with --live-config.
LFS_SERVER_CONFIG = "scm/mononoke/lfs_server/lfs_server"
KNOBS_FILE = "just_knobs.json"
# What the bundle says about itself; only a development bundle has one.
BUNDLE_INFO = "bundle.json"

STORAGE_NAME = "repodata"
SERVICE_GROUP = "all"
# COMMAND serves one-shot tools; every deployment configures it.
SERVICES = ("COMMAND", "SLAPI_SERVER", "GIT_SERVER", "LFS_SERVER", "GITIMPORT")

SCHEMES = {
    "git": ("GIT", "git"),
    "sapling": ("HG", "hg"),
    "hg": ("HG", "hg"),
}

# As monolode's DERIVED_DATA_TYPES and HG_DERIVED_DATA_TYPES.
DERIVED_DATA_TYPES = (
    "blame",
    "blame_v3",
    "bssm_v3",
    "changeset_info",
    "content_manifests",
    "deleted_manifest",
    "fastlog",
    "fastlog_v2",
    "fsnodes",
    "git_commits",
    "git_delta_manifests_v3",
    "history_manifests",
    "skeleton_manifests",
    "unodes",
    "ccsm",
    "skeleton_manifests_v2",
)
HG_DERIVED_DATA_TYPES = (
    "hgchangesets",
    "filenodes",
    "hg_augmented_manifests",
    "acl_manifests",
)

NAME_RE = re.compile(r"^[A-Za-z0-9_-]+$")
REPO_KEYS = ("name", "id", "scheme", "default_branch", "acl", "enabled", "readonly", "config")
DEFAULT_BRANCH = "main"
REPO_NAME_RE = re.compile(r"^[A-Za-z0-9_.-]+(/[A-Za-z0-9_.-]+)*$")
IDENTITY_RE = re.compile(r"^[A-Z][A-Z0-9_]*:.+$")

# The actions the servers check, by ACL section. A name they do not know is
# an error to them: a server with token login refuses the whole file.
ACL_ACTIONS = {
    "repos": {"read", "draft", "write", "bypass_readonly", "write_no_hooks", "mirror_upload", "create"},
    "workspaces": {"read", "write", "maintainers"},
    "tiers": {"trusted_parties"},
}
ACL_SECTIONS = ("repos", "repo_regions", "tiers", "workspaces", "groups", "extra_actions")


class ConfigError(Exception):
    def __init__(self, problems: list[str]):
        super().__init__("\n".join(problems))
        self.problems = problems


class Schemas:
    def __init__(self, schema_dir: Path = SCHEMA_DIR, pending: Optional[Path] = PENDING_SCHEMA):
        self.repos = thrift_schema.load(schema_dir / "repos/repos.thrift")
        # Names laid over the schema that today's servers do not know.
        self.pending: list[str] = []
        if pending is not None and pending.exists():
            self.pending = thrift_schema.apply_pending(
                self.repos, json.loads(pending.read_text())
            )
        self.observability = thrift_schema.load(
            schema_dir / "observability/observability_config.thrift"
        )
        self.lfs_server = thrift_schema.load(schema_dir / "lfs_server/lfs_server.thrift")

    def enum(self, enum: str, name: str) -> int:
        return self.repos.enum_value(enum, name)


def merge(base: Any, over: Any) -> Any:
    """`over` laid on `base`: objects merge key by key, anything else replaces."""
    if isinstance(base, dict) and isinstance(over, dict):
        out = dict(base)
        for key, value in over.items():
            out[key] = merge(base[key], value) if key in base else copy.deepcopy(value)
        return out
    return copy.deepcopy(over)


def derived_data_types(schemas: Schemas, names: tuple[str, ...]) -> dict:
    enabled = schemas.enum("RawDerivedDataState", "ENABLED")
    types = {}
    for name in names:
        regeneration: dict[str, Any] = {"state": enabled}
        key = "r1"
        if name == "git_delta_manifests_v3":
            key = "r5"
            regeneration["git_delta_manifest_v3_config"] = {
                "max_inlined_object_size": 100_000,
                "max_inlined_delta_size": 100_000,
                "delta_chunk_size": 1_000_000,
                "entry_chunk_size": 1_000_000,
            }
        elif name == "hgchangesets":
            regeneration["hg_changesets_config"] = {"set_committer_extra": True}
        types[name] = {"regenerations": {key: regeneration}}
    return types


def preset(schemas: Schemas, names: tuple[str, ...], git: bool = False) -> dict:
    """The repo config a preset name selects, as monolode's `preset_config`."""
    config = {
        "storage_config": STORAGE_NAME,
        "derived_data_config": {"types": derived_data_types(schemas, names)},
        "hook_manager_params": {"disable_acl_checker": True, "all_hooks_bypassed": False},
        "infinitepush": {"allow_writes": True, "namespace_pattern": "(^scratch/.*)"},
        # The LFS server checks the repo's ACL.
        "enforce_lfs_acl_check": True,
        "source_control_service": {
            "permit_writes": True,
            "permit_service_writes": True,
            "permit_commits_without_parents": True,
        },
        "git_configs": {
            "git_bundle_uri_config": {
                "uri_generator_type": {"local_fs": {}},
                "trusted_only": False,
            }
        },
        "filestore": {"chunk_size": 786432, "concurrency": 24},
        "commit_cloud_config": {
            "mocked_employees": [],
            "disable_interngraph_notification": True,
        },
    }
    if git:
        # Git itself accepts paths that differ only by case, and history
        # that has them could be neither imported nor pushed with the check.
        config["pushrebase"] = {"casefolding_check": False}
    return config


def check_input(spec: dict, knobs: dict[str, object]) -> list[str]:
    problems = []
    known = {
        "deployment", "repos", "storage", "common", "acls", "knobs", "presets", "services",
        "lfs_server", "development",
    }
    for key in spec:
        if key not in known:
            problems.append(f"unknown key {key!r} (known: {', '.join(sorted(known))})")
    deployment = spec.get("deployment")
    if not isinstance(deployment, str) or not NAME_RE.match(deployment):
        problems.append("deployment: a name of letters, digits, '_' and '-' is required")
    if not isinstance(spec.get("development", False), bool):
        problems.append("development: must be true or false")
    storage = spec.get("storage")
    if not isinstance(storage, dict):
        problems.append("storage: required")
    else:
        for key in ("blobstore", "mutable_blobstore", "metadata"):
            if key not in storage and not (key in OBJECT_STORE_PREFIXES and "object_store" in storage):
                problems.append(f"storage.{key}: required")

    acl_names = set((spec.get("acls") or {}).get("repos", {"default": None}))
    names: set[str] = set()
    ids: set[int] = set()
    repos = spec.get("repos", [])
    if not isinstance(repos, list):
        return problems + ["repos: must be a list"]
    for i, repo in enumerate(repos):
        where = f"repos[{i}]"
        if not isinstance(repo, dict):
            problems.append(f"{where}: must be an object")
            continue
        for key in repo:
            if key not in REPO_KEYS:
                problems.append(f"{where}: unknown key {key!r}")
        name, repo_id, scheme = repo.get("name"), repo.get("id"), repo.get("scheme")
        if not isinstance(name, str) or not REPO_NAME_RE.match(name) or ".." in name:
            problems.append(f"{where}.name: {name!r} is not a repo name")
        elif name in names:
            problems.append(f"{where}.name: {name!r} is used twice")
        else:
            names.add(name)
        if isinstance(repo_id, bool) or not isinstance(repo_id, int) or not 0 < repo_id < 2**31:
            problems.append(f"{where}.id: a positive 32-bit number is required, got {repo_id!r}")
        elif repo_id in ids:
            problems.append(f"{where}.id: {repo_id} is used twice")
        else:
            ids.add(repo_id)
        if scheme not in SCHEMES:
            problems.append(f"{where}.scheme: {scheme!r} is not one of git, sapling")
        branch = repo.get("default_branch", DEFAULT_BRANCH)
        if not isinstance(branch, str) or not REPO_NAME_RE.match(branch):
            problems.append(f"{where}.default_branch: {branch!r} is not a branch name")
        elif "default_branch" in repo and scheme in SCHEMES and SCHEMES[scheme][0] != "GIT":
            problems.append(f"{where}.default_branch: only a Git repo has one")
        if repo.get("acl", "default") not in acl_names:
            problems.append(f"{where}.acl: no ACL {repo.get('acl')!r} under acls.repos")
    # A repo name that is a directory of another cannot have its own spec file.
    for name in names:
        if any(other.startswith(name + "/") for other in names):
            problems.append(f"repo {name!r} is a path prefix of another repo's name")

    for name, value in (spec.get("knobs") or {}).items():
        if name not in knobs:
            problems.append(f"knobs.{name}: not in the production knob file")
        elif type(value) is not type(knobs[name]):
            problems.append(
                f"knobs.{name}: {value!r} is not {check_knobs.knob_type(knobs[name])}"
            )
    for service in spec.get("services", []):
        if service not in Schemas().repos.enums["MononokeService"]:
            problems.append(f"services: {service!r} is not a MononokeService")
    return problems


def mysql_metadata(mysql: dict) -> dict:
    """The metadata config for one MySQL server.

    As the MySQL connector reads it: the `oss_remote` variant, with each
    credential a `file://` reference to where it is mounted. Two databases,
    because the bookmarks tables and the rest both have a table `bookmarks`.
    """

    def database(name: str) -> dict:
        return {
            "host": mysql["host"],
            "port": mysql.get("port", 3306),
            "database": name,
            "user_secret": "file://" + mysql["user_file"],
            "password_secret": "file://" + mysql["password_file"],
        }

    main = mysql["database"]
    tables = (
        "primary",
        "filenodes",
        "mutation",
        "sparse_profiles",
        "bonsai_blob_mapping",
        "deletion_log",
        "production",
        "commit_graph",
        "bonsai_hg_mapping",
        "derived_data_mapping",
    )
    config = {table: database(main) for table in tables}
    config["bookmarks"] = database(mysql.get("bookmarks_database", main + "_bookmarks"))
    return {"oss_remote": config}


# The sub-prefix of each blobstore in an object store, as monolode names them.
OBJECT_STORE_PREFIXES = {"blobstore": "blobs", "mutable_blobstore": "mutable_blobs"}


def expand_storage(storage: dict) -> tuple[dict, list[str]]:
    """The storage config with the input's shorthands written out."""
    out = copy.deepcopy(storage)
    problems = []
    object_store = out.pop("object_store", None)
    if object_store is not None:
        if not isinstance(object_store, dict) or not isinstance(object_store.get("url"), str):
            problems.append("storage.object_store: needs a url")
        else:
            for key, prefix in OBJECT_STORE_PREFIXES.items():
                if key in out:
                    problems.append(f"storage.{key}: already given by storage.object_store")
                url = object_store["url"].rstrip("/") + "/" + prefix
                out[key] = {"object_store": {**object_store, "url": url}}
    metadata = out.get("metadata")
    if isinstance(metadata, dict) and "mysql" in metadata:
        mysql = metadata["mysql"]
        missing = [
            key
            for key in ("host", "database", "user_file", "password_file")
            if not isinstance(mysql, dict) or key not in mysql
        ]
        if len(metadata) != 1 or missing:
            problems.append(
                "storage.metadata.mysql: needs host, database, user_file and password_file"
                + (f" (missing: {', '.join(missing)})" if missing else "")
            )
        elif not all(mysql[key].startswith("/") for key in ("user_file", "password_file")):
            problems.append("storage.metadata.mysql: user_file and password_file must be absolute paths")
        elif not 0 < mysql.get("port", 3306) <= 32767:
            # The config holds the port in 16 signed bits.
            problems.append("storage.metadata.mysql.port: must be between 1 and 32767")
        else:
            out["metadata"] = mysql_metadata(mysql)
    return out, problems


def default_acls() -> dict:
    """An ACL that grants nothing: fill in identities to grant access."""
    return {"repos": {"default": {"actions": {"read": [], "write": []}}}}


def check_acls(acls: Any) -> list[str]:
    problems = []
    if not isinstance(acls, dict):
        return ["acls: must be an object"]
    extra_actions = acls.get("extra_actions", [])
    if not isinstance(extra_actions, list) or not all(isinstance(a, str) for a in extra_actions):
        problems.append("acls.extra_actions: must be a list of service names")
        extra_actions = []
    for section, value in acls.items():
        if section not in ACL_SECTIONS:
            problems.append(f"acls: unknown section {section!r}")
            continue
        if section == "extra_actions":
            continue
        if not isinstance(value, dict):
            problems.append(f"acls.{section}: must be an object")
            continue
        for name, entry in value.items():
            where = f"acls.{section}.{name}"
            if section == "groups":
                identity_lists = {"": entry}
            elif isinstance(entry, dict) and isinstance(entry.get("actions"), dict):
                identity_lists = entry["actions"]
                if set(entry) != {"actions"}:
                    problems.append(f"{where}: only 'actions' is allowed")
            else:
                problems.append(f"{where}: must be {{\"actions\": {{action: [identity]}}}}")
                continue
            known = ACL_ACTIONS.get(section)
            if section == "repos":
                known = known | set(extra_actions)
            for action, identities in identity_lists.items():
                at = f"{where}.actions.{action}" if action else where
                if action and known is not None and action not in known:
                    problems.append(
                        f"{at}: the servers check no action {action!r} "
                        f"(they check: {', '.join(sorted(known))})"
                    )
                if not isinstance(identities, list):
                    problems.append(f"{at}: must be a list of identities")
                    continue
                for identity in identities:
                    if not isinstance(identity, str) or not IDENTITY_RE.match(identity):
                        problems.append(f"{at}: {identity!r} is not TYPE:data")
                    elif "*" in identity:
                        problems.append(
                            f"{at}: {identity!r} is matched as written: an ACL has no "
                            "wildcards (grant to a group instead)"
                        )
                if section == "tiers" and action == "trusted_parties" and identities:
                    # Inert unless common.trusted_parties_hipster_tier names
                    # the tier, which is refused too.
                    problems.append(f"{at}: refused: no identity acts on behalf of another")
            if section == "repos":
                # `draft` lets a caller push to Git and upload commits; it is
                # for those who may also move public bookmarks.
                draft, write = (identity_lists.get(a) for a in ("draft", "write"))
                if isinstance(draft, list):
                    for identity in draft:
                        if not isinstance(write, list) or identity not in write:
                            problems.append(
                                f"{where}.actions.draft: {identity!r} is not granted write"
                            )
    return problems


def lint_access(deployment: dict, specs: dict[str, dict]) -> list[str]:
    """Settings that turn an access check off. The servers load a bundle
    with one of them, so this is where it is refused."""
    problems = []
    common = deployment.get("common") or {}
    if common.get("enable_http_control_api"):
        problems.append(
            "common.enable_http_control_api: refused: the control API stays off"
        )
    if common.get("global_allowlist"):
        problems.append("common.global_allowlist: refused: access is granted by the ACL file alone")
    for key in ("trusted_parties_allowlist", "trusted_parties_hipster_tier"):
        if common.get(key):
            problems.append(f"common.{key}: refused: no identity acts on behalf of another")
    if common.get("edenapi_dumper_scuba_table"):
        problems.append(
            "common.edenapi_dumper_scuba_table: refused: requests carry credentials and are not dumped"
        )

    def repo_config(where: str, config: Any) -> None:
        config = config or {}
        mode = (config.get("pushrebase") or {}).get("remote_mode")
        if mode is not None and set(mode) != {"local"}:
            problems.append(
                f"{where}.pushrebase.remote_mode: refused: a land is performed by the "
                "server that receives it"
            )
        if config.get("enforce_lfs_acl_check") is False:
            problems.append(
                f"{where}.enforce_lfs_acl_check: must stay on: it makes the LFS server "
                "check the repo's ACL"
            )
        if (config.get("hook_manager_params") or {}).get("all_hooks_bypassed"):
            problems.append(f"{where}.hook_manager_params.all_hooks_bypassed: refused: hooks run")

    presets = deployment.get("presets") or {}
    for name, preset in presets.items():
        repo_config(f"presets.{name}", preset)
    for path, spec in specs.items():
        if not spec.get("hipster_acl"):
            problems.append(f"{path}: hipster_acl is not set")
        repo_config(f"{path}: repo_config", spec.get("repo_config"))
        for tier, override in (spec.get("tier_overrides") or {}).items():
            repo_config(f"{path}: tier_overrides.{tier}", override)
        # The preset sets it; a repo's own config must not lose it.
        resolved = merge(presets.get(spec.get("preset"), {}), spec.get("repo_config") or {})
        if not resolved.get("enforce_lfs_acl_check"):
            problems.append(
                f"{path}: enforce_lfs_acl_check must be set: it makes the LFS server "
                "check the repo's ACL"
            )
    return problems


def lint_storage(storage: dict, development: bool) -> list[str]:
    """Storage that loses or exposes data. A development bundle may keep its
    data in local files and reach an object store without credentials."""
    problems = []

    def walk(where: str, node: Any) -> None:
        if isinstance(node, list):
            for i, item in enumerate(node):
                walk(f"{where}[{i}]", item)
        if not isinstance(node, dict):
            return
        for key, value in node.items():
            at = f"{where}.{key}"
            if key == "ephemeral_blobstore":
                problems.append(
                    f"{at}: the servers do not expire ephemeral blobs in an object store, "
                    "and nothing else can tell which are still needed: snapshots stay off"
                )
                continue
            if not development:
                if key in ("blob_files", "blob_sqlite"):
                    problems.append(f"{at}: blobs in local files are lost with the pod")
                elif key in ("local", "sqlite") and where.endswith(".metadata"):
                    problems.append(f"{at}: metadata in local files is lost with the pod")
                elif key == "object_store" and isinstance(value, dict):
                    if value.get("anonymous"):
                        problems.append(f"{at}.anonymous: the object store must be reached with credentials")
                    if str(value.get("endpoint", "")).startswith("http://"):
                        problems.append(f"{at}.endpoint: the object store must be reached over TLS")
            walk(at, value)

    for name, config in storage.items():
        walk(f"storage.{name}", config)
    if problems and not development:
        problems.append(
            'storage: for a deployment that is for development only, set "development": true '
            "in the input"
        )
    return problems


def lint_knobs(knobs: dict) -> list[str]:
    """The knobs that gate an access check must have their enforcing values
    in the file the servers load, whatever the input overrides."""
    flat = {**knobs.get("bools", {}), **knobs.get("ints", {})}
    _, constraints = check_knobs.load_review(KNOB_REVIEW)
    return check_knobs.check_constraints(flat, constraints)


def render(spec: dict, knobs_path: Path = DEFAULT_KNOBS) -> dict[str, str]:
    """The bundle's files: relative path -> content."""
    knobs, knob_problems = check_knobs.load_knobs(knobs_path)
    problems = [f"{knobs_path}: {p}" for p in knob_problems] + check_input(spec, knobs)
    acls = spec.get("acls") or default_acls()
    problems += check_acls(acls)
    if problems:
        raise ConfigError(problems)

    schemas = Schemas()
    repos_schema = schemas.repos
    deployment_name = spec["deployment"]
    storage, problems = expand_storage(spec["storage"])
    if problems:
        raise ConfigError(problems)
    services = [schemas.enum("MononokeService", name) for name in SERVICES]
    services += [
        schemas.enum("MononokeService", name)
        for name in spec.get("services", [])
        if name not in SERVICES
    ]

    common = merge(
        {
            # Repos keep redaction on, and fail to load without this.
            "redaction_config": {
                "blobstore": STORAGE_NAME,
                "redaction_sets_location": REDACTION_SETS,
            },
        },
        spec.get("common") or {},
    )
    presets = {
        "hg": preset(schemas, DERIVED_DATA_TYPES + HG_DERIVED_DATA_TYPES),
        "git": preset(schemas, DERIVED_DATA_TYPES, git=True),
    }
    for name, over in (spec.get("presets") or {}).items():
        if name not in presets:
            raise ConfigError([f"presets.{name}: the presets are hg and git"])
        presets[name] = merge(presets[name], over)

    deployment: dict[str, Any] = {
        "common": common,
        "storage": {STORAGE_NAME: storage},
        "services": {str(s): {"legacy_tier": deployment_name} for s in services},
        "repos": [],
        "service_groups": {SERVICE_GROUP: services},
        "presets": presets,
    }
    files: dict[str, str] = {}
    for repo in spec.get("repos", []):
        scheme, preset_name = SCHEMES[repo["scheme"]]
        deployment["repos"].append(
            {
                "repo_name": repo["name"],
                "repo_id": repo["id"],
                "spec_path": repo["name"],
                "is_deep_sharded": False,
                "service_groups": [SERVICE_GROUP],
                "enabled": repo.get("enabled", True),
            }
        )
        repo_spec: dict[str, Any] = {
            "repo_id": repo["id"],
            "repo_name": repo["name"],
            "hipster_acl": repo.get("acl", "default"),
            "enabled": repo.get("enabled", True),
            "readonly": repo.get("readonly", False),
            "default_commit_identity_scheme": schemas.enum("RawCommitIdentityScheme", scheme),
            "tiers": [],
            "t_shirt_size": schemas.enum("TShirtSize", "SMALL"),
            "sharding_regions": schemas.enum("ShardingRegions", "BGM_ONLY_REGIONS"),
            "preset": preset_name,
        }
        if repo.get("config"):
            repo_spec["repo_config"] = repo["config"]
        files[f"config/repos/{repo['name']}.json"] = to_json(
            thrift_schema.complete(repos_schema, Type("RepoSpec"), repo_spec)
        )
    files[f"config/deployments/{deployment_name}.json"] = to_json(
        thrift_schema.complete(repos_schema, Type("Deployment"), deployment)
    )

    knob_values = {"bools": {}, "ints": {}}
    for name, value in {**knobs, **(spec.get("knobs") or {})}.items():
        knob_values["bools" if type(value) is bool else "ints"][name] = value
    files[f"configerator/{KNOBS_FILE}"] = to_json(
        {section: dict(sorted(values.items())) for section, values in knob_values.items()}
    )
    files[f"configerator/{REDACTION_SETS}"] = to_json({"all_redactions": []})
    files[f"configerator/{OBSERVABILITY}"] = to_json(
        thrift_schema.complete(
            schemas.observability,
            Type("ObservabilityConfig"),
            {
                "scuba_config": {
                    "level": schemas.observability.enum_value("ScubaVerbosityLevel", "Normal")
                },
                # Each name here is a knob the servers read: see deploy/knobs/KNOBS.md.
                "enabled_experiments_jk": [],
            },
        )
    )
    for path in COMMIT_SYNC_MAPS:
        files[f"configerator/{path}"] = to_json({})
    files[f"configerator/{LFS_SERVER_CONFIG}"] = to_json(
        thrift_schema.complete(
            schemas.lfs_server,
            Type("LfsServerConfig"),
            merge(
                {
                    # The LFS server checks ACLs, together with the repo's
                    # enforce_lfs_acl_check, which the presets set.
                    "enforce_acl_check": True,
                    # Stays off: with it, a server without token login also
                    # refuses health checks, which carry no identity. The
                    # ACL check already refuses such callers on a repo.
                    "enforce_authentication": False,
                    # No reverse DNS lookup of each client address.
                    "disable_hostname_logging": True,
                },
                spec.get("lfs_server") or {},
            ),
        )
    )
    files["acls.json"] = to_json(acls)
    if spec.get("development"):
        files[BUNDLE_INFO] = to_json({"development": True})

    problems = validate(files, schemas)
    if problems:
        raise ConfigError(problems)
    return files


def to_json(value: Any) -> str:
    return json.dumps(value, indent=2) + "\n"


def digest(files: dict[str, str]) -> str:
    h = hashlib.sha256()
    for path in sorted(files):
        h.update(path.encode() + b"\0" + files[path].encode() + b"\0")
    return h.hexdigest()


def validate(files: dict[str, str], schemas: Optional[Schemas] = None) -> list[str]:
    """Why a server would not load this bundle, as far as can be told without one."""
    schemas = schemas or Schemas()
    repos_schema = schemas.repos
    problems: list[str] = []
    parsed: dict[str, Any] = {}
    for path, text in files.items():
        try:
            parsed[path] = json.loads(text)
        except ValueError as e:
            problems.append(f"{path}: not JSON: {e}")

    deployments = [p for p in parsed if p.startswith("config/deployments/")]
    if len(deployments) != 1:
        return problems + [f"expected one file under config/deployments/, found {len(deployments)}"]
    deployment_path = deployments[0]
    deployment = parsed[deployment_path]
    problems += [
        f"{deployment_path}: {p}"
        for p in thrift_schema.validate(repos_schema, Type("Deployment"), deployment)
    ]
    storage = deployment.get("storage") if isinstance(deployment, dict) else None
    development = bool((parsed.get(BUNDLE_INFO) or {}).get("development"))
    if isinstance(storage, dict):
        problems += [f"{deployment_path}: {p}" for p in lint_storage(storage, development)]
    if problems:
        return problems

    presets = deployment.get("presets") or {}
    services = deployment.get("services", {})
    command = str(schemas.enum("MononokeService", "COMMAND"))
    if command not in services:
        problems.append(f"{deployment_path}: services must configure COMMAND ({command})")
    groups = deployment.get("service_groups") or {}
    for name, members in groups.items():
        for service in members:
            if str(service) not in services:
                problems.append(
                    f"{deployment_path}: service group {name} lists service {service}, "
                    "which the deployment does not configure"
                )
    redaction = deployment.get("common", {}).get("redaction_config")
    if redaction is None:
        problems.append(f"{deployment_path}: common.redaction_config is required")
    else:
        if redaction.get("blobstore") not in storage:
            problems.append(
                f"{deployment_path}: redaction_config.blobstore names storage "
                f"{redaction.get('blobstore')!r}, which is not defined"
            )
        location = redaction.get("redaction_sets_location")
        if f"configerator/{location}" not in files:
            problems.append(f"configerator/{location}: missing (redaction_sets_location)")
    for name, config in storage.items():
        for key in ("blobstore", "mutable_blobstore", "metadata"):
            if not config.get(key):
                problems.append(f"{deployment_path}: storage.{name}.{key} is not set")
    for name, config in presets.items():
        if config.get("storage_config") not in storage:
            problems.append(
                f"{deployment_path}: preset {name} names storage "
                f"{config.get('storage_config')!r}, which is not defined"
            )

    acl_repos = (parsed.get("acls.json") or {}).get("repos", {})
    problems += check_acls(parsed["acls.json"]) if "acls.json" in parsed else ["acls.json: missing"]
    seen_names: set[str] = set()
    seen_ids: set[int] = set()
    spec_paths = set()
    for repo in deployment.get("repos", []):
        name, repo_id = repo.get("repo_name"), repo.get("repo_id")
        if name in seen_names:
            problems.append(f"{deployment_path}: repo {name} is listed more than once")
        if repo_id in seen_ids:
            problems.append(f"{deployment_path}: repo id {repo_id} is given to more than one repo")
        seen_names.add(name)
        seen_ids.add(repo_id)
        for group in repo.get("service_groups") or []:
            if group not in groups:
                problems.append(f"{deployment_path}: repo {name} names unknown service group {group}")
        spec_path = f"config/repos/{repo.get('spec_path')}.json"
        spec_paths.add(spec_path)
        spec = parsed.get(spec_path)
        if spec is None:
            problems.append(f"{spec_path}: missing (spec of repo {name})")
            continue
        spec_problems = thrift_schema.validate(repos_schema, Type("RepoSpec"), spec)
        problems += [f"{spec_path}: {p}" for p in spec_problems]
        if spec_problems:
            continue
        if spec.get("repo_name") != name or spec.get("repo_id") != repo_id:
            problems.append(
                f"{spec_path}: is for repo {spec.get('repo_name')} (id {spec.get('repo_id')}), "
                f"but the deployment lists it as {name} (id {repo_id})"
            )
        if spec.get("preset") is not None and spec["preset"] not in presets:
            problems.append(f"{spec_path}: names preset {spec['preset']!r}, which is not defined")
        config = merge(presets.get(spec.get("preset"), {}), spec.get("repo_config") or {})
        if config.get("storage_config") not in storage:
            problems.append(
                f"{spec_path}: resolves to storage {config.get('storage_config')!r}, "
                "which is not defined"
            )
        scheme = spec.get("default_commit_identity_scheme")
        if scheme not in (
            schemas.enum("RawCommitIdentityScheme", "HG"),
            schemas.enum("RawCommitIdentityScheme", "GIT"),
        ):
            problems.append(f"{spec_path}: default_commit_identity_scheme must be HG or GIT")
        if spec.get("hipster_acl") not in acl_repos:
            problems.append(f"{spec_path}: ACL {spec.get('hipster_acl')!r} is not in acls.json")
    for path in parsed:
        if path.startswith("config/repos/") and path not in spec_paths:
            problems.append(f"{path}: no repo of the deployment uses this spec")
    problems += [
        f"{deployment_path}: {p}" if not p.startswith("config/") else p
        for p in lint_access(deployment, {p: parsed[p] for p in sorted(spec_paths) if p in parsed})
    ]

    observability = parsed.get(f"configerator/{OBSERVABILITY}")
    if observability is None:
        problems.append(f"configerator/{OBSERVABILITY}: missing")
    else:
        problems += [
            f"configerator/{OBSERVABILITY}: {p}"
            for p in thrift_schema.validate(
                schemas.observability, Type("ObservabilityConfig"), observability
            )
        ]
    for path in COMMIT_SYNC_MAPS:
        if f"configerator/{path}" not in files:
            problems.append(f"configerator/{path}: missing")
    lfs_server = parsed.get(f"configerator/{LFS_SERVER_CONFIG}")
    if lfs_server is None:
        problems.append(f"configerator/{LFS_SERVER_CONFIG}: missing")
    else:
        problems += [
            f"configerator/{LFS_SERVER_CONFIG}: {p}"
            for p in thrift_schema.validate(
                schemas.lfs_server, Type("LfsServerConfig"), lfs_server
            )
        ]
        if not lfs_server.get("enforce_acl_check"):
            problems.append(
                f"configerator/{LFS_SERVER_CONFIG}: enforce_acl_check must be on: it makes "
                "the LFS server check ACLs"
            )

    knobs_path = f"configerator/{KNOBS_FILE}"
    knobs = parsed.get(knobs_path)
    if knobs is None:
        problems.append(f"{knobs_path}: missing")
    else:
        names = set(knobs.get("bools", {})) | set(knobs.get("ints", {}))
        for experiment in (observability or {}).get("enabled_experiments_jk", []):
            if experiment.get("jk_name") not in names:
                problems.append(
                    f"configerator/{OBSERVABILITY}: experiment knob "
                    f"{experiment.get('jk_name')!r} is not in {knobs_path}"
                )
        for section, python_type in (("bools", bool), ("ints", int)):
            for name, value in knobs.get(section, {}).items():
                if type(value) is not python_type:
                    problems.append(f"{knobs_path}: {name} in {section} is {value!r}")
        problems += [f"{knobs_path}: {p}" for p in lint_knobs(knobs)]
    return problems


def pending_in_use(files: dict[str, str], schemas: Optional[Schemas] = None) -> list[str]:
    """The names from pending_schema.json a bundle relies on: today's servers
    do not load a bundle that uses any."""
    schemas = schemas or Schemas()
    if not schemas.pending:
        return []
    strict = Schemas(pending=None).repos
    problems = []
    for path, text in files.items():
        root = {"config/deployments/": "Deployment", "config/repos/": "RepoSpec"}
        for prefix, type_name in root.items():
            if path.startswith(prefix):
                problems += thrift_schema.validate(strict, Type(type_name), json.loads(text))
    used = [
        name
        for name in schemas.pending
        if any(f"no variant {name.split('.')[-1]!r}" in p or f"no field {name.split('.')[-1]!r}" in p
               for p in problems)
    ]
    return used


def read_bundle(root: Path) -> dict[str, str]:
    files = {}
    for sub in ("config", "configerator"):
        for path in sorted((root / sub).rglob("*")):
            if path.is_file():
                files[str(path.relative_to(root))] = path.read_text()
    for name in ("acls.json", BUNDLE_INFO):
        if (root / name).exists():
            files[name] = (root / name).read_text()
    return files


def server_flags(root: str, deployment: str) -> list[str]:
    """The flags every server and tool takes to load a bundle at `root`."""
    return [
        "--config",
        f"{root}/config",
        "--deployment",
        deployment,
        "--local-configerator-path",
        f"{root}/configerator",
        "--just-knobs-config-path",
        KNOBS_FILE,
        "--acl-file",
        f"{root}/acls.json",
        "--cache-mode=disabled",
    ]


def validate_with_admin(admin: Path, root: Path, files: dict[str, str]) -> list[str]:
    """Load the bundle with the admin tool, and check it lists the same repos."""
    deployment_path = next(p for p in files if p.startswith("config/deployments/"))
    deployment = Path(deployment_path).stem
    command = [str(admin), *server_flags(str(root.resolve()), deployment), "list-repos"]
    result = subprocess.run(command, capture_output=True, text=True)
    if result.returncode != 0:
        return [f"{' '.join(command)} exited {result.returncode}:\n{result.stderr.strip()}"]
    want = {
        (str(repo["repo_id"]), repo["repo_name"])
        for repo in json.loads(files[deployment_path])["repos"]
        if repo.get("enabled", True)
    }
    got = {tuple(line.split(None, 1)) for line in result.stdout.splitlines() if line.strip()}
    if got != want:
        return [f"admin list-repos printed {sorted(got)}, expected {sorted(want)}"]
    return []


def warn_pending(files: dict[str, str]) -> None:
    used = pending_in_use(files)
    if used:
        print(
            "warning: this bundle uses config that is not in the schema yet "
            f"({', '.join(used)}; see pending_schema.json): servers built before those "
            "changes will not load it",
            file=sys.stderr,
        )


def load_input(path: Path) -> dict:
    if path.suffix == ".toml":
        import tomllib

        return tomllib.loads(path.read_text())
    return json.loads(path.read_text())


def main(argv: Optional[list[str]] = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    commands = parser.add_subparsers(dest="command", required=True)
    render_parser = commands.add_parser("render", help="render a bundle from an input file")
    render_parser.add_argument("input", type=Path, help="the input, as .json or .toml")
    render_parser.add_argument("--out", type=Path, required=True, help="the bundle directory")
    render_parser.add_argument(
        "--helm-values", type=Path, help="also write the bundle as a Helm values file"
    )
    render_parser.add_argument(
        "--knobs", type=Path, default=DEFAULT_KNOBS, help="the knob file (default: %(default)s)"
    )
    validate_parser = commands.add_parser("validate", help="check a bundle")
    validate_parser.add_argument("bundle", type=Path)
    validate_parser.add_argument(
        "--admin", type=Path, help="the admin binary: also load the bundle with it"
    )
    args = parser.parse_args(argv)

    try:
        if args.command == "render":
            files = render(load_input(args.input), args.knobs)
            # Files of an earlier render that this one does not produce would
            # still be loaded: a removed repo's spec, for one.
            for stale in set(read_bundle(args.out)) - set(files) if args.out.exists() else ():
                (args.out / stale).unlink()
            # Earlier versions wrote SQL here; nothing reads it any more.
            shutil.rmtree(args.out / "sql", ignore_errors=True)
            for path, text in files.items():
                target = args.out / path
                target.parent.mkdir(parents=True, exist_ok=True)
                target.write_text(text)
            deployment = Path(next(p for p in files if p.startswith("config/deployments/"))).stem
            if args.helm_values:
                spec = load_input(args.input)
                values = {
                    "configBundle": {
                        "deployment": deployment,
                        "digest": digest(files),
                        "files": {p: t for p, t in files.items() if p != BUNDLE_INFO},
                        "development": BUNDLE_INFO in files,
                        # For `admin bootstrap-repo`, which the chart runs.
                        "gitDefaultBranches": {
                            repo["name"]: repo["default_branch"]
                            for repo in spec.get("repos", [])
                            if repo.get("default_branch", DEFAULT_BRANCH) != DEFAULT_BRANCH
                        },
                    }
                }
                args.helm_values.write_text(to_json(values))
            print(f"rendered {len(files)} files for deployment {deployment} into {args.out}")
            warn_pending(files)
        else:
            files = read_bundle(args.bundle)
            problems = validate(files)
            if not problems and args.admin:
                problems = validate_with_admin(args.admin, args.bundle, files)
            if problems:
                raise ConfigError(problems)
            checked = "schema, cross-references" + (" and the admin tool" if args.admin else "")
            print(f"{args.bundle}: ok ({len(files)} files; checked: {checked})")
            warn_pending(files)
    except ConfigError as e:
        for problem in e.problems:
            print(f"error: {problem}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
