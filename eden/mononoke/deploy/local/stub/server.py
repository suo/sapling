#!/usr/bin/env python3
# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""
A stand-in for the Mononoke binaries, to exercise the deployment (image,
chart, probes, secrets, shutdown) before the real ones are built. It is not
a source control server.

Installed under the names mononoke, git_server, lfs_server, admin,
gitimport and walker, it accepts the flags the chart passes to that program
and refuses any other, checks that everything those flags name is present
and loads (the config bundle, the knob and ACL files, the TLS files), and
then:

* as a server, answers GET /health_check as the real one does, without
  credentials, over TLS, requiring a client certificate unless told not to;
  on SIGTERM it keeps serving for the grace period, then exits; with
  --metrics-host-port it also serves /healthz, /readyz and a token /metrics
  there;
* as admin, `list-repos` prints the repos of the deployment, and
  `bootstrap-repo` the Git repos it would prepare.
"""

import argparse
import http.server
import json
import os
import signal
import ssl
import sys
import threading
import time

SERVICES = {"COMMAND": 1, "SLAPI_SERVER": 2, "GIT_SERVER": 4, "LFS_SERVER": 5, "GITIMPORT": 24}
DEFAULT_SERVICE = {
    "mononoke": "SLAPI_SERVER",
    "git_server": "GIT_SERVER",
    "lfs_server": "LFS_SERVER",
    "admin": "COMMAND",
    "gitimport": "GITIMPORT",
    "walker": "COMMAND",
}
SIDE_FILES = (
    "scm/mononoke/redaction/redaction_sets",
    "scm/mononoke/observability/observability_config",
    "scm/mononoke/repos/commitsyncmaps/all",
    "scm/mononoke/repos/commitsyncmaps/current",
)


def log(message):
    print(f"[stub {os.path.basename(sys.argv[0])}] {message}", file=sys.stderr, flush=True)


def parse_args(program, argv):
    parser = argparse.ArgumentParser(prog=program, allow_abbrev=False)
    parser.add_argument("--config", required=True)
    parser.add_argument("--deployment", required=True)
    parser.add_argument("--service", choices=sorted(SERVICES))
    parser.add_argument("--local-configerator-path", required=True)
    parser.add_argument("--just-knobs-config-path", required=True)
    parser.add_argument("--acl-file", required=True)
    parser.add_argument("--cache-mode", required=True, choices=["disabled", "local-only"])
    parser.add_argument("--cache-size-gb", type=float)
    parser.add_argument("--runtime-threads", type=int)
    parser.add_argument("--log-level", choices=["TRACE", "DEBUG", "INFO", "WARN", "ERROR"])
    parser.add_argument("--log-format", choices=["glog", "json"])
    parser.add_argument("--scuba-log-file")
    parser.add_argument("--metrics-host-port")
    parser.add_argument("--metrics-max-series", type=int)
    if program in ("mononoke", "git_server", "lfs_server"):
        parser.add_argument("--tls-certificate", required=True)
        parser.add_argument("--tls-private-key", required=True)
        parser.add_argument("--tls-ca", required=True)
        parser.add_argument("--tls-ticket-seeds")
        parser.add_argument("--disable-mtls", action="store_true")
        parser.add_argument("--auth-token-file")
        parser.add_argument("--auth-oidc-config")
        parser.add_argument("--auth-realm")
        parser.add_argument("--auth-behind-tls-proxy", action="store_true")
        parser.add_argument("--auth-failed-login-limit", type=int)
        parser.add_argument("--auth-reload-grace-secs", type=int)
        parser.add_argument("--shutdown-grace-period", type=int, default=0)
        parser.add_argument("--shutdown-timeout", type=int, default=10)
    if program in ("mononoke", "git_server"):
        parser.add_argument("--disable-bookmark-cache-warming", action="store_true")
    if program == "mononoke":
        parser.add_argument("--listening-host-port", required=True)
    elif program in ("git_server", "lfs_server"):
        parser.add_argument("--listen-host", default="127.0.0.1")
        parser.add_argument("--listen-port", default="8001")
    if program == "lfs_server":
        parser.add_argument("--dont-require-client-info", action="store_true")
        parser.add_argument("--max-upload-size", type=int)
        parser.add_argument("--live-config")
        parser.add_argument("--enforce-acl-check", action="store_true")
        parser.add_argument("self_urls", nargs="*")
    if program == "admin":
        parser.add_argument("command", choices=["list-repos", "bootstrap-repo"])
        parser.add_argument("-R", "--repo-name")
        parser.add_argument("--all-repos", action="store_true")
        parser.add_argument("--default-branch")
        parser.add_argument("--check", action="store_true")
    args = parser.parse_args(argv)
    if getattr(args, "auth_behind_tls_proxy", False) and not (
        args.auth_token_file or args.auth_oidc_config
    ):
        parser.error("--auth-behind-tls-proxy needs token login")
    return args


def load_json(path):
    with open(path) as f:
        return json.load(f)


def load_bundle(args, program):
    """What a server reads at startup. Raises if any of it is missing."""
    deployment = load_json(os.path.join(args.config, "deployments", args.deployment + ".json"))
    service = args.service or DEFAULT_SERVICE[program]
    number = str(SERVICES[service])
    if number not in deployment["services"]:
        raise SystemExit(f"The deployment has no service {service}")
    repos = []
    for repo in deployment["repos"]:
        spec = load_json(os.path.join(args.config, "repos", repo["spec_path"] + ".json"))
        if spec["repo_id"] != repo["repo_id"]:
            raise SystemExit(f"spec of {repo['repo_name']} has another repo id")
        if repo.get("enabled", True):
            git = spec["default_commit_identity_scheme"] == 2
            repos.append((repo["repo_id"], repo["repo_name"], git))
    knobs = load_json(os.path.join(args.local_configerator_path, args.just_knobs_config_path))
    for path in SIDE_FILES + ((args.live_config,) if getattr(args, "live_config", None) else ()):
        load_json(os.path.join(args.local_configerator_path, path))
    acls = load_json(args.acl_file)
    for path in (getattr(args, "auth_token_file", None), getattr(args, "auth_oidc_config", None)):
        if path:
            load_json(path)
    log(
        f"loaded deployment {args.deployment} as {service}: {len(repos)} repos, "
        f"{len(knobs.get('bools', {})) + len(knobs.get('ints', {}))} knobs, "
        f"{len(acls.get('repos', {}))} repo ACLs"
    )
    return repos


class OpsHandler(http.server.BaseHTTPRequestHandler):
    """The metrics and health listener: plain HTTP on its own port."""

    state = "starting"

    def do_GET(self):
        if self.path == "/healthz":
            status, body = 200, b"ok"
        elif self.path == "/readyz":
            status, body = (200 if OpsHandler.state == "ready" else 503), OpsHandler.state.encode()
        elif self.path == "/metrics":
            status, body = 200, b'mononoke_build_info{revision="stub"} 1\n'
        else:
            status, body = 404, b""
        self.send_response(status)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, format, *args):
        pass


def serve_ops(host_port):
    host, _, port = host_port.rpartition(":")
    ops = http.server.ThreadingHTTPServer((host or "127.0.0.1", int(port)), OpsHandler)
    threading.Thread(target=ops.serve_forever, daemon=True).start()


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    exiting = False

    def do_GET(self):
        if self.path in ("/health_check", "/"):
            body = b"EXITING" if Handler.exiting else b"I_AM_ALIVE"
            self.send_response(200)
        else:
            body = b"the stub serves only /health_check\n"
            self.send_response(404)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, format, *args):
        if self.path != "/health_check":
            log(format % args)


def serve(args, program):
    if program == "mononoke":
        host, _, port = args.listening_host_port.rpartition(":")
        host = host.strip("[]")
    else:
        host, port = args.listen_host, args.listen_port
    if args.metrics_host_port:
        serve_ops(args.metrics_host_port)
    # As the real servers: the serving port opens only once the repos are.
    time.sleep(float(os.environ.get("STUB_STARTUP_SECONDS", "0")))
    server = http.server.ThreadingHTTPServer((host, int(port)), Handler)
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(args.tls_certificate, args.tls_private_key)
    context.load_verify_locations(args.tls_ca)
    if not args.disable_mtls:
        context.verify_mode = ssl.CERT_REQUIRED
    server.socket = context.wrap_socket(server.socket, server_side=True)
    log(f"Listening on https://{host}:{port}")
    OpsHandler.state = "ready"

    def terminate(signum, frame):
        Handler.exiting = True
        OpsHandler.state = "stopping"
        log(f"Signalled! Waiting {args.shutdown_grace_period}s before shutting down")

        def stop():
            time.sleep(args.shutdown_grace_period)
            log("Shutting down...")
            server.shutdown()

        threading.Thread(target=stop, daemon=True).start()

    signal.signal(signal.SIGTERM, terminate)
    signal.signal(signal.SIGINT, terminate)
    server.serve_forever()
    log("Exiting...")


def main():
    program = os.path.basename(sys.argv[0])
    if program not in DEFAULT_SERVICE:
        raise SystemExit(f"the stub does not know the program {program}")
    args = parse_args(program, sys.argv[1:])
    repos = load_bundle(args, program)
    if program == "admin" and args.command == "list-repos":
        for repo_id, name, _ in sorted(repos):
            print(repo_id, name)
    elif program == "admin":
        for _, name, git in sorted(repos):
            if git and (args.all_repos or name == args.repo_name):
                print(f"{name}: would set HEAD to {args.default_branch or 'main'} and Mononoke as the source of truth")
    elif program in ("gitimport", "walker"):
        raise SystemExit(f"the stub cannot run {program}")
    else:
        serve(args, program)


if __name__ == "__main__":
    main()
