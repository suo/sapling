# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""The reference server: stock git over smart HTTP, for validating the harness.

Two Apache httpd instances run git's http-backend over one shared volume,
with HTTP Basic authentication, and one of them fronts lfs-test-server.
`up` starts them and writes the target file the harness runs against.
Starting with faults misconfigures the server on purpose, to show that the
scenarios notice.
"""

from __future__ import annotations

import secrets
import shlex
import time
import tomllib
from pathlib import Path

from .errors import HarnessError, require_outside_repository
from .images import HERE, image_specs
from .podman import Engine

FAULTS = {
    "auth-accept-any": "any username and password are accepted",
    "authz-open-read": "any authenticated user can read",
    "authz-reader-can-push": "read-only users can push",
    "trust-identity-header": "a client-supplied X-Forwarded-User header grants access",
    "plain-http": "repositories are also served over plain HTTP",
    "drop-ref": "the last ref of a multi-ref push is dropped after reporting success",
    "lose-push": "every third branch update is undone after reporting success",
    "no-filter": "partial clone filters are ignored",
    "no-h2": "HTTP/2 is not offered",
}

TLS_SCRIPT = """
set -e
cd /out
openssl req -x509 -newkey rsa:2048 -nodes -days 30 -subj '/CN=conformance reference CA' \
    -addext 'basicConstraints=critical,CA:TRUE' -keyout ca.key -out ca.crt 2>/dev/null
openssl req -newkey rsa:2048 -nodes -subj '/CN=localhost' -keyout server.key -out server.csr \
    2>/dev/null
printf 'subjectAltName=DNS:localhost,IP:127.0.0.1,IP:::1\\nbasicConstraints=CA:FALSE\\n' > ext
openssl x509 -req -in server.csr -CA ca.crt -CAkey ca.key -CAcreateserial -days 30 \
    -extfile ext -out server.crt 2>/dev/null
rm -f server.csr ext ca.srl ca.key
chmod 0644 ca.crt server.crt
chmod 0600 server.key
"""


def reference_image(
    engine: Engine, versions_file: Path, *, network: str | None, build: bool = True
) -> str:
    pins = tomllib.loads(versions_file.read_text())
    git = next(s for s in image_specs(versions_file) if s.alias == "git-latest")
    tag = f"localhost/conformance-reference:{git.version}"
    if engine.image_exists(tag):
        return tag
    if not build:
        raise HarnessError(f"reference image {tag} is not built")
    if not engine.image_exists(git.tag):
        raise HarnessError(f"build the client images first: {git.tag} is missing")
    ref = pins["reference"]
    print(f"building {tag}", flush=True)
    engine.build(
        tag,
        HERE / "reference" / "Containerfile",
        HERE / "reference",
        {
            "GIT_IMAGE": git.tag,
            "GO_IMAGE": ref["go_image"],
            "LFS_TEST_SERVER_COMMIT": ref["lfs_test_server_commit"],
        },
        network=network,
    )
    return tag


class Reference:
    def __init__(self, engine: Engine, state: Path, name_prefix: str, base_port: int):
        require_outside_repository(state, "the state directory")
        self.engine = engine
        self.state = state.resolve()
        self.a = f"{name_prefix}ref-a"
        self.b = f"{name_prefix}ref-b"
        self.volume = f"{name_prefix}ref-data"
        self.git_ports = (base_port, base_port + 1)
        self.lfs_port = base_port + 2
        self.http_port = base_port + 3

    def down(self) -> None:
        for name in (self.a, self.b):
            self.engine.run(["rm", "-f", "-t", "0", name])
        self.engine.run(["volume", "rm", "-f", self.volume])

    def up(self, image: str, faults: list[str]) -> Path:
        unknown = set(faults) - set(FAULTS)
        if unknown:
            raise HarnessError(
                f"unknown faults: {sorted(unknown)}; known: {sorted(FAULTS)}"
            )
        self.down()
        tls = self.state / "tls"
        tls.mkdir(parents=True, exist_ok=True)
        if not (tls / "server.crt").exists():
            self.engine.must(
                [
                    "run",
                    "--rm",
                    "--network",
                    "none",
                    "--security-opt",
                    "label=disable",
                    "-v",
                    f"{tls}:/out",
                    "--entrypoint",
                    "sh",
                    image,
                    "-c",
                    TLS_SCRIPT,
                ]
            )
        tokens = {
            name: secrets.token_hex(16) for name in ("writer", "reader", "noaccess")
        }
        users = self.state / "users"
        users.write_text(
            f"writer:{tokens['writer']}:writers\n"
            f"reader:{tokens['reader']}:readers\n"
            f"noaccess:{tokens['noaccess']}:\n"
        )
        users.chmod(0o600)
        self.engine.must(["volume", "create", self.volume])
        common = [
            "run",
            "-d",
            "--security-opt",
            "label=disable",
            "-v",
            f"{tls}:/tls:ro",
            "-v",
            f"{users}:/users:ro",
            "-v",
            f"{self.volume}:/srv",
            "--env",
            "REF_FAULTS=" + ",".join(faults),
        ]
        local = "127.0.0.1"
        self.engine.must(
            common
            + [
                "--name",
                self.a,
                "-p",
                f"{local}:{self.git_ports[0]}:8443",
                "-p",
                f"{local}:{self.lfs_port}:8444",
                "-p",
                f"{local}:{self.http_port}:8080",
                "--env",
                f"REF_LFS_ORIGIN=https://{local}:{self.lfs_port}",
                image,
            ]
        )
        self.wait_ready(self.a)
        self.engine.must(
            common
            + [
                "--name",
                self.b,
                "-p",
                f"{local}:{self.git_ports[1]}:8443",
                image,
            ]
        )
        self.wait_ready(self.b)
        target = self.state / "target.toml"
        target.write_text(self.target_toml(tokens, faults))
        target.chmod(0o600)
        return target

    def sapling_target(self, sl_image: str) -> Path:
        """A target for the `sl` scenarios that needs no server.

        Sapling's built-in "eager" repository implements the server side
        of SLAPI in the client process. It checks the scenarios' logic,
        not Mononoke, HTTP or login.
        """
        shared = self.state / "shared"
        shared.mkdir(parents=True, exist_ok=True)
        engine = shlex.quote(self.engine.binary)
        in_image = (
            f"{engine} run --rm --network none --security-opt label=disable "
            f"-v {shared}:/shared {sl_image}"
        )
        target = self.state / "sapling-target.toml"
        target.write_text(
            f"""\
