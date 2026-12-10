# Where the reference server differs from what Mononoke must do

The reference server (git `http-backend` behind Apache httpd, plus
`lfs-test-server`) exists to show that the scenarios are sound. All Git,
round-trip, security and resilience scenarios pass against it. These are
the places where it is not a model for Mononoke, and what that means for
reading a reference run.

| Area | Reference server | Required of Mononoke | Effect on the run |
|---|---|---|---|
| Token expiry | No notion of expiry. The `expired` user is a credential that was never registered. | An expired token gets 401 with a challenge. | `security.token.expired` passes on the reference without proving anything about expiry; it only exercises the scenario. |
| Login scheme | HTTP Basic, user name and token. | Whatever the token login defines; set `[auth] scheme` and `challenge` to match. | None: scenarios pick identities, not schemes. |
| No access | 403 Forbidden. | 403 or 404 (hiding that the repository exists is fine). | Both are accepted. |
| Availability | Two bare endpoints, no load balancer. A clone through the instance being restarted fails. | No failed clone during a rolling restart behind the load balancer. | The reference target sets `max_clone_failure_fraction = 0.9`; a Mononoke target leaves it at 0. Clones that succeed must be correct on both. |
| Disruption | `podman restart -t 0` kills the instance: the push fails and the branch keeps its old value. | Either outcome (failed push with the old value, or completed push with the new value) is fine; an acknowledged push must stay. | None. |
| Stale push | `ng ... incorrect old value provided` in an HTTP 200 answer. | Any refusal that leaves the ref alone. | None. |
| LFS | A separate server with its own URL; read-only users are stopped at the upload (PUT), not at the batch request. | Mononoke may serve LFS under the repository URL (`info/lfs`) or separately; leave `[lfs] url` out to use discovery. | None. |
| Plain HTTP | A listener that answers 403; the TLS port answers 400 to plain HTTP. | Refusal, or a redirect to https; never content, never a 401. | None. |
| Corpus | Stores any object git can create: names that are not UTF-8, tags of trees and blobs, signed commits, odd time zones. | The same object IDs back. A shape Mononoke cannot store shows up as a failing `roundtrip.<shape>` and needs a ledger entry or a fix. | None on the reference. |
| Protocol v1 | Answers v1 when asked. | v1 or v0 (the protocol lets a server answer v0). | A v0 answer is reported as a note. |
| Sapling | `sl` cannot talk to a git server. The `sl` scenarios have their own reference: Sapling's in-process "eager" repository (`sapling-target.toml`), with no network and no login. | All `sl.*` scenarios over SLAPI, with token login. | `sl.*` is skipped on the git reference. On the in-process one the login and wire-protocol scenarios are skipped; they have never run. |
