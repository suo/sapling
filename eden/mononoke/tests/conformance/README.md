# Mononoke conformance harness

Black-box tests of a Mononoke deployment as its users see it: stock `git`
and `sl` clients, in containers, talking to the server's public endpoints.
The harness knows nothing about server internals. Its only input is a
target file with endpoints, credentials and a few hook commands, so the
same scenarios run against a local deployment, a Kubernetes deployment or
a cloud endpoint.

A run passes only if every scenario passes or is listed in the
expected-failure ledger. A client reporting success is never taken as
proof: pushes are read back from a second, independent client environment
and compared object by object.

## Requirements

Python 3.11 or newer (standard library only) and `podman` (or another
engine with the same command line, via `--engine`).

## Quick start

```sh
./run images                       # build the client images and prove they work
./run list                         # what would run
./run run --target my-target.toml --out /tmp/conformance-out
```

To try it without a Mononoke server, use the reference server (stock git
over smart HTTP; see below):

```sh
./run reference up --state /tmp/ref           # starts it, writes /tmp/ref/target.toml
./run run --target /tmp/ref/target.toml --out /tmp/ref/out
./run reference down --state /tmp/ref
```

Reports, logs and client work directories go under `--out` (default:
`conformance-out/` in the current directory). Output and state
directories must be outside any git or Sapling repository; the harness
refuses to start otherwise, so that no client can mistake an enclosing
checkout for its own.

Useful `run` options: `--only GLOB` / `--exclude GLOB` to select scenarios,
`--client NAME` to select clients, `--strict` to make skipped scenarios
fail the run (use this for release gating), `--scale` to add the scale
probe, `--keep-work` to keep client work directories for debugging.

## Clients

Scenarios run inside images built from pinned public releases
(`images/versions.toml`; every download is checked against a recorded
digest):

| client | what | built from |
|---|---|---|
| `git-old` | git 2.34.1 + git-lfs 3.8.1 | upstream source tarball |
| `git-latest` | git 2.56.1 + git-lfs 3.8.1 | upstream source tarball |
| `sl` | Sapling 0.2.20261103-145137+6282ac56 | the `linux-x64` release tarball, the only Linux x86-64 package published |

`git-old` is the git of Ubuntu 22.04 LTS. To move a pin, change the version
and its digest together and rerun `./run images`. If builds must download
through a proxy that containers cannot reach on their default network,
pass `--build-network host`.

`sl` checkouts are ordinary on-disk working copies. EdenFS is not
installed in the image, and every `sl` clone asserts it is not EdenFS
backed.

## The target file

One TOML file describes the deployment. `targets/` has annotated examples;
unknown keys are rejected.

| table | keys |
|---|---|
| `[git]` | `urls`: one URL template per entry point, with `{repo}`; `plain_http_urls`: listeners that must refuse cleartext; `default_branch` |
| `[lfs]` | `enabled`; `url` template (omit to use `<repo url>/info/lfs`) |
| `[sapling]` | `slapi_url`; `repo_url` template (default `mononoke://<slapi host>/{repo}`); `default_bookmark`; `config`: extra client config |
| `[tls]` | `ca_file`, when the server certificate is not publicly trusted |
| `[auth]` | `scheme` (`basic`, `bearer`, `mtls`, `none`); `sapling_scheme` if `sl` differs; `challenge`: expected `WWW-Authenticate` scheme |
| `[users.<role>]` | roles `writer`, `reader`, `noaccess`, `expired`; `username`, and `token` / `token_file` / `token_env`, or `cert` + `key` |
| `[repos]` | `create` / `delete` hook commands with `{repo}` and `{kind}`, or lists `git` / `sapling` of repositories created beforehand |
| `[hooks]` | `disrupt` (kill or restart a server instance; one command or one per git URL), `rolling_restart`, `server_version` |
| `[resilience]` | `max_clone_failure_fraction` (default 0), `recovery_timeout_s`, `concurrent_clients`, `pushes_per_client` |
| `[security]` | `identity_headers`: extra identity-forwarding headers to try to spoof; `open_urls`: URLs that must answer 200 without credentials (health checks) |
| `[limits]` | `large_pack_mb`, `command_timeout_s` |

