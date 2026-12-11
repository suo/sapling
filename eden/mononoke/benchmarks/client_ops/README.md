# Client-operation benchmark

Measures what `git` and `sl` users see against a Mononoke deployment, and
what each operation costs the server: wall time, server CPU time, peak
resident memory, and the number of blobstore and SQL operations.

`bench.py` builds a single-node deployment with `monolode init`, starts
`git_server` and the SLAPI server (`mononoke`) itself, and drives them with
the stock clients. Histories are synthetic and deterministic (`corpus.py`,
through `git fast-import`), so two runs push byte-identical commits.

## Inputs

- `--bin-dir`: a directory with `monolode`, `mononoke`, `git_server`,
  `gitimport`, `scs_server` and `scsc`, such as `target/release` after

      scripts/getdeps_cargo.py build --release --bin monolode --bin mononoke \
          --bin git_server --bin gitimport --bin scs_server --bin scsc

- `--work-dir`: a new directory outside any git or Sapling checkout. The
  deployment, the generated repositories, the clones, the server logs and
  the request logs go there.
- `git` and `sl` on `PATH`, or `--git` and `--sl`.
- Backends. By default metadata is in SQLite and blobs are files, both in
  the work directory. With binaries that support them:
  - `--mysql HOST:PORT --mysql-database NAME --mysql-bookmarks-database NAME
    --mysql-user-file FILE --mysql-password-file FILE`: metadata in MySQL.
    The schema must already be applied. `--mysql-cli COMMAND` names a
    command that runs SQL from stdin, used to register the repositories.
  - `--blobstore-url s3://BUCKET/PREFIX` (or `gs://`, `file://`), with
    `--blobstore-endpoint`, `--blobstore-region`, `--blobstore-anonymous`:
    blobs in an object store. Credentials come from the environment
    (`--env NAME=VALUE` passes a variable to the servers).

## Scenarios

`--scenario` names one; give it several times to run several in one
deployment.

| Scenario | What it runs |
|---|---|
| `git-push-ladder` | For N in `--push-sizes`: a new repository, a first push of `--files` files, then N commits in one push, then a full, a shallow and a blobless clone. With `--cold-clones`, the three clones again, each from a server that has just restarted. |
| `git-push-split` | The same `--split-total` commits as 1, 10 and 100 pushes. |
| `git-push-shapes` | One commit touching `--many-files` files; a directory of `--wide-entries` files added, then edited; a `--large-file-mb` file; then the three clones. |
| `sl` | `sl push --to main` of stacks of `--sl-stack-sizes` commits, `sl clone` cold and warm, `sl pull`, `sl goto`. |
| `git-large` | A repository of `--large-commits` commits and `--large-files` files, imported with `gitimport`; clones (full, shallow, blobless) right after a server restart and again warm; a push of `--fetch-commits` commits; `git fetch` into a full and a shallow clone. |
| `sl-large` | The same repository through `sl clone`, `sl push`, `sl pull`. |
| `git-concurrent` | `--clients` clients at once: full clones and shallow clones of one repository, twice each, then a first push and a push of `--concurrent-push-commits` commits to a repository per client. |
| `git-push-stream` | `--clients` clients, each with a branch of its own in one repository, push one small commit after the other for `--stream-seconds`. Reports the pushes' p50, p90 and maximum, and lists every push of `--stream-slow-seconds` or more with its time. |
| `idle` | Nothing for a minute: what the servers do unasked. |
| `hold` | Keeps the servers up for work by hand. `hold.json` in the work directory has the git command, the URL and the environment of a client; removing it ends the scenario. |

## Output

One line per operation on stderr, a Markdown table on stdout at the end,
and with `--out FILE` a JSON list, rewritten after every operation. Each
row has:

- `wall_s`: the client command, start to exit.
- `server_cpu_s`: user plus system CPU of the servers the scenario uses,
  until the command returned; `server_cpu_settled_s` adds what they burn
  afterwards until idle (background derivation, cache warming).