# Written by `run reference up`.
name = "sapling-reference"
description = "Sapling's built-in eager repository, in process: no server, no network, no login"

[sapling]
repo_url = "eager:/shared/{{repo}}"

[clients]
mounts = ["shared:/shared"]

[repos]
create = "{in_image} sl init --config format.use-eager-repo=True /shared/{{repo}}"
delete = "{in_image} rm -rf /shared/{{repo}}"
"""
        )
        return target

    def wait_ready(self, name: str, timeout: float = 60) -> None:
        deadline = time.monotonic() + timeout
        probe = [
            "exec",
            name,
            "curl",
            "-sk",
            "-o",
            "/dev/null",
            "https://127.0.0.1:8443/",
        ]
        while time.monotonic() < deadline:
            if self.engine.run(probe).ok:
                return
            time.sleep(0.3)
        logs = self.engine.run(["logs", "--tail", "30", name])
        raise HarnessError(f"{name} did not come up: {(logs.out + logs.err)[-1500:]}")

    def target_toml(self, tokens: dict[str, str], faults: list[str]) -> str:
        engine = shlex.quote(self.engine.binary)
        ready = (
            "until curl -sk -o /dev/null https://127.0.0.1:8443/; do sleep 0.2; done"
        )
        hooks = self.state / "hooks"
        hooks.mkdir(exist_ok=True)
        rolling = hooks / "rolling-restart.sh"
        rolling.write_text(
            "set -e\n"
            + "".join(
                f"{engine} restart -t 5 {name} >/dev/null\n{engine} exec {name} sh -c '{ready}'\n"
                for name in (self.a, self.b)
            )
        )
        version = hooks / "server-version.sh"
        version.write_text(
            f"{engine} exec {self.a} sh -c "
            "'git --version; apache2 -v | head -n 1; echo lfs-test-server' | paste -sd ';'\n"
        )
        description = "stock git http-backend behind Apache httpd, HTTP Basic auth"
        if faults:
            description += "; deliberately broken: " + ", ".join(faults)
        return f"""\
# Written by `run reference up`. Holds credentials of a throwaway server.
name = "reference"
description = "{description}"

[git]
urls = [
    "https://127.0.0.1:{self.git_ports[0]}/git/{{repo}}.git",
    "https://127.0.0.1:{self.git_ports[1]}/git/{{repo}}.git",
]
plain_http_urls = ["http://127.0.0.1:{self.http_port}/git/{{repo}}.git"]

[lfs]
enabled = true
url = "https://127.0.0.1:{self.lfs_port}/ref/{{repo}}"

[tls]
ca_file = "tls/ca.crt"

[auth]
scheme = "basic"
challenge = "Basic"

[users.writer]
token = "{tokens['writer']}"

[users.reader]
token = "{tokens['reader']}"

[users.noaccess]
token = "{tokens['noaccess']}"

# The reference server has no notion of expiry: this credential was never
# registered, which only exercises the scenario's plumbing.
[users.expired]
username = "writer"
token = "{secrets.token_hex(16)}"

[repos]
create = "{engine} exec {self.a} create-repo {{repo}}"
delete = "{engine} exec {self.a} delete-repo {{repo}}"

[hooks]
disrupt = ["{engine} restart -t 0 {self.a}", "{engine} restart -t 0 {self.b}"]
rolling_restart = "sh {rolling}"
server_version = "sh {version}"

[resilience]
# Two bare endpoints with no load balancer: a clone through the instance
# being restarted fails, so availability is not what is checked here.
max_clone_failure_fraction = 0.9
"""


def add_parser(sub) -> None:
    ref = sub.add_parser(
        "reference", help="run the reference server (harness validation)"
    )
    ref.add_argument("action", choices=("up", "down"))
    ref.add_argument(
        "--state", type=Path, required=True, help="directory for certs and target"
    )
    ref.add_argument(
        "--fault",
        action="append",
        default=[],
        choices=sorted(FAULTS),
        help="misconfigure the server on purpose (repeatable)",
    )
    ref.add_argument("--base-port", type=int, default=18443)
    ref.add_argument("--name-prefix", default="conformance-")
    ref.add_argument("--build-network", help="network mode for the image build")
    ref.set_defaults(func=cmd_reference)


def cmd_reference(args) -> int:
    engine = Engine(args.engine)
    ref = Reference(engine, args.state, args.name_prefix, args.base_port)
    if args.action == "down":
        ref.down()
        return 0
    image = reference_image(engine, args.versions, network=args.build_network)
    target = ref.up(image, args.fault)
    print(f"reference server is up; target file: {target}")
    sl = next(s for s in image_specs(args.versions) if s.kind == "sl")
    print(f"target file for the sl scenarios (no server): {ref.sapling_target(sl.tag)}")
    return 0