Repositories: git repositories handed to the harness must be empty, with
`HEAD` pointing at the default branch, readable by `reader`, writable by
`writer`, and invisible to `noaccess`. A full run with two git clients
needs five git repositories (three shared, and one per git client for
`roundtrip.full`) and one Sapling repository. Hooks run on the machine running
the harness.

Authentication is pluggable (`conformance/auth.py`): a scheme turns an
identity into git, curl and Sapling configuration, and scenarios only ever
name identities. Tokens never appear on a command line and are redacted
from logs and reports.

## Scenarios

| family | what it covers |
|---|---|
| `git.clone.*`, `git.fetch.*` | full, shallow (with deepen and unshallow), partial (`blob:none` with on-demand fetch), single-branch, incremental fetch |
| `git.protocol.*`, `git.http.*` | wire protocol v0, v1, v2; HTTP/1.1 and HTTP/2, with the negotiated version checked in the client's trace |
| `git.push.*` | new branch, fast-forward, lightweight and annotated tags, branch and tag deletion, rejected non-fast-forward, and a hand-made push from a stale ref value |
| `git.pack.*` | a large pack over HTTP/1.1 chunked, HTTP/1.1 with Content-Length, and HTTP/2 |
| `git.lfs.*` | git-lfs upload, then download in another environment |
| `roundtrip.*` | the synthetic corpus pushed and compared (see below); `roundtrip.public.*` with `--public-corpus` |
| `security.*` | missing, wrong and expired tokens get 401 with a challenge on every entry point; a user without access can neither read nor write; a read-only user can clone but not push or store LFS objects; client-supplied identity headers are ignored; cleartext HTTP is refused |
| `resilience.*` | a push cut off midway and retried; a server instance killed during a push; many clients pushing to one branch through two endpoints; clones during a rolling restart |
| `sl.*` | clone, pull, push, server-side rebase, rejected conflicting push, bookmark create and delete, on-demand `log` / `cat` / `goto`, token and authorization checks, refusal of the legacy wire protocol under token login |

Every clone is checked with `git fsck --strict`. Scenarios that need
something the target does not provide (a hook, a second endpoint, a user)
are reported as skipped with the missing input named; they are never
silently dropped.

### Round-trip oracle

`roundtrip.full` pushes the whole synthetic corpus into an empty
repository from one client, clones it from another, and requires the
same refs (none missing, none extra), the same `HEAD`, and the same set
of reachable object IDs. Each corpus shape also runs alone
(`roundtrip.<shape>`), so one unsupported shape does not hide the others.

The corpus (`conformance/corpus.py`) is generated, deterministic, and
needs no network: a `git fast-import` stream plus a short plumbing script.
Shapes: `history` (long linear history with edits, deletions, renames),
`refs` (many branches and tags), `refs-unicode` (ref names outside
ASCII), `merges` (two-parent, criss-cross, octopus), `submodules`, `lfs`, `large`, `modes` (executables, symlinks,
type changes), `names` (unicode, spaces, leading dashes, case-only
differences), `names-bytes` (names that are not UTF-8), `empty` (empty
commits and an empty root), `raw` (signed commits, non-UTF-8 messages,
tags of trees, blobs and tags).

`public-corpus.toml` lists public repositories pinned by object ID for
larger runs: `--public-corpus public-corpus.toml`, with `--public-proxy`
if they are only reachable through a proxy.

### Resilience hooks

Server-side disruption is a command from the target file, so the same
scenario restarts a local process, deletes a pod or reboots a VM.
Client-side faults (a throttled or cut connection) come from a small proxy
inside the harness that the client is pointed at; it needs the target to
be reachable directly from the machine running the harness.

## Results

| status | meaning | fails the run |
|---|---|---|
| pass | | no |
| fail | the server did not behave as required | yes |
| error | the harness could not test (bad input, a hook failed, nothing was exercised) | yes |
| skip | the target lacks an input the scenario needs | only with `--strict` |
| xfail | failed, and the ledger expects it | no |
| xpass | passed, but the ledger expects a failure: remove the entry | no |

The exit status is 0 only when the run passes. Each run writes
`report.json`, `junit.xml`, `summary.md` (with client and server versions)
and one log per scenario with every command and its output.

### Expected-failure ledger

