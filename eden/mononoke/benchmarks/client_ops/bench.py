#!/usr/bin/env python3
# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""Client-operation benchmark for a local Mononoke deployment.

Builds a deployment in --work-dir from the binaries in --bin-dir, starts
`git_server` and the SLAPI server (`mononoke`) itself, drives them with
stock `git` and `sl`, and records for every client operation: wall time,
server CPU time, server peak resident memory, and the number of blobstore
and SQL operations. See README.md for the scenarios and the inputs.
"""

from __future__ import annotations

import argparse
import contextlib
import json
import os
import re
import shlex
import shutil
import signal
import ssl
import subprocess
import sys
import threading
import time
import urllib.request
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from corpus import Corpus  # noqa: E402

HERE = Path(__file__).resolve().parent
MONONOKE = HERE.parent.parent
TICK = os.sysconf("SC_CLK_TCK")
CLIENT_INFO = '{"request_info": {"entry_point": "CurlTest", "correlator": "bench"}}'

# Per-request counters the servers write to their request log.
REQUEST_COUNTERS = {
    "BlobGets": "blob_gets",
    "BlobPuts": "blob_puts",
    "BlobPresenceChecks": "blob_is_present",
    "SqlReadsReplica": "sql_reads_replica",
    "SqlReadsMaster": "sql_reads_master",
    "SqlWrites": "sql_writes",
    "CachelibHits": "cache_hits",
    "CachelibMisses": "cache_misses",
}
# Process-wide Prometheus counters, summed over their labels.
METRICS = {
    "mononoke_blobstore_get_total": "blob_gets",
    "mononoke_blobstore_put_total": "blob_puts",
    "mononoke_blobstore_is_present_total": "blob_is_present",
    "mononoke_dbbookmarks_get_bookmark_total": "bookmark_gets",
    "mononoke_sql_telemetry_error_total": "sql_errors",
    "mononoke_sql_telemetry_retried_total": "sql_retried",
    "mononoke_sql_telemetry_conflict_total": "sql_conflicts",
    "mononoke_objectstore_put_ms_sum": "store_put_ms",
    "mononoke_objectstore_put_ms_count": "store_puts",
    "mononoke_objectstore_get_ms_sum": "store_get_ms",
    "mononoke_objectstore_get_ms_count": "store_gets",
    "mononoke_objectstore_slot_wait_ms_sum": "store_slot_wait_ms",
    "mononoke_objectstore_retries_total": "store_retries",
}
# Failed query attempts, by query.
SQL_ERRORS_BY_QUERY = "mononoke_sql_telemetry_query_error_total"
# Per database: the one for bookmarks, and the main one.
SQL_METRICS = {
    "mononoke_sql_mysql_ffi_get_connection_ms_count": "sql_conn_gets",
    "mononoke_sql_mysql_ffi_get_connection_ms_sum": "sql_conn_get_ms",
    "mononoke_sql_mysql_ffi_raw_query_ms_count": "sql_queries",
    "mononoke_sql_mysql_ffi_raw_query_ms_sum": "sql_query_ms",
}


def log(msg: str) -> None:
    print(f"[bench {time.strftime('%H:%M:%S')}] {msg}", file=sys.stderr, flush=True)


def refuse_inside_repo(path: Path) -> None:
    for parent in [path, *path.parents]:
        for marker in (".git", ".sl", ".hg"):
            if (parent / marker).exists():
                sys.exit(
                    f"{path} is inside the repository at {parent}: clients would "
                    "adopt it. Use a directory outside any checkout."
                )


class Server:
    """One server process started and owned by this script."""

    def __init__(self, name: str, argv: list[str], env: dict, work: Path):
        self.name = name
        self.argv = argv
        self.env = env
        self.addr_file = work / "run" / f"{name}.addr"
        self.metrics_file = work / "run" / f"{name}.metrics_addr"
        self.pid_file = work / "run" / f"{name}.pid"
        self.scuba = work / "logs" / f"{name}_scuba.json"
        self.log = work / "logs" / f"{name}.log"
        self.proc: subprocess.Popen | None = None

    @property
    def pid(self) -> int:
        assert self.proc is not None
        return self.proc.pid

    def start(self) -> None:
        for path in (self.addr_file, self.metrics_file):
            path.unlink(missing_ok=True)
        out = open(self.log, "ab")
        self.proc = subprocess.Popen(
            self.argv,
            env=self.env,
            stdin=subprocess.DEVNULL,
            stdout=out,
            stderr=out,
            start_new_session=True,
        )
        self.pid_file.write_text(f"{self.proc.pid}\n")

    def stop(self) -> None:
        if self.proc is None:
            return
        if self.proc.poll() is None:
            self.proc.send_signal(signal.SIGTERM)
            try:
                self.proc.wait(timeout=60)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait()
        self.proc = None
        self.pid_file.unlink(missing_ok=True)

    def port(self) -> int:
        return int(self.addr_file.read_text().strip().rsplit(":", 1)[1])

    def cpu_seconds(self) -> float:
        fields = Path(f"/proc/{self.pid}/stat").read_text().rsplit(")", 1)[1].split()
        return (int(fields[11]) + int(fields[12])) / TICK

    def reset_peak_rss(self) -> None:
        with contextlib.suppress(OSError):
            Path(f"/proc/{self.pid}/clear_refs").write_text("5")

    def peak_rss_mb(self) -> float:
        for line in Path(f"/proc/{self.pid}/status").read_text().splitlines():
            if line.startswith("VmHWM:"):
                return int(line.split()[1]) / 1024
        return 0.0

    def metrics(self) -> dict[str, float]:
        if not self.metrics_file.exists():
            return {}
        url = f"http://{self.metrics_file.read_text().strip()}/metrics"
        totals: dict[str, float] = {}
        try:
            text = urllib.request.urlopen(url, timeout=10).read().decode()
        except OSError:
            return {}
        for line in text.splitlines():
            if line.startswith("#") or not line.strip():
                continue
            name = re.split(r"[{ ]", line, maxsplit=1)[0]
            value = float(line.rsplit(" ", 1)[1])
            if name in METRICS:
                key = METRICS[name]
                totals[key] = totals.get(key, 0.0) + value
            elif name == SQL_ERRORS_BY_QUERY:
                query = re.search(r'query="([^"]*)"', line)
                key = f"sql_errors.{query.group(1) if query else '?'}"
                totals[key] = totals.get(key, 0.0) + value
            elif name in SQL_METRICS:
                database = re.search(r'database="([^"]*)"', line)
                which = "bookmarks" if database and "bookmarks" in database.group(1) else "main"
                key = f"{SQL_METRICS[name]}.{which}"
                totals[key] = totals.get(key, 0.0) + value
        return totals

    def scuba_offset(self) -> int:
        return self.scuba.stat().st_size if self.scuba.exists() else 0

    def request_counters(self, offset: int) -> dict[str, int]:
        """Sum the per-request counters of requests logged after `offset`."""
        totals: dict[str, int] = {}
        if not self.scuba.exists():
            return totals
        with open(self.scuba, "rb") as f:
            f.seek(offset)
            for raw in f:
                try:
                    sample = json.loads(raw)
                except ValueError:
                    continue
                ints = sample.get("int", {})
                if "http_status" not in ints:
                    continue
                totals["requests"] = totals.get("requests", 0) + 1
                for field, key in REQUEST_COUNTERS.items():
                    if field in ints:
                        totals[key] = totals.get(key, 0) + ints[field]
        return totals


class Bench:
    def __init__(self, args: argparse.Namespace):
        self.args = args
        self.bin = Path(args.bin_dir).resolve()
        self.work = Path(args.work_dir).resolve()
        refuse_inside_repo(self.work)
        self.dep = self.work / "deployment"
        self.name = "bench"
        self.certs = Path(args.certs_dir).resolve()
        self.servers: dict[str, Server] = {}
        self.results: list[dict] = []
        self.next_repo_id = args.repo_id_base
        self.repo_ids: dict[str, int] = {}
        self.home = self.work / "home"
        self.git = shlex.split(args.git)
        self.sl = shlex.split(args.sl)
        self.proxies = dict(p.split("=", 1) for p in args.proxy_control)
        self.token_file = self.work / "tokens.json"
        self.token = None

    # -- deployment ------------------------------------------------------

    def tool_env(self) -> dict:
        env = {
            "PATH": os.environ.get("PATH", ""),
            "HOME": str(self.home),
            "MONOLODE_DIR": str(self.dep),
            "HGRCPATH": "",
            "GIT_CONFIG_NOSYSTEM": "1",
            "GIT_CONFIG_GLOBAL": "/dev/null",
            "GIT_TERMINAL_PROMPT": "0",
            "LANG": "C.UTF-8",
        }
        for item in self.args.env:
            key, _, value = item.partition("=")
            env[key] = value
        for key in ("LD_LIBRARY_PATH", "TMPDIR"):
            if key in os.environ:
                env[key] = os.environ[key]
        return env

    def run(self, argv: list[str], cwd: Path | None = None, check: bool = True, env=None):
        proc = subprocess.run(
            argv,
            cwd=cwd or self.work,
            env=env or self.tool_env(),
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
        )
        if check and proc.returncode != 0:
            raise RuntimeError(
                f"{' '.join(argv[:6])} ... exited {proc.returncode}:\n"
                + proc.stdout.decode(errors="replace")[-3000:]
            )
        return proc

    def common_args(self) -> list[str]:
        return [
            "--config",
            str(self.dep / "config"),
            "--deployment",
            self.name,
            "--local-configerator-path",
            str(self.dep / "configerator"),
            "--just-knobs-config-path",
            "just_knobs.json",
            "--acl-file",
            str(self.dep / "acls.json"),
        ]

    def cache_args(self) -> list[str]:
        mode = self.args.cache_mode
        args = [f"--cache-mode={mode}"]
        if mode != "disabled" and self.args.cache_size_gb:
            args.append(f"--cache-size-gb={self.args.cache_size_gb}")
        return args

    def init(self) -> None:
        if self.dep.exists():
            sys.exit(f"{self.dep} exists: give a fresh --work-dir")
        for sub in ("run", "logs", "corpus", "clones", "home", "client"):
            (self.work / sub).mkdir(parents=True, exist_ok=True)
        self.run(
            [
                str(self.bin / "monolode"),
                "init",
                str(self.dep),
                "--bin-dir",
                str(self.bin),
                "--deployment",
                self.name,
                "--certs-dir",
                str(self.certs),
                "--just-knobs",
                str(Path(self.args.knobs).resolve()),
            ]
        )
        self.patch_storage()
        self.patch_knobs()
        if self.args.token_login:
            self.set_up_token_login()

    def set_up_token_login(self) -> None:
        """A token for the client, its entry for the servers, and its user in the ACLs."""
        minted = subprocess.run(
            [str(self.bin / "admin"), *self.common_args(), "--cache-mode=disabled",
             "token", "mint", "--user", "bench", "--json"],
            env=self.tool_env(), stdin=subprocess.DEVNULL, capture_output=True, check=True,
        )
        minted = json.loads(minted.stdout)
        self.token_file.write_text(json.dumps({"tokens": [minted["entry"]]}))
        self.token = minted["token"]
        path = self.dep / "acls.json"
        acls = json.loads(path.read_text())
        for group in acls.values():
            for acl in group.values():
                for members in acl.get("actions", {}).values():
                    members.append("USER:bench")
        path.write_text(json.dumps(acls, indent=2))

    def patch_storage(self) -> None:
        a = self.args
        path = self.dep / "config" / "deployments" / f"{self.name}.json"
        deployment = json.loads(path.read_text())
        storage = deployment["storage"]["repodata"]
        if a.mysql:
            host, _, port = a.mysql.rpartition(":")

            def database(name: str) -> dict:
                return {
                    "host": host,
                    "port": int(port),
                    "database": name,
                    "user_secret": "file://" + str(Path(a.mysql_user_file).resolve()),
                    "password_secret": "file://"
                    + str(Path(a.mysql_password_file).resolve()),
                }

            main = database(a.mysql_database)
            storage["metadata"] = {
                "oss_remote": {
                    "primary": main,
                    "filenodes": main,
                    "mutation": main,
                    "sparse_profiles": main,
                    "derived_data_mapping": main,
                    "bookmarks": database(a.mysql_bookmarks_database),
                }
            }
        if a.blobstore_url:

            def store(suffix: str) -> dict:
                config: dict = {"url": a.blobstore_url.rstrip("/") + "/" + suffix}
                if a.blobstore_endpoint:
                    config["endpoint"] = a.blobstore_endpoint
                if a.blobstore_region:
                    config["region"] = a.blobstore_region
                if a.blobstore_anonymous:
                    config["anonymous"] = True
                for item in a.blobstore_option:
                    key, _, value = item.partition("=")
                    config[key] = json.loads(value)
                return {"object_store": config}

            storage["blobstore"] = store("blobs")
            storage["mutable_blobstore"] = store("mutable_blobs")
        elif a.blobstore == "sqlite":
            data = self.dep / "data"
            storage["blobstore"] = {"blob_sqlite": {"path": str(data / "blobs")}}
        for item in a.preset_option:
            # PRESET:dotted.key=JSON, e.g. git:pushrebase.casefolding_check=false
            target, _, value = item.partition("=")
            preset, _, dotted = target.partition(":")
            node = deployment["presets"][preset]
            *parents, leaf = dotted.split(".")
            for key in parents:
                node = node.setdefault(key, {})
            node[leaf] = json.loads(value)
        path.write_text(json.dumps(deployment, indent=1))

    def patch_knobs(self) -> None:
        if not self.args.knob:
            return
        path = self.dep / "configerator" / "just_knobs.json"
        knobs = json.loads(path.read_text())
        for item in self.args.knob:
            name, _, value = item.partition("=")
            if value in ("true", "false"):
                knobs["bools"][name] = value == "true"
                knobs["ints"].pop(name, None)
            else:
                knobs["ints"][name] = int(value)
                knobs["bools"].pop(name, None)
        path.write_text(json.dumps(knobs, indent=2))

    def has_flag(self, binary: str, flag: str) -> bool:
        out = self.run([str(self.bin / binary), "--help"], check=False).stdout.decode()
        return flag in out

    def server_env(self) -> dict:
        env = self.tool_env()
        env["GLOG_minloglevel"] = "5"
        return env

    def make_server(self, name: str) -> Server:
        a = self.args
        certs = self.dep / "certs"
        binary = {"git": "git_server", "slapi": "mononoke"}[name]
        service = {"git": "GIT_SERVER", "slapi": "SLAPI_SERVER"}[name]
        server = Server(name, [], self.server_env(), self.work)
        argv = [str(self.bin / binary), *self.common_args(), "--service", service]
        argv += self.cache_args()
        if a.runtime_threads:
            argv += ["--runtime-threads", str(a.runtime_threads)]
        argv += ["--bound-address-file", str(server.addr_file)]
        argv += ["--scuba-log-file", str(server.scuba)]
        for flag, file in (
            ("--tls-ca", "root-ca.crt"),
            ("--tls-private-key", "localhost.key"),
            ("--tls-certificate", "localhost.crt"),
            ("--tls-ticket-seeds", "server.pem.seeds"),
        ):
            argv += [flag, str(certs / file)]
        if name == "git":
            argv += ["--listen-port", "0"]
        else:
            argv += [
                "--land-service-client-cert",
                str(certs / "proxy.crt"),
                "--land-service-client-private-key",
                str(certs / "proxy.key"),
                "--scribe-logging-directory",
                str(self.dep / "scribe"),
                "--listening-host-port",
                "[::1]:0",
                "--no-default-scuba-dataset",
            ]
        if a.disable_bookmark_cache_warming:
            argv.append("--disable-bookmark-cache-warming")
        if a.token_login:
            argv += ["--disable-mtls", "--auth-token-file", str(self.token_file),
                     "--auth-failed-login-limit", "0"]
        if self.has_flag(binary, "--metrics-host-port"):
            argv += [
                "--metrics-host-port",
                "127.0.0.1:0",
                "--metrics-bound-address-file",
                str(server.metrics_file),
            ]
        argv += a.server_arg
        argv += a.git_server_arg if name == "git" else a.slapi_arg
        if a.taskset:
            argv = ["taskset", "-c", a.taskset, *argv]
        server.argv = argv
        return server

    def tls_context(self) -> ssl.SSLContext:
        certs = self.dep / "certs"
        ctx = ssl.create_default_context(cafile=str(certs / "root-ca.crt"))
        ctx.load_cert_chain(str(certs / "client0.crt"), str(certs / "client0.key"))
        return ctx

    def http_ok(self, url: str) -> bool:
        headers = {"x-client-info": CLIENT_INFO}
        if self.token:
            headers["Authorization"] = f"Bearer {self.token}"
        request = urllib.request.Request(url, headers=headers)
        try:
            with urllib.request.urlopen(request, timeout=10, context=self.tls_context()) as r:
                return r.status == 200
        except OSError:
            return False

    def base_url(self, name: str) -> str:
        return f"https://localhost:{self.servers[name].port()}"

    def repo_url(self, name: str, repo: str) -> str:
        if name == "git":
            return (
                f"{self.base_url('git')}/repos/git/ro/{repo}.git"
                "/info/refs?service=git-upload-pack"
            )
        return f"{self.base_url('slapi')}/edenapi/{repo}/capabilities"

    def start(self, name: str, wait_repos: bool = True) -> float:
        """Start a server; returns seconds until it answers for every repo."""
        server = self.servers.get(name) or self.make_server(name)
        self.servers[name] = server
        began = time.monotonic()
        server.start()
        deadline = began + self.args.start_timeout
        while not server.addr_file.exists() or not server.addr_file.read_text().strip():
            if server.proc.poll() is not None:
                tail = server.log.read_text(errors="replace")[-3000:]
                raise RuntimeError(f"{name} exited at start:\n{tail}")
            if time.monotonic() > deadline:
                raise RuntimeError(f"{name} did not bind within the start timeout")
            time.sleep(0.05)
        kind = "git" if name == "git" else "hg"
        repos = [r for r, k in self.repo_kinds.items() if k == kind] if wait_repos else []
        for repo in repos:
            self.wait_served(name, repo, deadline)
        return time.monotonic() - began

    def wait_served(self, name: str, repo: str, deadline: float | None = None) -> None:
        deadline = deadline or time.monotonic() + self.args.start_timeout
        while not self.http_ok(self.repo_url(name, repo)):
            if self.servers[name].proc.poll() is not None:
                tail = self.servers[name].log.read_text(errors="replace")[-3000:]
                raise RuntimeError(f"{name} exited:\n{tail}")
            if time.monotonic() > deadline:
                raise RuntimeError(f"{name} does not serve {repo}")
            time.sleep(0.1)

    def restart(self, name: str) -> float:
        self.servers[name].stop()
        return self.start(name)

    def stop_all(self) -> None:
        for server in self.servers.values():
            server.stop()

    repo_kinds: dict[str, str] = {}
    # Set when an operation failed without ending its scenario.
    failed = False
    # The main bookmark of an sl repo when it is not `main`.
    sl_bookmarks: dict[str, str] = {}
    # Servers whose usage the current scenario's rows report.
    active: tuple[str, ...] = ("git", "slapi")

    def create_repo(self, repo: str, kind: str) -> None:
        repo_id = self.next_repo_id
        self.next_repo_id += 1
        self.run(
            [
                str(self.bin / "monolode"),
                "create-repo",
                repo,
                f"--{kind}",
                "--id",
                str(repo_id),
            ]
        )
        self.repo_ids[repo] = repo_id
        self.repo_kinds[repo] = kind
        if kind == "git" and self.args.mysql:
            # monolode records the git source of truth in its SQLite file only.
            self.mysql(
                f"INSERT INTO {self.args.mysql_database}.git_repositories_source_of_truth "
                f"(repo_id, repo_name, source_of_truth) VALUES ({repo_id}, '{repo}', "
                "'mononoke') ON DUPLICATE KEY UPDATE source_of_truth = 'mononoke'"
            )
        name = "git" if kind == "git" else "slapi"
        if name in self.servers and self.servers[name].proc is not None:
            self.wait_served(name, repo)

    def mysql(self, statement: str) -> None:
        if not self.args.mysql_cli:
            sys.exit("--mysql needs --mysql-cli, a command that runs SQL from stdin")
        proc = subprocess.run(
            shlex.split(self.args.mysql_cli),
            input=statement.encode(),
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
        )
        if proc.returncode != 0:
            raise RuntimeError(f"mysql cli failed: {proc.stdout.decode(errors='replace')}")

    # -- clients ---------------------------------------------------------

    def git_argv(self, *args: str) -> list[str]:
        certs = self.dep / "certs"
        if self.token:
            login = ["-c", f"http.extraHeader=Authorization: Bearer {self.token}"]
        else:
            login = ["-c", f"http.sslCert={certs / 'client0.crt'}",
                     "-c", f"http.sslKey={certs / 'client0.key'}"]
        return [
            *self.git,
            "-c",
            f"http.sslCAInfo={certs / 'root-ca.crt'}",
            *login,
            "-c",
            "user.name=Bench Mark",
            "-c",
            "user.email=bench@example.com",
            "-c",
            "gc.auto=0",
            "-c",
            "advice.detachedHead=false",
            *args,
        ]

    def git_url(self, repo: str) -> str:
        return f"{self.base_url('git')}/repos/git/ro/{repo}.git"

    def write_saplingrc(self, repo: str, cache: str) -> Path:
        certs = self.dep / "certs"
        port = self.servers["slapi"].port()
        bookmark = self.sl_bookmarks.get(repo, "main")
        path = self.work / "client" / f"{repo}-{cache}.saplingrc"
        path.write_text(
            f"[paths]\ndefault = bench:{repo}\n\n"
            f"[remotefilelog]\nreponame = {repo}\n"
            f"cachepath = {self.work / 'client' / ('cache-' + cache)}\n\n"
            f"[schemes]\nbench = mononoke://localhost:{port}/\n\n"
            f"[edenapi]\nurl = https://localhost:{port}/edenapi/\n\n"
            f"[remotenames]\nselectivepulldefault = {bookmark}\nforceto = true\n\n"
            "[push]\nedenapi = true\n\n"
            "[experimental]\nmononokepeer-lazy-connect = true\n"
            "slapi-bookmark-push = true\nedenapi-push-merges = true\n\n"
            "[treemanifest]\npullprefetchrevs =\n\n"
            f"[web]\ncacerts = {certs / 'root-ca.crt'}\n\n"
            "[auth]\nmononoke.prefix = *\nmononoke.schemes = https mononoke\n"
            f"mononoke.cert = {certs / 'client0.crt'}\n"
            f"mononoke.key = {certs / 'client0.key'}\n"
            "mononoke.cn = localhost\nmononoke.priority = 1000\n\n"
            "[commitcloud]\nautomigrate = false\nsupported-url-regex = .*\n\n"
            "[ui]\nusername = Bench Mark <bench@example.com>\n"
        )
        return path

    def sl_clone(self, scenario, op, repo, dest, params):
        """Clone with sl and check that the clone has a commit checked out."""
        row = self.measure(
            scenario, op,
            self.sl_argv(repo, dest, "clone", "-q", f"bench:{repo}", str(dest)),
            params=params,
        )
        at = self.run(
            self.sl_argv(repo, dest, "log", "-r", ".", "-T", "{node}"), cwd=dest, check=False
        ).stdout.decode().strip()
        if len(at) != 40 or set(at) == {"0"}:
            row["exit"] = 1
            row["error"] = f"the clone has no commit checked out ({at[:60]!r})"
            self.save()
            raise RuntimeError(f"{op}: {row['error']}")
        return row

    def sl_argv(self, repo: str, clone: Path, *args: str) -> list[str]:
        """An sl command for `clone`; each clone has its own file cache."""
        config = self.write_saplingrc(repo, clone.name)
        return [*self.sl, "--configfile", str(config), *args]

    # -- measurement -----------------------------------------------------

    def proxy_stats(self, path: str = "/stats") -> dict[str, dict]:
        stats = {}
        for name, url in self.proxies.items():
            try:
                with urllib.request.urlopen(url.rstrip("/") + path, timeout=10) as r:
                    stats[name] = json.loads(r.read())
            except OSError:
                stats[name] = {}
        return stats

    def wait_idle(self, servers: list[Server]) -> float:
        """Wait until the servers stop using CPU; returns the seconds waited."""
        began = time.monotonic()
        quiet = 0
        last = sum(s.cpu_seconds() for s in servers)
        while quiet < 3 and time.monotonic() - began < self.args.settle_timeout:
            time.sleep(0.5)
            now = sum(s.cpu_seconds() for s in servers)
            quiet = quiet + 1 if now - last <= 0.03 else 0
            last = now
        return max(0.0, time.monotonic() - began - 1.5)

    def measure(
        self,
        scenario: str,
        op: str,
        argv: list[str] | None = None,
        cwd: Path | None = None,
        params: dict | None = None,
        settle: bool = True,
        check: bool = True,
        work=None,
    ) -> dict:
        """Run a command, or `work()` (which returns an exit code), and record
        what the servers did meanwhile."""
        servers = [
            s for s in self.servers.values() if s.proc is not None and s.name in self.active
        ]
        for server in servers:
            server.reset_peak_rss()
        cpu0 = {s.name: s.cpu_seconds() for s in servers}
        metrics0 = {s.name: s.metrics() for s in servers}
        offsets = {s.name: s.scuba_offset() for s in servers}
        proxy0 = self.proxy_stats("/reset-peak")
        began = time.monotonic()
        if work is not None:
            returncode, output = work(), b""
        else:
            proc = self.run(argv, cwd=cwd, check=False)
            returncode, output = proc.returncode, proc.stdout
        wall = time.monotonic() - began
        cpu_at_return = sum(s.cpu_seconds() - cpu0[s.name] for s in servers)
        settle_s = self.wait_idle(servers) if settle else 0.0
        row: dict = {
            "scenario": scenario,
            "op": op,
            "params": params or {},
            "wall_s": round(wall, 3),
            "exit": returncode,
            "server_cpu_s": round(cpu_at_return, 2),
            "server_cpu_settled_s": round(
                sum(s.cpu_seconds() - cpu0[s.name] for s in servers), 2
            ),
            "settle_s": round(settle_s, 1),
            "peak_rss_mb": round(max((s.peak_rss_mb() for s in servers), default=0)),
        }
        requests: dict[str, int] = {}
        process: dict[str, float] = {}
        for server in servers:
            for key, value in server.request_counters(offsets[server.name]).items():
                requests[key] = requests.get(key, 0) + value
            after = server.metrics()
            for key, value in after.items():
                delta = value - metrics0[server.name].get(key, 0.0)
                process[key] = process.get(key, 0) + int(delta)
        row["request_counters"] = requests
        row["process_counters"] = process
        proxy1 = self.proxy_stats()
        row["proxies"] = {
            name: {
                "requests": proxy1[name].get("requests", 0)
                - proxy0.get(name, {}).get("requests", 0),
                "connections": proxy1[name].get("connections", 0)
                - proxy0.get(name, {}).get("connections", 0),
                "injected_delay_s": round(
                    proxy1[name].get("injected_delay_s", 0)
                    - proxy0.get(name, {}).get("injected_delay_s", 0),
                    2,
                ),
                "peak_open_connections": proxy1[name].get("peak_open_connections", 0),
            }
            for name in proxy1
            if proxy1[name]
        }
        self.results.append(row)
        log(self.format_row(row))
        self.save()
        if returncode != 0:
            tail = output.decode(errors="replace")[-2000:]
            row["error"] = tail
            if check:
                raise RuntimeError(f"{op} failed:\n{tail}")
        return row

    @staticmethod
    def format_row(row: dict) -> str:
        counters = row.get("process_counters") or {}
        requests = row.get("request_counters") or {}
        proxies = row.get("proxies") or {}
        sql = (
            requests.get("sql_reads_replica", 0)
            + requests.get("sql_reads_master", 0)
            + requests.get("sql_writes", 0)
        )
        text = (
            f"{row['scenario']} {row['op']} {row['params']}: {row['wall_s']} s, "
            f"cpu {row['server_cpu_s']} s (+{row['server_cpu_settled_s'] - row['server_cpu_s']:.2f} "
            f"after), rss {row['peak_rss_mb']} MB, blob get/put/present "
            f"{counters.get('blob_gets', '-')}/{counters.get('blob_puts', '-')}/"
            f"{counters.get('blob_is_present', '-')}, sql {sql}"
        )
        for name, stats in proxies.items():
            text += f", {name} round trips {stats['requests']}"
            if stats.get("peak_open_connections"):
                text += (
                    f" ({stats.get('connections', 0)} new connections, "
                    f"peak {stats['peak_open_connections']})"
                )
        if "bookmark_gets" in counters:
            text += f", bookmark reads {counters['bookmark_gets']}"
        for which in ("bookmarks", "main"):
            gets = counters.get(f"sql_conn_gets.{which}")
            if gets:
                text += (
                    f", {which} db: {gets} connections taken in "
                    f"{counters.get(f'sql_conn_get_ms.{which}', 0)} ms, "
                    f"{counters.get(f'sql_queries.{which}', 0)} queries in "
                    f"{counters.get(f'sql_query_ms.{which}', 0)} ms"
                )
        if counters.get("sql_errors"):
            by_query = ", ".join(
                f"{key.split('.', 1)[1]} {value}"
                for key, value in sorted(counters.items())
                if key.startswith("sql_errors.") and value
            )
            text += f", failed queries {counters['sql_errors']} ({by_query})"
        if counters.get("sql_retried") or counters.get("sql_conflicts"):
            text += (
                f", retried query attempts {counters.get('sql_retried', 0)}, "
                f"lost races {counters.get('sql_conflicts', 0)}"
            )
        if counters.get("store_puts") or counters.get("store_gets"):
            puts, gets = counters.get("store_puts", 0), counters.get("store_gets", 0)
            text += (
                f", object store: {puts} writes of {counters.get('store_put_ms', 0) / max(puts, 1):.0f} ms, "
                f"{gets} reads of {counters.get('store_get_ms', 0) / max(gets, 1):.0f} ms, "
                f"waits for a slot {counters.get('store_slot_wait_ms', 0) / max(puts + gets, 1):.0f} ms each, "
                f"{counters.get('store_retries', 0)} retries"
            )
        return text

    def save(self) -> None:
        if self.args.out:
            Path(self.args.out).write_text(json.dumps(self.results, indent=1))

    def visible_after(self, repo: str, head: str, branch: str = "main") -> float:
        """Seconds until the server advertises the pushed head, as the branch and as HEAD."""
        began = time.monotonic()
        while time.monotonic() - began < self.args.settle_timeout:
            out = self.run(
                self.git_argv("ls-remote", self.git_url(repo), "HEAD", f"refs/heads/{branch}"),
                check=False,
            ).stdout.decode()
            refs = dict(line.split("\t")[::-1] for line in out.splitlines() if "\t" in line)
            if refs.get("HEAD") == head and refs.get(f"refs/heads/{branch}") == head:
                return time.monotonic() - began
            time.sleep(0.2)
        return float("nan")

    # -- git scenarios ---------------------------------------------------

    def corpus(self, name: str, seed: str) -> Corpus:
        return Corpus(self.git, self.work / "corpus" / f"{name}.git", seed)

    def push(self, scenario, op, corpus, repo, rev="refs/heads/main", params=None, **kw):
        row = self.measure(
            scenario,
            op,
            self.git_argv(
                "-C", str(corpus.repo), "push", "--quiet", self.git_url(repo),
                f"{rev}:refs/heads/main",
            ),
            params=params,
            **kw,
        )
        return row

    def clone(self, scenario, op, repo, head, *flags, params=None):
        """Clone and check that the clone is at `head`. A clone that fails is
        recorded as failed and the scenario goes on."""
        dest = self.work / "clones" / f"{repo}-{op}-{len(self.results)}"
        row = self.measure(
            scenario,
            op,
            self.git_argv("clone", "--quiet", *flags, self.git_url(repo), str(dest)),
            params=params,
            check=False,
        )
        got = self.run(self.git_argv("-C", str(dest), "rev-parse", "HEAD"), check=False)
        got = got.stdout.decode().strip()
        if row["exit"] == 0 and got != head:
            row["exit"] = 1
            row["error"] = f"the clone is at {got[:60]!r}, not at {head}"
        if row["exit"] != 0:
            self.failed = True
            log(f"{op} FAILED: {row['error'][-300:]}")
            self.save()
        return row, dest

    def clone_set(self, scenario, repo, head, params, label="", restart=False):
        """A full, a shallow and a blobless clone; with `restart`, each from a
        server that has just started."""
        for op, flags in (
            ("clone", []),
            ("clone-depth1", ["--depth=1"]),
            ("clone-blobless", ["--filter=blob:none"]),
        ):
            if restart:
                self.restart_git(repo, head)
            self.clone(scenario, f"{op}{label}", repo, head, *flags, params=params)

    def restart_git(self, repo: str, head: str) -> None:
        """Restart the git server and wait until it advertises `head`."""
        started = self.restart("git")
        visible = self.visible_after(repo, head)
        log(f"git server restarted in {started:.1f} s, refs current {visible:.1f} s later")

    def scenario_git_push_ladder(self) -> None:
        scenario = "git-push-ladder"
        for commits in self.args.push_sizes:
            repo = f"ladder{commits}"
            self.create_repo(repo, "git")
            corpus = self.corpus(repo, f"ladder-{commits}")
            corpus.initial(self.args.files)
            base = {"files": self.args.files}
            self.push(scenario, "push-initial", corpus, repo, params=base)
            corpus.edits_history(commits)
            params = {"commits": commits, **base}
            row = self.push(scenario, "push", corpus, repo, params=params)
            row["visible_after_s"] = round(self.visible_after(repo, corpus.head()), 2)
            self.clone_set(scenario, repo, corpus.head(), params)
            if self.args.cold_clones:
                self.clone_set(scenario, repo, corpus.head(), params, label="-cold", restart=True)

    def scenario_git_push_split(self) -> None:
        scenario = "git-push-split"
        total = self.args.split_total
        for pushes in self.args.split_counts:
            repo = f"split{pushes}"
            self.create_repo(repo, "git")
            corpus = self.corpus(repo, "split")
            corpus.initial(self.args.files)
            self.push(scenario, "push-initial", corpus, repo, params={"pushes": pushes})
            corpus.edits_history(total)
            revs = corpus._git("rev-list", "--reverse", "refs/heads/main").split()[1:]
            step = total // pushes
            before = len(self.results)
            for i in range(pushes):
                self.push(
                    scenario,
                    "push-part",
                    corpus,
                    repo,
                    rev=revs[(i + 1) * step - 1],
                    params={"pushes": pushes, "commits": step},
                )
            parts = self.results[before:]
            summary = {
                "scenario": scenario,
                "op": "push-total",
                "params": {"commits": total, "pushes": pushes},
                "wall_s": round(sum(r["wall_s"] for r in parts), 2),
                "exit": max(r["exit"] for r in parts),
                "server_cpu_s": round(sum(r["server_cpu_s"] for r in parts), 2),
                "server_cpu_settled_s": round(
                    sum(r["server_cpu_settled_s"] for r in parts), 2
                ),
                "settle_s": round(sum(r["settle_s"] for r in parts), 1),
                "peak_rss_mb": max(r["peak_rss_mb"] for r in parts),
                "request_counters": sum_dicts(r["request_counters"] for r in parts),
                "process_counters": sum_dicts(r["process_counters"] for r in parts),
                "proxies": {
                    name: sum_dicts(r["proxies"].get(name, {}) for r in parts)
                    for name in self.proxies
                },
            }
            del self.results[before:]
            self.results.append(summary)
            log(self.format_row(summary))
            self.save()

    def scenario_git_push_shapes(self) -> None:
        scenario = "git-push-shapes"
        repo = "shapes"
        self.create_repo(repo, "git")
        corpus = self.corpus(repo, "shapes")
        files = max(self.args.files, self.args.many_files * 2)
        corpus.initial(files)
        self.push(scenario, "push-initial", corpus, repo, params={"files": files})
        corpus.touch_many(self.args.many_files)
        self.push(
            scenario, "push-many-files", corpus, repo,
            params={"commits": 1, "files_changed": self.args.many_files},
        )
        corpus.wide_dir(self.args.wide_entries)
        self.push(
            scenario, "push-wide-dir-add", corpus, repo,
            params={"commits": 1, "entries": self.args.wide_entries},
        )
        corpus.edit_in_dir("wide", 7)
        self.push(
            scenario, "push-wide-dir-edit", corpus, repo,
            params={"commits": 1, "entries": self.args.wide_entries},
        )
        for i in range(10):
            corpus.edit_in_dir("wide", 100 + i)
        self.push(
            scenario, "push-wide-dir-edit", corpus, repo,
            params={"commits": 10, "entries": self.args.wide_entries},
        )
        size = self.args.large_file_mb << 20
        corpus.large_file(size)
        self.push(
            scenario, "push-large-file", corpus, repo,
            params={"commits": 1, "file_mb": self.args.large_file_mb},
        )
        self.visible_after(repo, corpus.head())
        self.clone_set(scenario, repo, corpus.head(), {"after": "shapes"})

    def scenario_git_concurrent(self) -> None:
        """Several clients at once: clones of one repository, pushes to several."""
        scenario = "git-concurrent"
        n = self.args.clients
        repo = "shared"
        self.create_repo(repo, "git")
        corpus = self.corpus(repo, "shared")
        corpus.initial(self.args.files)
        corpus.edits_history(self.args.concurrent_commits)
        self.push(scenario, "push-setup", corpus, repo,
                  params={"commits": self.args.concurrent_commits})
        head = corpus.head()
        self.visible_after(repo, head)
        clones = self.work / "clones"

        def together(commands: list[list[str]]) -> list[str]:
            script = " & ".join(shlex.join(c) for c in commands) + " & wait"
            return ["sh", "-c", script]

        for op, flags in (("clone", []), ("clone-depth1", ["--depth=1"])):
            for round_ in ("first", "again"):
                dests = [clones / f"{repo}-{op}-{round_}-{i}" for i in range(n)]
                self.measure(
                    scenario, f"{op}-x{n}",
                    together([
                        self.git_argv("clone", "--quiet", *flags, self.git_url(repo), str(d))
                        for d in dests
                    ]),
                    params={"clients": n, "round": round_,
                            "commits": self.args.concurrent_commits},
                )
                row = self.results[-1]
                bad = [
                    d.name for d in dests
                    if self.run(self.git_argv("-C", str(d), "rev-parse", "HEAD"), check=False)
                    .stdout.decode().strip() != head
                ]
                if bad:
                    row["exit"] = 1
                    row["error"] = f"clones not at {head}: {bad}"
                    self.save()
        # Pushes: one repository per client, the same stack size each.
        corpora = []
        for i in range(n):
            name = f"client{i}"
            self.create_repo(name, "git")
            c = self.corpus(name, f"client{i}")
            c.initial(self.args.files)
            corpora.append((name, c))
        self.measure(
            scenario, f"push-initial-x{n}",
            together([
                self.git_argv("-C", str(c.repo), "push", "--quiet", self.git_url(name),
                              "refs/heads/main:refs/heads/main")
                for name, c in corpora
            ]),
            params={"clients": n, "files": self.args.files},
        )
        for name, c in corpora:
            c.edits_history(self.args.concurrent_push_commits)
        self.measure(
            scenario, f"push-x{n}",
            together([
                self.git_argv("-C", str(c.repo), "push", "--quiet", self.git_url(name),
                              "refs/heads/main:refs/heads/main")
                for name, c in corpora
            ]),
            params={"clients": n, "commits": self.args.concurrent_push_commits},
        )

    def scenario_git_push_stream(self) -> None:
        """Clients that each push small commits to a branch of their own in
        one repository, one push after the other, for --stream-seconds."""
        scenario = "git-push-stream"
        a = self.args
        n = a.clients
        repo = "stream"
        self.create_repo(repo, "git")
        corpus = self.corpus(repo, "stream")
        corpus.initial(a.files)
        self.push(scenario, "push-initial", corpus, repo, params={"files": a.files})
        pushes: list[dict] = []
        heads: dict[int, str] = {}

        def client(i: int, deadline: float) -> None:
            clone = self.work / "clones" / f"stream-client{i}"
            self.run(self.git_argv("init", "--quiet", "-b", "main", str(clone)))
            seq = 0
            while time.monotonic() < deadline:
                seq += 1
                for f in range(a.stream_files):
                    (clone / f"f{f}-{seq % 50}.txt").write_text(
                        f"client {i} push {seq} file {f} {time.time_ns()}\n"
                    )
                self.run(self.git_argv("-C", str(clone), "add", "-A"))
                self.run(self.git_argv("-C", str(clone), "commit", "--quiet", "-m",
                                       f"client {i} push {seq}"))
                at = time.time()
                began = time.monotonic()
                proc = self.run(
                    self.git_argv("-C", str(clone), "push", "--quiet", self.git_url(repo),
                                  f"HEAD:refs/heads/client{i}"),
                    check=False,
                )
                pushes.append({
                    "client": i, "seq": seq, "at": round(at, 3),
                    "seconds": round(time.monotonic() - began, 3), "exit": proc.returncode,
                })
                if proc.returncode != 0:
                    time.sleep(1)
            head = self.run(self.git_argv("-C", str(clone), "rev-parse", "HEAD"))
            heads[i] = head.stdout.decode().strip()

        def work() -> int:
            deadline = time.monotonic() + a.stream_seconds
            threads = [threading.Thread(target=client, args=(i, deadline)) for i in range(n)]
            for thread in threads:
                thread.start()
            for thread in threads:
                thread.join()
            return 0 if pushes and all(p["exit"] == 0 for p in pushes) else 1

        row = self.measure(
            scenario, f"stream-x{n}", work=work, check=False,
            params={"clients": n, "seconds": a.stream_seconds, "files_per_push": a.stream_files},
        )
        times = sorted(p["seconds"] for p in pushes)
        if times:
            row["pushes"] = len(times)
            row["failed_pushes"] = sum(1 for p in pushes if p["exit"] != 0)
            row["push_p50_s"] = times[len(times) // 2]
            row["push_p90_s"] = times[int(len(times) * 0.9)]
            row["push_max_s"] = times[-1]
            row["slow_pushes"] = [p for p in pushes if p["seconds"] >= a.stream_slow_seconds]
            log(
                f"{scenario}: {len(times)} pushes, {row['failed_pushes']} failed, "
                f"p50 {row['push_p50_s']} s, p90 {row['push_p90_s']} s, max {row['push_max_s']} s, "
                f"{len(row['slow_pushes'])} of {a.stream_slow_seconds} s or more"
            )
        # Every client's last push is what its branch is at.
        out = self.run(self.git_argv("ls-remote", self.git_url(repo)), check=False).stdout.decode()
        refs = dict(line.split("\t")[::-1] for line in out.splitlines() if "\t" in line)
        wrong = [i for i, head in heads.items() if refs.get(f"refs/heads/client{i}") != head]
        if wrong or len(heads) != n:
            row["exit"] = 1
            row["error"] = f"branches not at their client's head: {wrong}"
            self.failed = True
        self.save()

    def gitimport(self, scenario: str, corpus: Corpus, repo: str, params: dict) -> dict:
        """Import a git repository directly into the blobstore and metadata."""
        argv = [
            str(self.bin / "gitimport"),
            *self.common_args(),
            # The deployment lists the servers and COMMAND, not this tool.
            "--service",
            "COMMAND",
            *self.cache_args(),
            "--repo-name",
            repo,
            "--generate-bookmarks",
            "--bypass-readonly",
            "--concurrency",
            str(self.args.import_concurrency),
            "--git-command-path",
            shutil.which(self.git[0]) or self.git[0],
            *self.args.gitimport_arg,
            str(corpus.repo),
            "full-repo",
        ]
        if self.args.taskset:
            argv = ["taskset", "-c", self.args.taskset, *argv]
        began = time.monotonic()
        proxy0 = self.proxy_stats()
        proc = subprocess.Popen(
            argv,
            env=self.server_env(),
            stdin=subprocess.DEVNULL,
            stdout=open(self.work / "logs" / f"gitimport-{repo}.log", "ab"),
            stderr=subprocess.STDOUT,
        )
        _, status, usage = os.wait4(proc.pid, 0)
        proc.returncode = os.waitstatus_to_exitcode(status)
        proxy1 = self.proxy_stats()
        row = {
            "scenario": scenario,
            "op": "gitimport",
            "params": params,
            "wall_s": round(time.monotonic() - began, 2),
            "exit": proc.returncode,
            "server_cpu_s": round(usage.ru_utime + usage.ru_stime, 2),
            "server_cpu_settled_s": round(usage.ru_utime + usage.ru_stime, 2),
            "settle_s": 0.0,
            "peak_rss_mb": round(usage.ru_maxrss / 1024),
            "request_counters": {},
            "process_counters": {},
            "proxies": {
                name: {
                    "requests": proxy1[name].get("requests", 0)
                    - proxy0.get(name, {}).get("requests", 0)
                }
                for name in proxy1
                if proxy1[name]
            },
        }
        self.results.append(row)
        log(self.format_row(row))
        self.save()
        if proc.returncode != 0:
            raise RuntimeError(f"gitimport failed, see logs/gitimport-{repo}.log")
        return row

    def scenario_git_large(self) -> None:
        scenario = "git-large"
        repo = "large"
        a = self.args
        params = {"commits": a.large_commits, "files": a.large_files}
        self.create_repo(repo, "git")
        corpus = self.corpus(repo, "large")
        log(f"generating {a.large_commits} commits over {a.large_files} files")
        corpus.initial(a.large_files)
        corpus.edits_history(a.large_commits)
        corpus.repack()
        params.update(corpus.stats())
        self.gitimport(scenario, corpus, repo, params)
        head = corpus.head()
        for temperature in ("cold", "warm"):
            label = f"-{temperature}"
            if temperature == "cold":
                self.restart_git(repo, head)
            self.clone(scenario, f"clone{label}", repo, head, params=params)
            if temperature == "cold":
                self.restart_git(repo, head)
            self.clone(scenario, f"clone-depth1{label}", repo, head, "--depth=1", params=params)
            if temperature == "cold":
                self.restart_git(repo, head)
            self.clone(
                scenario, f"clone-blobless{label}", repo, head, "--filter=blob:none",
                params=params,
            )
        # Incremental fetch: new commits arrive by push, then old clones fetch them.
        _, full = self.clone(scenario, "clone-warm", repo, head, params=params)
        _, shallow = self.clone(
            scenario, "clone-depth1-warm", repo, head, "--depth=1", params=params
        )
        corpus.edits_history(a.fetch_commits)
        row = self.push(
            scenario, "push", corpus, repo,
            params={"commits": a.fetch_commits, **params},
        )
        row["visible_after_s"] = round(self.visible_after(repo, corpus.head()), 2)
        fetch = {"new_commits": a.fetch_commits, **params}
        self.measure(
            scenario, "fetch", self.git_argv("-C", str(full), "fetch", "--quiet", "origin"),
            params=fetch,
        )
        self.measure(
            scenario, "fetch-depth1",
            self.git_argv("-C", str(shallow), "fetch", "--quiet", "--depth=1", "origin"),
            params=fetch,
        )
        self.restart_git(repo, corpus.head())
        self.clone(scenario, "clone-cold", repo, corpus.head(), params=fetch)

    # -- sl scenarios ----------------------------------------------------

    def sl_commit_edits(self, repo: str, clone: Path, commits: int, seed: int) -> None:
        import random

        rng = random.Random(seed)
        files = sorted(p for p in clone.rglob("*.txt"))
        for i in range(commits):
            for path in rng.sample(files, min(3, len(files))):
                with open(path, "a") as f:
                    f.write(f"edit {seed} {i} {rng.random()}\n")
            self.run(self.sl_argv(repo, clone, "commit", "-q", "-m", f"edit {seed}-{i}"), cwd=clone)

    def scenario_sl(self) -> None:
        scenario = "sl"
        repo = "slrepo"
        self.create_repo(repo, "hg")
        clone = self.work / "clones" / "sl-main"
        self.run(self.sl_argv(repo, clone, "clone", "-q", f"bench:{repo}", str(clone)))
        # Seed content with the same layout as the git corpus.
        from corpus import FILES_PER_DIR
        import math

        files = self.args.sl_files
        leaves = max(1, math.ceil(files / FILES_PER_DIR))
        tops = max(1, math.ceil(math.sqrt(leaves)))
        for i in range(files):
            leaf = i // FILES_PER_DIR
            path = clone / f"d{leaf % tops:03d}" / f"s{leaf // tops:03d}" / f"f{i % FILES_PER_DIR:02d}.txt"
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text("".join(f"line {i} {j}\n" for j in range(40)))
        self.run(self.sl_argv(repo, clone, "commit", "-q", "-A", "-m", "initial"), cwd=clone)
        self.measure(
            scenario, "sl-push-initial",
            self.sl_argv(repo, clone, "push", "-q", "--to", "main", "--create"),
            cwd=clone, params={"files": files},
        )
        for n, commits in enumerate(self.args.sl_stack_sizes):
            self.sl_commit_edits(repo, clone, commits, seed=n)
            self.measure(
                scenario, "sl-push",
                self.sl_argv(repo, clone, "push", "-q", "--to", "main"),
                cwd=clone, params={"commits": commits, "files": files},
            )
        total = sum(self.args.sl_stack_sizes) + 1
        params = {"commits": total, "files": files}
        second = self.work / "clones" / "sl-second"
        self.restart("slapi")
        self.sl_clone(scenario, "sl-clone-cold", repo, second, params)
        third = self.work / "clones" / "sl-third"
        self.sl_clone(scenario, "sl-clone-warm", repo, third, params)
        self.sl_commit_edits(repo, clone, self.args.sl_pull_commits, seed=99)
        self.measure(
            scenario, "sl-push",
            self.sl_argv(repo, clone, "push", "-q", "--to", "main"),
            cwd=clone, params={"commits": self.args.sl_pull_commits, "files": files},
        )
        self.measure(
            scenario, "sl-pull",
            self.sl_argv(repo, second, "pull", "-q"),
            cwd=second, params={"new_commits": self.args.sl_pull_commits, **params},
        )
        self.measure(
            scenario, "sl-goto",
            self.sl_argv(repo, second, "goto", "-q", "main"),
            cwd=second, params={"new_commits": self.args.sl_pull_commits, **params},
        )

    def scenario_sl_large(self) -> None:
        scenario = "sl-large"
        repo = "sllarge"
        a = self.args
        params = {"commits": a.large_commits, "files": a.large_files}
        self.create_repo(repo, "hg")
        corpus = self.corpus(repo, "large")
        log(f"generating {a.large_commits} commits over {a.large_files} files")
        corpus.initial(a.large_files)
        corpus.edits_history(a.large_commits)
        corpus.repack()
        # gitimport names the bookmark after the git ref.
        self.sl_bookmarks[repo] = "heads/main"
        self.gitimport(scenario, corpus, repo, params)
        self.restart("slapi")
        first = self.work / "clones" / "sllarge-cold"
        self.sl_clone(scenario, "sl-clone-cold", repo, first, params)
        second = self.work / "clones" / "sllarge-warm"
        self.sl_clone(scenario, "sl-clone-warm", repo, second, params)
        self.sl_commit_edits(repo, first, a.sl_pull_commits, seed=7)
        self.measure(
            scenario, "sl-push",
            self.sl_argv(repo, first, "push", "-q", "--to", "heads/main"),
            cwd=first, params={"commits": a.sl_pull_commits, **params},
        )
        self.measure(
            scenario, "sl-pull", self.sl_argv(repo, second, "pull", "-q"),
            cwd=second, params={"new_commits": a.sl_pull_commits, **params},
        )

    def scenario_idle(self) -> None:
        """What the servers do with nobody connected, for a minute."""
        if not self.repo_kinds:
            self.create_repo("idle", "git")
        self.measure("idle", "idle-60s", ["sleep", "60"], settle=False)

    def scenario_hold(self) -> None:
        """Keep the servers up for experiments by hand: `hold.json` in the
        work directory has what a client needs; remove it to go on."""
        repo = "hold"
        self.create_repo(repo, "git")
        hold = self.work / "hold.json"
        hold.write_text(json.dumps({
            "git": self.git_argv(),
            "url": self.git_url(repo),
            "env": self.tool_env(),
            "pids": {name: server.pid for name, server in self.servers.items()},
        }, indent=1))
        deadline = time.monotonic() + self.args.hold_seconds
        while hold.exists() and time.monotonic() < deadline:
            time.sleep(1)

    SCENARIOS = {
        "git-push-ladder": (scenario_git_push_ladder, ("git",)),
        "git-push-split": (scenario_git_push_split, ("git",)),
        "git-push-shapes": (scenario_git_push_shapes, ("git",)),
        "git-large": (scenario_git_large, ("git",)),
        "git-concurrent": (scenario_git_concurrent, ("git",)),
        "git-push-stream": (scenario_git_push_stream, ("git",)),
        "sl": (scenario_sl, ("slapi",)),
        "sl-large": (scenario_sl_large, ("slapi",)),
        "idle": (scenario_idle, ("git", "slapi")),
        "hold": (scenario_hold, ("git",)),
    }


def sum_dicts(dicts) -> dict:
    total: dict = {}
    for d in dicts:
        for key, value in d.items():
            total[key] = total.get(key, 0) + value
    return total


def markdown(results: list[dict]) -> str:
    lines = [
        "| scenario | operation | parameters | wall s | server CPU s (settled) | peak RSS MB "
        "| blob get / put / present | SQL read / write | round trips |",
        "|---|---|---|---|---|---|---|---|---|",
    ]
    for row in results:
        process = row.get("process_counters") or {}
        requests = row.get("request_counters") or {}
        blobs = "/".join(
            str(process.get(k, requests.get(k, "-")))
            for k in ("blob_gets", "blob_puts", "blob_is_present")
        )
        reads = requests.get("sql_reads_replica", 0) + requests.get("sql_reads_master", 0)
        sql = f"{reads}/{requests.get('sql_writes', 0)}" if requests else "-"
        trips = ", ".join(
            f"{name} {stats.get('requests', 0)}" for name, stats in (row.get("proxies") or {}).items()
        )
        params = ", ".join(f"{k}={v}" for k, v in row["params"].items())
        extra = f" (visible after {row['visible_after_s']} s)" if "visible_after_s" in row else ""
        lines.append(
            f"| {row['scenario']} | {row['op']} | {params} | {row['wall_s']}{extra} | "
            f"{row['server_cpu_s']} ({row['server_cpu_settled_s']}) | {row['peak_rss_mb']} | "
            f"{blobs} | {sql} | {trips or '-'} |"
        )
    return "\n".join(lines)


def int_list(text: str) -> list[int]:
    return [int(x) for x in text.split(",") if x]


def parse_args() -> argparse.Namespace:
    p = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    p.add_argument("--bin-dir", required=True, help="directory with the server binaries")
    p.add_argument("--work-dir", required=True, help="fresh directory outside any repository")
    p.add_argument("--out", help="write results as JSON here (rewritten after every operation)")
    p.add_argument("--scenario", action="append", default=[], choices=sorted(Bench.SCENARIOS))
    p.add_argument("--git", default="git", help="git command")
    p.add_argument("--sl", default="sl", help="sl command")
    p.add_argument("--certs-dir", default=str(MONONOKE / "tests/integration/certs"))
    p.add_argument(
        "--knobs",
        default=str(MONONOKE / "common/mononoke_macros/test_just_knobs/just_knobs.json"),
        help="JustKnobs file the servers load",
    )
    p.add_argument("--knob", action="append", default=[], metavar="NAME=VALUE")
    g = p.add_argument_group("metadata in MySQL (default: SQLite in the work directory)")
    g.add_argument("--mysql", metavar="HOST:PORT", help="as the servers reach it")
    g.add_argument("--mysql-database", default="mononoke_bench")
    g.add_argument("--mysql-bookmarks-database", default="mononoke_bench_bookmarks")
    g.add_argument("--mysql-user-file")
    g.add_argument("--mysql-password-file")
    g.add_argument("--mysql-cli", help="command that runs SQL from stdin with rights to insert")
    g = p.add_argument_group("blobs in an object store (default: files in the work directory)")
    g.add_argument("--blobstore-url", help="gs://, s3:// or file:// URL")
    g.add_argument("--blobstore-endpoint")
    g.add_argument("--blobstore-region")
    g.add_argument("--blobstore-anonymous", action="store_true")
    g.add_argument("--blobstore", choices=("files", "sqlite"), default="files")
    g.add_argument(
        "--blobstore-option", action="append", default=[], metavar="KEY=JSON",
        help="further setting of the object store, e.g. num_concurrent_operations=400",
    )
    g = p.add_argument_group("servers")
    g.add_argument("--cache-mode", default="disabled")
    g.add_argument("--cache-size-gb", type=float)
    g.add_argument("--runtime-threads", type=int)
    g.add_argument("--taskset", metavar="CPUS", help="pin the servers to these CPUs")
    g.add_argument("--disable-bookmark-cache-warming", action="store_true")
    g.add_argument(
        "--token-login", action="store_true",
        help="clients log in with a token instead of a client certificate (git scenarios)",
    )
    g.add_argument(
        "--preset-option", action="append", default=[], metavar="PRESET:KEY=JSON",
        help="repo config of the git or hg repositories, e.g. "
        "git:pushrebase.casefolding_check=false",
    )
    g.add_argument(
        "--cold-clones", action="store_true",
        help="git-push-ladder: clone again, each time after a restart of the server",
    )
    g.add_argument("--server-arg", action="append", default=[])
    g.add_argument("--git-server-arg", action="append", default=[])
    g.add_argument("--slapi-arg", action="append", default=[])
    g.add_argument("--gitimport-arg", action="append", default=[])
    g.add_argument("--env", action="append", default=[], metavar="NAME=VALUE")
    g.add_argument("--repo-id-base", type=int, default=1)
    g.add_argument("--start-timeout", type=float, default=300)
    g.add_argument("--settle-timeout", type=float, default=900)
    g.add_argument(
        "--proxy-control", action="append", default=[], metavar="NAME=URL",
        help="control URL of a latency_proxy.py, to count round trips per operation",
    )
    g = p.add_argument_group("sizes")
    g.add_argument("--files", type=int, default=1000, help="files in the small repositories")
    g.add_argument("--push-sizes", type=int_list, default=[10, 100, 300, 1000, 3000])
    g.add_argument("--split-total", type=int, default=1000)
    g.add_argument("--split-counts", type=int_list, default=[1, 10, 100])
    g.add_argument("--many-files", type=int, default=5000)
    g.add_argument("--wide-entries", type=int, default=20000)
    g.add_argument("--large-file-mb", type=int, default=100)
    g.add_argument("--large-commits", type=int, default=50000)
    g.add_argument("--large-files", type=int, default=100000)
    g.add_argument("--fetch-commits", type=int, default=100)
    g.add_argument(
        "--clients", type=int, default=16,
        help="clients at once in git-concurrent and git-push-stream",
    )
    g.add_argument("--hold-seconds", type=float, default=3600)
    g.add_argument(
        "--idle-repos", type=int, default=0,
        help="further empty git repositories the servers load besides the ones under test",
    )
    g.add_argument("--stream-seconds", type=float, default=120)
    g.add_argument("--stream-files", type=int, default=3, help="files changed per push")
    g.add_argument(
        "--stream-slow-seconds", type=float, default=5,
        help="pushes at least this slow are listed with their time",
    )
    g.add_argument("--concurrent-commits", type=int, default=300)
    g.add_argument("--concurrent-push-commits", type=int, default=10)
    g.add_argument("--import-concurrency", type=int, default=20)
    g.add_argument("--sl-files", type=int, default=1000)
    g.add_argument("--sl-stack-sizes", type=int_list, default=[1, 10, 100])
    g.add_argument("--sl-pull-commits", type=int, default=20)
    return p.parse_args()


def main() -> None:
    args = parse_args()
    if not args.scenario:
        sys.exit("name at least one --scenario")
    bench = Bench(args)
    bench.init()
    needed = sorted({s for name in args.scenario for s in Bench.SCENARIOS[name][1]})
    failed = False
    try:
        for name in needed:
            took = bench.start(name, wait_repos=False)
            log(f"{name} server up in {took:.1f} s")
        if args.idle_repos:
            # A deployment with more repositories than the ones under test.
            for i in range(args.idle_repos):
                bench.create_repo(f"idle{i}", "git")
            for name in needed:
                bench.restart(name)
        for name in args.scenario:
            log(f"scenario {name}")
            bench.active = Bench.SCENARIOS[name][1]
            try:
                Bench.SCENARIOS[name][0](bench)
            except Exception as e:  # keep the rows measured so far
                failed = True
                log(f"scenario {name} failed: {e}")
    finally:
        bench.stop_all()
        bench.save()
    print(markdown(bench.results))
    sys.exit(1 if failed or bench.failed else 0)


if __name__ == "__main__":
    main()
