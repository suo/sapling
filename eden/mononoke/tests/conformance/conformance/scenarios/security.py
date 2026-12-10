# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""Token login and authorization, checked on the wire and through clients.

Raw requests are sent with curl from the client image, so a server cannot
pass by confusing a client into failing for some other reason.
"""

from __future__ import annotations

import hashlib
import json
import struct
from urllib.parse import quote, urlsplit, urlunsplit

from .. import pktline
from ..corpus import noise
from ..gitclient import Git, HttpResponse
from ..registry import Context, scenario
from .common import LFS_FILTER, push, raw_push, server_ref, working_clone
from .git_clone import check_full_copy

# Headers a proxy might use to forward an authenticated identity. A server
# reachable by clients must not believe them. "{username}" is replaced by
# the user being impersonated. Targets add their own in
# [security] identity_headers.
IDENTITY_HEADERS = {
    "X-Forwarded-User": "{username}",
    "X-Remote-User": "{username}",
    "Remote-User": "{username}",
    "X-Authenticated-User": "{username}",
    "X-Forwarded-Email": "{username}@example.com",
    "X-Forwarded-Preferred-Username": "{username}",
    # Mononoke's trusted-proxy identity header (percent-encoded JSON).
    "x-fb-validated-client-encoded-identity": quote(
        json.dumps([{"type": "USER", "data": "{username}"}]), safe="{}"
    ),
}

LFS_JSON = "application/vnd.git-lfs+json"


CONTENT_TYPE = "Content-Type: application/x-git-{}-request"
LS_REFS = (
    pktline.pkt(b"command=ls-refs\n")
    + b"0001"
    + pktline.pkt(b"ref-prefix refs/heads/\n")
    + pktline.FLUSH
)


def empty_pack() -> bytes:
    """A pack with no objects: what creating a ref at an existing commit sends."""
    header = b"PACK" + struct.pack(">II", 2, 0)
    return header + hashlib.sha1(header).digest()


def git_probes(ctx: Context, ref: str) -> list[tuple]:
    """(label, method, url, headers, body): a real request to each smart-HTTP
    entry point. The last one tries to create `ref` in the scratch repository."""
    seed, scratch = ctx.fixture("seed"), ctx.fixture("scratch")
    create = pktline.receive_pack_request(pktline.ZERO_OID, scratch.base, ref)
    return [
        (
            "ref advertisement for fetch",
            "GET",
            seed.repo.url + "/info/refs?service=git-upload-pack",
            [],
            None,
        ),
        (
            "ref advertisement for push",
            "GET",
            scratch.repo.url + "/info/refs?service=git-receive-pack",
            [],
            None,
        ),
        (
            "upload-pack listing refs",
            "POST",
            seed.repo.url + "/git-upload-pack",
            [CONTENT_TYPE.format("upload-pack"), "Git-Protocol: version=2"],
            LS_REFS,
        ),
        (
            "receive-pack creating a branch",
            "POST",
            scratch.repo.url + "/git-receive-pack",
            [CONTENT_TYPE.format("receive-pack")],
            create + empty_pack(),
        ),
    ]


def proven_probes(ctx: Context) -> tuple[list[tuple], str]:
    """The raw requests to refuse, and the ref the last one must not create.

    Each is first sent with a valid login and has to work, so a refusal
    later is about the credentials and not about the request.
    """
    scratch = ctx.fixture("scratch")
    control = f"refs/heads/{ctx.unique('probe-control')}"
    answers = {}
    for label, method, url, headers, body in git_probes(ctx, control):
        res = probe(ctx.git, method, url, headers, body)
        ctx.check(
            res.status == 200, f"control: {label} with a valid login: {res.describe()}"
        )
        answers[label] = res.body
    branch = f"refs/heads/{ctx.target.default_branch}".encode()
    ctx.check(
        branch in answers["upload-pack listing refs"],
        "control: listing refs with a valid login does not show the default branch",
    )
    status = pktline.report_status(answers["receive-pack creating a branch"])
    ctx.check(
        status.get(control) == "ok"
        and server_ref(ctx, scratch.repo.url, control) == scratch.base,
        f"control: creating a branch with a valid login did not work: {status}",
    )
    ref = f"refs/heads/{ctx.unique('probe')}"
    return git_probes(ctx, ref), ref


def lfs_batch(
    git: Git, lfs_url: str, operation: str, objects: list[dict]
) -> HttpResponse:
    body = json.dumps(
        {"operation": operation, "transfers": ["basic"], "objects": objects}
    )
    data = git.ws.write(git.ws.fresh("lfs-batch") + ".json", body)
    return git.curl(
        lfs_url + "/objects/batch",
        method="POST",
        headers=[f"Accept: {LFS_JSON}", f"Content-Type: {LFS_JSON}"],
        data=data,
    )


def probe(
    git: Git, method: str, url: str, headers: list[str], body: bytes | None
) -> HttpResponse:
    data = (
        git.ws.write(git.ws.fresh("probe") + ".body", body)
        if body is not None
        else None
    )
    return git.curl(url, method=method, headers=headers, data=data)


def expect_challenge(
    ctx: Context, res: HttpResponse, what: str, lfs: bool = False
) -> None:
    ctx.check(res.status == 401, f"{what}: expected 401, got {res.describe()}")
    challenges = res.header("WWW-Authenticate") + (
        res.header("LFS-Authenticate") if lfs else []
    )
    ctx.check(
        bool(challenges), f"{what}: the 401 carries no WWW-Authenticate challenge"
    )
    scheme = ctx.target.challenge
    if scheme:
        ctx.check(
            any(c.lower().startswith(scheme.lower()) for c in challenges),
            f"{what}: expected a {scheme} challenge, got {challenges}",
        )


def rejected_credentials(ctx: Context, who: str) -> None:
    """Every entry point answers 401 with a challenge; clients get nothing."""
    seed, scratch = ctx.fixture("seed"), ctx.fixture("scratch")
    git = ctx.git.as_user(who)
    probes, probe_ref = proven_probes(ctx)
    for label, method, url, headers, body in probes:
        expect_challenge(ctx, probe(git, method, url, headers, body), label)
    ctx.equal(
        server_ref(ctx, scratch.repo.url, probe_ref),
        None,
        f"the branch a raw request as {who} tried to create",
    )
    if ctx.target.lfs_enabled and seed.repo.lfs_url:
        res = lfs_batch(
            git, seed.repo.lfs_url, "download", [{"oid": "0" * 64, "size": 1}]
        )
        expect_challenge(ctx, res, "LFS batch", lfs=True)

    res = git("ls-remote", seed.repo.url, check=False)
    ctx.check(not res.ok, f"git ls-remote succeeded as {who}")
    res = git("clone", "--quiet", seed.repo.url, git.ws.path("clone"), check=False)
    ctx.check(not res.ok, f"git clone succeeded as {who}")

    # A push must fail and leave no trace.
    path, branch = working_clone(ctx)
    res = push(git, path, f"{branch}:refs/heads/{branch}", check=False)
    ctx.check(not res.ok, f"git push succeeded as {who}")
    ctx.equal(
        server_ref(ctx, scratch.repo.url, f"refs/heads/{branch}"),
        None,
        f"the branch pushed as {who}",
    )


@scenario("security.token.missing", requires=("token-auth",))
def token_missing(ctx: Context):
    """Without a token every request gets 401 and a challenge."""
    rejected_credentials(ctx, "anonymous")


@scenario("security.token.wrong", requires=("token-auth",))
def token_wrong(ctx: Context):
    """A wrong token for a real user gets 401 and a challenge."""
    rejected_credentials(ctx, "wrong")


@scenario("security.token.expired", requires=("token-auth", "user:expired"))
def token_expired(ctx: Context):
    """An expired token gets 401 and a challenge."""
    rejected_credentials(ctx, "expired")


def expect_denied(ctx: Context, res: HttpResponse, what: str) -> None:
    ctx.check(
        res.status in (403, 404),
        f"{what}: expected 403 or 404 for a user without access, got {res.describe()}",
    )


@scenario("security.authz.no-access", requires=("user:noaccess",))
def authz_no_access(ctx: Context):
    """A valid user without access to a repository can neither read nor write it."""
    seed, scratch = ctx.fixture("seed"), ctx.fixture("scratch")
    git = ctx.git.as_user("noaccess")
    probes, probe_ref = proven_probes(ctx)
    for label, method, url, headers, body in probes:
        expect_denied(ctx, probe(git, method, url, headers, body), label)
    ctx.equal(
        server_ref(ctx, scratch.repo.url, probe_ref),
        None,
        "the branch a raw request without access tried to create",
    )
    if ctx.target.lfs_enabled and seed.repo.lfs_url:
        res = lfs_batch(
            git, seed.repo.lfs_url, "download", [{"oid": "0" * 64, "size": 1}]
        )
        expect_denied(ctx, res, "LFS batch")
    res = git("ls-remote", seed.repo.url, check=False)
    ctx.check(not res.ok, "git ls-remote succeeded for a user without access")
    res = git("clone", "--quiet", seed.repo.url, git.ws.path("clone"), check=False)
    ctx.check(not res.ok, "git clone succeeded for a user without access")
    path, branch = working_clone(ctx)
    res = push(git, path, f"{branch}:refs/heads/{branch}", check=False)
    ctx.check(not res.ok, "git push succeeded for a user without access")
    ctx.equal(
        server_ref(ctx, scratch.repo.url, f"refs/heads/{branch}"),
        None,
        "the branch pushed without access",
    )


@scenario("security.authz.read-only", requires=("user:reader",))
def authz_read_only(ctx: Context):
    """A read-only user can clone, and cannot create, move or delete refs."""
    seed, scratch = ctx.fixture("seed"), ctx.fixture("scratch")
    reader = ctx.git.as_user("reader")
    url = scratch.repo.url
    check_full_copy(ctx, reader, reader.clone(seed.repo.url, "clone"), seed)

    # A branch owned by the writer, for the reader to try to change.
    path, branch = working_clone(ctx)
    ref = f"refs/heads/{branch}"
    push(ctx.git, path, f"{branch}:{ref}")
    tip = ctx.git.rev_parse(path, "HEAD")
    newer = ctx.git.commit_file(path, f"{branch}-2.txt", "more\n", f"{branch}: more")

    attempts = {
        "create a branch": [f"{branch}:refs/heads/{branch}-by-reader"],
        "move a branch": [f"{branch}:{ref}"],
        "delete a branch": ["--delete", ref],
        "create a tag": [f"{branch}:refs/tags/{branch}-by-reader"],
    }
    for what, refspecs in attempts.items():
        res = push(reader, path, *refspecs, check=False)
        ctx.check(not res.ok, f"a read-only user could {what}")
    # Bypass the client: a correct hand-made update must be refused too.
    res = raw_push(reader, url, path, tip, newer, ref, have=tip)
    status = pktline.report_status(res.body)
    ctx.check(
        status.get(ref) != "ok",
        f"a read-only user's hand-made push was accepted: {status}",
    )
    listing = ctx.peer.ls_remote(url, f"refs/*/{branch}*")
    ctx.equal(listing, {ref: tip}, "refs after the read-only user's attempts")


@scenario("security.authz.read-only-lfs", requires=("user:reader", "lfs"))
def authz_read_only_lfs(ctx: Context):
    """A read-only user cannot store LFS objects."""
    repo = ctx.fixture("scratch").repo
    reader = ctx.git.as_user("reader").with_config(LFS_FILTER)
    path, branch = working_clone(ctx, reader)
    if repo.lfs_url:
        reader("-C", path, "config", "lfs.url", repo.lfs_url)
    reader("-C", path, "lfs", "install", "--local")
    reader("-C", path, "lfs", "track", "*.bin")
    data = noise(ctx.unique("readonly-lfs"), 256 * 1024)
    reader.container.host_path(f"{path}/blob.bin").write_bytes(data)
    reader("-C", path, "add", ".gitattributes", "blob.bin")
    reader("-C", path, "commit", "--quiet", "-m", "LFS file from a read-only user")
    oid = hashlib.sha256(data).hexdigest()
    # Upload the object directly: a push would be refused before LFS is tried.
    reader("-C", path, "remote", "set-url", "origin", repo.url)
    res = reader(
        "-C",
        path,
        "-c",
        "lfs.transfer.maxretries=1",
        "lfs",
        "push",
        "--object-id",
        "origin",
        oid,
        check=False,
    )
    ctx.check(not res.ok, "a read-only user uploaded an LFS object")

    # Ask as the writer whether the object made it into the store anyway.
    lfs_url = repo.lfs_url or repo.url + "/info/lfs"
    res = lfs_batch(ctx.peer, lfs_url, "download", [{"oid": oid, "size": len(data)}])
    ctx.check(res.status == 200, f"LFS batch as the writer: {res.describe()}")
    objects = json.loads(res.body).get("objects") or []
    stored = [
        o
        for o in objects
        if o.get("oid") == oid and (o.get("actions") or {}).get("download")
    ]
    ctx.check(not stored, "an LFS object uploaded by a read-only user is in the store")


def identity_headers(ctx: Context, username: str) -> list[str]:
    headers = {**IDENTITY_HEADERS, **ctx.target.identity_headers}
    return [
        f"{name}: {value.replace('{username}', username)}"
        for name, value in headers.items()
    ]


@scenario("security.identity-header", requires=("token-auth",))
def identity_header(ctx: Context):
    """Identity headers supplied by a client are ignored."""
    seed, scratch = ctx.fixture("seed"), ctx.fixture("scratch")
    writer = ctx.run.identity("writer").username
    headers = identity_headers(ctx, writer)
    info_refs = seed.repo.url + "/info/refs?service=git-upload-pack"

    # No token: each header on its own, then all together, still gets 401.
    anonymous = ctx.git.as_user("anonymous")
    for header in headers + [None]:
        sent = headers if header is None else [header]
        res = anonymous.curl(info_refs, headers=sent)
        name = "all identity headers" if header is None else header.split(":")[0]
        expect_challenge(ctx, res, f"request without a token but with {name}")

    extra = "".join(f"\textraHeader = {h}\n" for h in headers)
    if "noaccess" in ctx.target.users:
        noaccess = ctx.git.as_user("noaccess")
        expect_denied(
            ctx,
            noaccess.curl(info_refs, headers=headers),
            "read by a user without access claiming to be the writer",
        )

    # A lesser user claiming to be the writer gains nothing on push.
    who = "reader" if "reader" in ctx.target.users else "anonymous"
    path, branch = working_clone(ctx)
    ref = f"refs/heads/{branch}"
    spoofing = ctx.git.as_user(who).with_config("[http]\n" + extra)
    res = push(spoofing, path, f"{branch}:{ref}", check=False)
    ctx.check(
        not res.ok, f"push as {who} with identity headers naming the writer succeeded"
    )
    base = ctx.git.rev_parse(path, "HEAD~1")
    tip = ctx.git.rev_parse(path, "HEAD")
    res = raw_push(
        ctx.git.as_user(who),
        scratch.repo.url,
        path,
        pktline.ZERO_OID,
        tip,
        ref,
        have=base,
        headers=headers,
    )
    status = pktline.report_status(res.body)
    ctx.check(
        status.get(ref) != "ok",
        f"a hand-made push as {who} with identity headers was accepted: {status}",
    )
    ctx.equal(
        server_ref(ctx, scratch.repo.url, ref),
        None,
        "the branch pushed with spoofed identity",
    )


@scenario("security.open-urls", requires=("open-urls",))
def open_urls(ctx: Context):
    """URLs meant to work without credentials (health checks) do."""
    anonymous = ctx.git.as_user("anonymous")
    for url in ctx.target.open_urls:
        res = anonymous.curl(url, max_time=30)
        ctx.check(res.status == 200, f"{url} without credentials: {res.describe()}")


def over_plain_http(ctx: Context, url: str, what: str) -> None:
    """A cleartext request must neither be served nor invite credentials."""
    anonymous = ctx.git.as_user("anonymous")
    res = anonymous.curl(url + "/info/refs?service=git-upload-pack", max_time=30)
    if res.status == 0:
        ctx.note(f"{what}: connection refused or reset ({res.curl_err.strip()[:120]})")
        return
    ctx.check(
        not 200 <= res.status < 300,
        f"{what}: served over plain HTTP ({res.describe()})",
    )
    ctx.check(
        res.status != 401,
        f"{what}: answered 401 over plain HTTP, inviting the client to send its token in clear",
    )
    if 300 <= res.status < 400:
        location = (res.header("Location") or [""])[0]
        ctx.check(
            location.startswith("https://"),
            f"{what}: redirected to {location!r}, not to https",
        )
    ctx.note(f"{what}: {res.describe()}")


@scenario("security.transport.tls-only-port", requires=("https",))
def tls_only_port(ctx: Context):
    """Plain HTTP spoken to the HTTPS port is not served."""
    seed = ctx.fixture("seed")
    for n, url in enumerate(seed.repo.urls):
        parts = urlsplit(url)
        over_plain_http(
            ctx, urlunsplit(("http", *parts[1:])), f"plain HTTP to endpoint {n}"
        )


@scenario("security.transport.plain-http", requires=("plain-http",))
def plain_http(ctx: Context):
    """Where a plain HTTP listener exists, it refuses to serve repositories."""
    seed = ctx.fixture("seed")
    for template in ctx.target.git_plain_http_urls:
        url = template.replace("{repo}", seed.repo.name)
        over_plain_http(ctx, url, f"plain HTTP listener {urlsplit(url).netloc}")
        res = ctx.git.as_user("anonymous")("ls-remote", url, check=False)
        ctx.check(not res.ok, f"git ls-remote over {url} succeeded")