`ledger.toml` is the one reviewed list of known gaps. Each entry names a
scenario, a client, a reason, an owner and an expiry date, and optionally
a pattern the failure message must match. Expired entries, entries naming
unknown scenarios or clients, and failures that do not match the recorded
pattern all fail the run. The format is described in the file.

### Scale probe

`--scale` pushes and clones synthetic histories of growing size
(`--scale-ladder 100x50,1000x200,...`, commits x files) and adds the
timings to the reports. It never affects the result of a run.

## Trusting the harness

The harness is validated against a reference server: git's own
`http-backend` behind Apache httpd with HTTP Basic authentication, and the
git-lfs project's `lfs-test-server`, as two instances over shared storage
(`reference/`). `reference/DIFFERENCES.md` lists where it differs from
what Mononoke must do.

`./run selftest --state DIR --out DIR` shows that the scenarios can fail.
It restarts the reference server with one deliberate fault at a time and
requires the matching scenarios to fail while unrelated ones still pass:

| fault | scenarios that must fail |
|---|---|
| `auth-accept-any` | `security.token.wrong`, `security.token.expired` |
| `authz-open-read` | `security.authz.no-access` |
| `authz-reader-can-push` | `security.authz.read-only`, `security.authz.read-only-lfs` |
| `trust-identity-header` | `security.identity-header` |
| `plain-http` | `security.transport.plain-http` |
| `drop-ref` | `roundtrip.full`, `roundtrip.refs`, `git.clone.full` |
| `lose-push` | `resilience.concurrent-push` |
| `no-filter` | `git.clone.partial` |
| `no-h2` | `git.http.2-clone`, `git.http.2-push` |

It also checks the client-side verifiers: that the fsck check rejects
corrupt, incomplete and strict-only-invalid repositories, that the corpus
has its pinned object IDs with both git versions, and that the released
`sl` accepts the client configuration the harness writes. And it runs the `sl`
scenarios that need no login against Sapling's in-process repository,
where they must pass.

`python3 -m unittest discover -s tests` runs the unit tests of the
harness's own logic (ledger, verdict, oracle, corpus, reports, fault
proxy); they need no containers.

## What has not been verified

The `sl.*` scenarios have never run against a Mononoke server: none
existed when they were written. Their logic has been run against
Sapling's built-in "eager" repository, which implements the server side
of SLAPI inside the client process (`run reference up` writes a target
for it, and the self-test requires those scenarios to pass there). That
covers clone, pull, push, server-side rebase, the rejected conflicting
push, bookmarks and on-demand fetching, with no network and no login. It
says nothing about Mononoke, HTTP, tokens or authorization, and the
`sl.auth.*` and `sl.wire-protocol-refused` scenarios have never run at
all. Treat a first run against Mononoke as a test of the scenarios as much
as of the server.

Two things were established with the released `sl` alone, and the client
configuration the harness writes (`conformance/slclient.py`) accounts for
both:

- Given a `mononoke://` path it aborts before making any request unless an
  `[auth]` group matches the path. With token login there is no client
  certificate, so the harness writes an `[auth]` group that names none.
- It does not derive the SLAPI URL from the repository path: `edenapi.url`
  has to be set.

The token travels in `edenapi.headers`, and the client is kept off the
legacy wire protocol (`experimental.mononokepeer-lazy-connect`,
`push.edenapi`, `experimental.slapi-bookmark-push`,
`experimental.edenapi-push-merges`, `remotenames.forceto`).

Known limitation, not a scenario: Sapling's own LFS client cannot send a
token, so LFS through `sl` is out of scope under token login. LFS is
covered through `git-lfs` only.

## Adding a scenario

Scenarios are functions registered with `@scenario` in
`conformance/scenarios/`. They get a context with the client under test
(`ctx.git` or `ctx.sl`), an independent peer (`ctx.peer`, `ctx.sl_peer`),
shared fixtures, and assertion helpers. Three rules keep them honest:

- check the server's state from the peer, never from the client that made
  the change;
- when a scenario depends on something happening (an interruption, an
  overlap, a negotiated protocol), prove that it happened or raise
  `HarnessError`: a scenario that did not exercise its subject must not
  pass;
- add a fault to the reference server and a self-test case showing the
  new scenario fails when the behaviour is broken.