- `peak_rss_mb`: the largest peak resident set among those servers. The
  peak is reset before each operation where the kernel allows it.
- `visible_after_s` (pushes): how long after the push returned the server
  advertised the new head.
- `request_counters`: SQL reads and writes summed over the requests the
  operation made, from the request log (`--scuba-log-file`).
- `process_counters`: from the servers' Prometheus endpoint when the
  binaries have `--metrics-host-port`. Blobstore gets, puts and presence
  checks (calls into the blobstore, before any cache); single-bookmark
  reads; with MySQL, statements and connections taken per database, failed
  queries by name, retried attempts and lost races; with an object store,
  its requests with their mean time, and the time spent waiting for one of
  its request slots.
- `proxies`: with `--proxy-control NAME=URL`, the requests each
  `latency_proxy.py` saw during the operation, which are the round trips
  that reached the backend, the connections opened, and the most open at
  once.

A clone that does not end at the expected commit is recorded as failed.

## Modelling remote storage

`latency_proxy.py` is a TCP proxy that holds every request, and if asked
every response, for a fixed or random time, and counts the requests and
the connections:

    latency_proxy.py --listen 13306 --upstream DB_HOST:3306 --delay-ms 1 --response-delay-ms 1 --control 13307
    latency_proxy.py --listen 19000 --upstream STORE_HOST:9000 --delay-ms 15-25 \
        --method-delay-ms PUT=80-100 --control 19001 --log requests.log

Point `--mysql` and `--blobstore-endpoint` at the proxies and pass
`--proxy-control mysql=http://127.0.0.1:13307 --proxy-control
blob=http://127.0.0.1:19001`. A round trip costs the request delay plus
the response delay, and a new connection one of each before anything
passes; concurrent round trips on separate connections are delayed
independently. `--method-delay-ms` gives HTTP requests of one method their
own delay, since an object store answers a write more slowly than a read.
For HTTP the log has one line per request with its method and path, which
is how to see which blobs an operation reads one after another. The object
store must be reached over plain HTTP for the proxy to see requests; on a
TLS connection (MySQL) it sees bursts of bytes, which is one per statement.

## Server settings

`--cache-mode`, `--cache-size-gb`, `--runtime-threads`, `--taskset CPUS`
(pin the servers, to model a pod's CPU limit), `--knobs FILE` (a JustKnobs
file to run with), `--knob NAME=VALUE` (overrides in it), `--server-arg`,
`--git-server-arg`, `--slapi-arg`, `--env`.

To run the servers as a chart deployment does, rather than as Monolode's
defaults do:

- `--disable-bookmark-cache-warming`: refs are read from the database.
- `--token-login`: git clients log in with a token; the servers run with
  `--disable-mtls --auth-token-file`.
- `--preset-option git:pushrebase.casefolding_check=false`: the repo
  config the chart renders for git repositories. With the check on, every
  push also derives the case-conflict manifests of its commits.
- `--blobstore-option num_concurrent_operations=N`: a setting of the
  object store.
- `--idle-repos N`: N more empty repositories, for what the servers do per
  repository whether it is used or not.
- `--env MONONOKE_MYSQL_TLS_MODE=required --env MONONOKE_MYSQL_POOL_MAX=10`.

## Examples

    # Local storage, servers held to four CPUs.
    bench.py --bin-dir target/release --work-dir /tmp/bench1 --out /tmp/bench1.json \
        --scenario git-push-ladder --scenario sl --taskset 0-3

    # The same with the in-process cache.
    bench.py --bin-dir target/release --work-dir /tmp/bench2 --out /tmp/bench2.json \
        --scenario git-push-ladder --scenario sl --taskset 0-3 \
        --cache-mode local-only --cache-size-gb 1

    # One scenario, smaller.
    bench.py --bin-dir target/release --work-dir /tmp/bench3 \
        --scenario git-push-ladder --push-sizes 10,100
