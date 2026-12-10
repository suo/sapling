#!/bin/bash
# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

# End-to-end check of the metrics and health listener of the open-source
# servers, against a local deployment made with monolode.
#
# It starts the SLAPI, SCS, git and LFS servers, clones and pushes with git
# and with Sapling, and checks that:
#   - /healthz, /readyz and /metrics answer on every server and nothing else
#     does;
#   - /metrics parses as Prometheus text format, before and after the load;
#   - request, blobstore and SQL counters moved;
#   - requests naming repositories that do not exist create no series;
#   - failed requests, blobstore errors and SQL errors are counted, with the
#     SQLite files behind the blobstore and the metadata locked, and with
#     every blobstore read made to fail;
#   - every metric the dashboards and alert rules use is exported;
#   - the alert rules pass promtool's check and their tests;
#   - /readyz turns 503 when a server is told to stop, before it exits;
#   - process logs can be JSON lines and request samples can go to stdout,
#     whatever a client puts in its request, and credentials in a query
#     string are not logged.
#
# Usage: e2e.sh --bin-dir DIR [--work-dir DIR]
#
#   --bin-dir   directory holding monolode, mononoke, scs_server, git_server,
#               lfs_server, admin, testtool and scsc
#   --work-dir  an empty or missing directory for the deployment, the clones
#               and the scrapes (default: a new temporary directory)
#
# Environment:
#   SL              Sapling client (default: sl)
#   GIT             git client (default: git)
#   PROMTOOL_IMAGE  a Prometheus container image, for example
#                   docker.io/prom/prometheus:v3.5.0, to run promtool from
#                   (see rules.sh). Without it and without promtool on PATH,
#                   only this directory's own parser checks the format and
#                   the alert rules are not checked.
#
# Needs curl and python3. Everything listens on loopback.

set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
OBSERVABILITY="$(dirname "$HERE")"
MONONOKE="$(dirname "$OBSERVABILITY")"
PROMCHECK="$HERE/promcheck.py"
# A command that runs promtool with its standard input attached, or nothing.
PROMTOOL=
if [[ -n "${PROMTOOL_IMAGE:-}" ]]; then
  PROMTOOL="${CONTAINER_RUNTIME:-podman} run --rm -i --network none --entrypoint promtool $PROMTOOL_IMAGE"
elif command -v promtool >/dev/null; then
  PROMTOOL=promtool
fi
SL="${SL:-sl}"
GIT="${GIT:-git}"
SERVICES=(slapi scs git lfs)

BIN_DIR=
WORK=
while [[ $# -gt 0 ]]; do
  case "$1" in
    --bin-dir) BIN_DIR="$2"; shift 2 ;;
    --work-dir) WORK="$2"; shift 2 ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
done
if [[ -z "$BIN_DIR" ]]; then
  echo "usage: $0 --bin-dir DIR [--work-dir DIR]" >&2
  exit 2
fi
BIN_DIR="$(cd "$BIN_DIR" && pwd)"
MONOLODE="$BIN_DIR/monolode"
if [[ -z "$WORK" ]]; then
  WORK="$(mktemp -d)"
fi
mkdir -p "$WORK"
WORK="$(cd "$WORK" && pwd)"
if [[ -n "$(ls -A "$WORK")" ]]; then
  echo "$WORK is not empty" >&2
  exit 2
fi

export MONOLODE_DIR="$WORK/deployment"
export HGRCPATH=
export GIT_AUTHOR_NAME="E2E" GIT_AUTHOR_EMAIL="e2e@example.com"
export GIT_COMMITTER_NAME="E2E" GIT_COMMITTER_EMAIL="e2e@example.com"

declare -A LAUNCHED=()
LOCK_PID=
cleanup() {
  local pid
  for pid in "${LAUNCHED[@]}" $LOCK_PID; do
    kill "$pid" 2>/dev/null || true
  done
  "$MONOLODE" stop >/dev/null 2>&1 || true
}
trap cleanup EXIT

step() { printf '\n== %s\n' "$*"; }
fail() { printf 'FAIL: %s\n' "$*" >&2; exit 1; }

metrics_addr() { cat "$MONOLODE_DIR/run/$1.metrics_addr"; }

# http_code URL [curl arguments]
http_code() {
  local url="$1"
  shift
  curl -s -o /dev/null -w '%{http_code}' --max-time 10 "$@" "$url" || true
}

expect_code() {
  local want="$1"
  shift
  local got
  got="$(http_code "$@")"
  [[ "$got" == "$want" ]] || fail "$* answered $got, expected $want"
}

scrape() {
  local dir="$WORK/scrape/$1"
  mkdir -p "$dir"
  local service
  for service in "${SERVICES[@]}"; do
    curl -sS --fail --max-time 30 "http://$(metrics_addr "$service")/metrics" > "$dir/$service.prom"
  done
}

validate() {
  local dir="$WORK/scrape/$1"
  python3 "$PROMCHECK" validate "$dir"/*.prom
  if [[ -n "$PROMTOOL" ]]; then
    local file out
    for file in "$dir"/*.prom; do
      # promtool exits 3 for lint findings (naming conventions); only a
      # parse failure is an error here.
      out="$($PROMTOOL check metrics < "$file" 2>&1)" || true
      if grep -q "error while linting" <<< "$out"; then
        printf '%s\n' "$out" >&2
        fail "promtool cannot parse $file"
      fi
      printf '%s: promtool parsed it; %s lint findings\n' "$file" "$(grep -c . <<< "$out" || true)"
    done
  fi
}

step "Create the deployment"
"$MONOLODE" init "$MONOLODE_DIR" --bin-dir "$BIN_DIR" --deployment e2e \
  --certs-dir "$MONONOKE/tests/integration/certs" \
  --just-knobs "$MONONOKE/common/mononoke_macros/test_just_knobs/just_knobs.json"
# Blobs in SQLite rather than in files: the SQL blobstore counts its
# operations, as the blobstores of a real deployment do; the file one does not.
python3 - "$MONOLODE_DIR/config/deployments/e2e.json" "$MONOLODE_DIR/data/sqlblob" <<'EOF'
import json
import sys

path, blobs = sys.argv[1:]
with open(path) as f:
    config = json.load(f)
config["storage"]["repodata"]["blobstore"] = {"blob_sqlite": {"path": blobs}}
with open(path, "w") as f:
    json.dump(config, f, indent=1)
EOF
"$MONOLODE" create-repo repo --hg
"$MONOLODE" create-repo gitrepo --git
printf 'A-B\n# bookmark: B main\n' | "$MONOLODE" testtool drawdag -R repo --derive-all
printf 'A-B\n# bookmark: B heads/main\n' | "$MONOLODE" testtool drawdag -R gitrepo --derive-all

step "Start the servers"
"$MONOLODE" start
"$MONOLODE" start lfs
"$MONOLODE" status

CERTS="$MONOLODE_DIR/certs"
tls_curl=(--cert "$CERTS/client0.crt" --key "$CERTS/client0.key" --cacert "$CERTS/root-ca.crt")
port() { sed 's/.*://' "$MONOLODE_DIR/run/$1.addr"; }

step "Health endpoints"
for service in "${SERVICES[@]}"; do
  addr="$(metrics_addr "$service")"
  [[ "$addr" == 127.0.0.1:* ]] || fail "$service metrics listener is on $addr, not loopback"
  expect_code 200 "http://$addr/healthz"
  expect_code 200 "http://$addr/readyz"
  expect_code 200 "http://$addr/metrics"
  for path in / /health_check /metrics/ /debug; do
    expect_code 404 "http://$addr$path"
  done
  expect_code 405 "http://$addr/metrics" -X POST
  echo "$service: /healthz 200, /readyz 200 ($(curl -s "http://$addr/readyz")), /metrics 200, other paths 404, POST 405"
done

step "Scrape before the load"
scrape before
validate before

step "git clone and push"
"$MONOLODE" clone gitrepo "$WORK/gitclone"
(
  cd "$WORK/gitclone"
  echo "from git" > e2e.txt
  "$GIT" add e2e.txt
  "$GIT" commit -q -m "e2e git commit"
  "$GIT" push origin HEAD:main
)

step "sl clone and push"
"$MONOLODE" clone repo "$WORK/slclone"
(
  cd "$WORK/slclone"
  "$SL" config --local ui.username "E2E <e2e@example.com>"
  echo "from sl" > e2e.txt
  "$SL" add e2e.txt
  "$SL" commit -m "e2e sl commit"
  "$SL" push --to main
)

step "SCS and LFS requests"
"$MONOLODE" scsc log --repo repo -B main > "$WORK/scsc.log"
head -4 "$WORK/scsc.log"
for _ in 1 2 3; do
  expect_code 200 "http://$(cat "$MONOLODE_DIR/run/lfs.addr")/health_check"
done

step "Requests that fail"
# A malformed SLAPI request, and a repo that does not exist for git and SCS.
client_info='x-client-info: {"request_info": {"entry_point": "CurlTest", "correlator": "e2e"}}'
echo "slapi malformed trees request: $(http_code "https://localhost:$(port slapi)/edenapi/repo/trees" \
  "${tls_curl[@]}" -H "$client_info" -X POST --data-binary garbage)"
echo "git unknown repo: $(http_code \
  "https://localhost:$(port git)/repos/git/ro/nosuchrepo.git/info/refs?service=git-upload-pack" \
  "${tls_curl[@]}")"
if "$MONOLODE" scsc log --repo nosuchrepo -B main > "$WORK/scsc-error.log" 2>&1; then
  fail "scsc succeeded for a repo that does not exist"
fi
echo "scs unknown repo: $(tail -1 "$WORK/scsc-error.log")"

step "Requests for repositories that do not exist"
# The name of a repository becomes a label only once the repository is found.
lfs_addr="$(cat "$MONOLODE_DIR/run/lfs.addr")"
lfs_batch() {
  http_code "http://$lfs_addr/$1/objects/batch" -X POST -H "$client_info" \
    -H 'Content-Type: application/vnd.git-lfs+json' -d '{"operation": "download", "objects": []}'
}
series() { curl -sS --fail "http://$(metrics_addr "$1")/metrics" | sed -n 's/^mononoke_stats_backend_series //p'; }
lfs_series="$(series lfs)"
git_series="$(series git)"
for n in $(seq 1 200); do
  lfs_batch "junk_$n" > /dev/null
  http_code "https://localhost:$(port git)/repos/git/ro/junk_$n.git/info/refs?service=git-upload-pack" \
    "${tls_curl[@]}" > /dev/null
done
echo "lfs batch for the real repository: $(lfs_batch repo)"
for service in "${SERVICES[@]}"; do
  if curl -sS --fail "http://$(metrics_addr "$service")/metrics" | grep -q junk_; then
    fail "$service exports a series for a repository that does not exist"
  fi
done
# The real repository's own series are the only new ones on the LFS server.
(( $(series lfs) - lfs_series <= 40 )) || fail "lfs: series grew from $lfs_series to $(series lfs)"
(( $(series git) - git_series <= 5 )) || fail "git: series grew from $git_series to $(series git)"
echo "400 requests for 200 unknown repositories: lfs $lfs_series -> $(series lfs) series, git $git_series -> $(series git)"

step "Scrape after the load"
scrape after
validate after
grep -q '^mononoke_lfs_request_method_requests_total{repo="repo"' "$WORK/scrape/after/lfs.prom" \
  || fail "lfs exports no per-repository series for the real repository"

step "Process and runtime metrics"
for service in "${SERVICES[@]}"; do
  pid="$(head -1 "$MONOLODE_DIR/run/$service.pid")"
  python3 - "$service" "http://$(metrics_addr "$service")/metrics" "/proc/$pid/status" <<'EOF'
import sys
import urllib.request

service, url, status = sys.argv[1:]
metrics = {}
for line in urllib.request.urlopen(url, timeout=30).read().decode().splitlines():
    if line and not line.startswith("#"):
        name, value = line.rsplit(" ", 1)
        metrics[name] = float(value)
with open(status) as f:
    rss = next(int(line.split()[1]) * 1024 for line in f if line.startswith("VmRSS:"))
exported = metrics["process_resident_memory_bytes"]
if abs(exported - rss) > 0.1 * rss:
    sys.exit(f"{service}: process_resident_memory_bytes is {exported:.0f}, VmRSS is {rss}")
age = metrics["mononoke_stats_backend_seconds_since_aggregation"]
if age > 10:
    sys.exit(f"{service}: stats were last aggregated {age}s ago")
print(f"{service}: resident memory {exported:.0f} bytes (VmRSS {rss}); stats aggregated {age}s ago")
EOF
done

step "Counters that moved"
moved() {
  local service="$1"
  shift
  echo "$service:"
  python3 "$PROMCHECK" moved "$WORK/scrape/before/$service.prom" "$WORK/scrape/after/$service.prom" "$@" \
    | sed 's/^/  /'
}
moved slapi \
  'mononoke_edenapi_request_method_requests_total' \
  'mononoke_edenapi_request_method_success_total' \
  'mononoke_edenapi_request_method_failure_4xx_total' \
  'mononoke_edenapi_request_method_duration_ms_count' \
  'mononoke_blobstore_get_total' \
  'mononoke_blobstore_put_total' \
  'mononoke_sql_telemetry_success_count' \
  'mononoke_sql_telemetry_query_success_count' \
  'process_cpu_seconds_total'
# The git server's SQL queries report no telemetry with SQLite, so its SQL
# check is on the stores that sit on SQL: bookmarks and the commit mapping.
moved git \
  'mononoke_git_request_method_requests_total' \
  'mononoke_git_request_method_success_total' \
  'mononoke_git_request_method_failure_4xx_total' \
  'mononoke_git_request_method_duration_ms_count' \
  'mononoke_blobstore_get_total' \
  'mononoke_blobstore_put_total' \
  'mononoke_(dbbookmarks|bonsai_git_mapping)_\w+_total' \
  'mononoke_rdv_fetch_completion_time_ms_count' \
  'process_cpu_seconds_total'
moved scs \
  'mononoke_scs_server_method_requests_total' \
  'mononoke_scs_server_method_request_errors_total' \
  'mononoke_scs_server_method_duration_ms_count' \
  'mononoke_scs_server_total_request_success_total' \
  'mononoke_blobstore_get_total' \
  'mononoke_sql_telemetry_success_count' \
  'process_cpu_seconds_total'
moved lfs \
  'mononoke_lfs_request_requests_total' \
  'mononoke_lfs_request_failure_4xx_total' \
  'process_cpu_seconds_total'

step "Server-side failures: the storage is locked"
# Hold an exclusive lock on the SQLite files in the directories given.
lock() {
  mkfifo "$WORK/lock.fifo"
  python3 "$HERE/lock_sqlite.py" "$@" < "$WORK/lock.fifo" > "$WORK/lock.out" &
  LOCK_PID=$!
  exec 9> "$WORK/lock.fifo"
  for _ in $(seq 1 600); do
    grep -q '^locked' "$WORK/lock.out" && return
    kill -0 "$LOCK_PID" 2>/dev/null || fail "could not lock $*"
    sleep 0.1
  done
  fail "could not lock $* within a minute"
}
unlock() {
  exec 9>&-
  wait "$LOCK_PID" || true
  LOCK_PID=
  rm -f "$WORK/lock.fifo" "$WORK/lock.out"
}
# must_fail NAME COMMAND...: the command has to fail; its last line is shown.
must_fail() {
  local name="$1"
  shift
  if "$@" > "$WORK/$name.log" 2>&1; then
    fail "$name succeeded although the storage is locked"
  fi
  echo "$name: $(tail -1 "$WORK/$name.log" | cut -c1-200)"
}
changed() {
  local service="$1" from="$2" to="$3"
  shift 3
  echo "$service:"
  python3 "$PROMCHECK" moved "$WORK/scrape/$from/$service.prom" "$WORK/scrape/$to/$service.prom" "$@" \
    | sed 's/^/  /'
}

lock "$MONOLODE_DIR/data/sqlblob/blobs"
must_fail blobs-locked-slclone "$MONOLODE" clone repo "$WORK/blobs-locked-slclone"
unlock
scrape blobs-locked
validate blobs-locked
changed slapi after blobs-locked \
  'mononoke_blobstore_get_err_total' \
  'mononoke_edenapi_request_method_failure_(5xx|mid_response)_total'

lock "$MONOLODE_DIR/data/sqlite"
must_fail db-locked-slclone "$MONOLODE" clone repo "$WORK/db-locked-slclone"
must_fail db-locked-gitclone "$MONOLODE" clone gitrepo "$WORK/db-locked-gitclone"
must_fail db-locked-scsc "$MONOLODE" scsc log --repo repo -B main
unlock
scrape db-locked
validate db-locked
changed slapi blobs-locked db-locked \
  'mononoke_sql_telemetry_error_total' \
  'mononoke_sql_telemetry_query_error_total' \
  'mononoke_edenapi_request_method_failure_(5xx|mid_response)_total'
changed git blobs-locked db-locked \
  'mononoke_sql_telemetry_error_total' \
  'mononoke_git_request_method_failure_5xx_total'
changed scs blobs-locked db-locked \
  'mononoke_sql_telemetry_error_total' \
  'mononoke_scs_server_total_request_internal_failure_total'

step "Server-side failures: every blobstore read fails"
mkdir -p "$WORK/relaunch"

# Take over SERVICE from monolode: keep its command line and environment so
# that it can be started by hand with extra arguments.
capture() {
  local service="$1" pid
  pid="$(head -1 "$MONOLODE_DIR/run/$service.pid")"
  cat "/proc/$pid/cmdline" > "$WORK/relaunch/$service.cmdline"
  cat "/proc/$pid/environ" > "$WORK/relaunch/$service.environ"
  "$MONOLODE" stop "$service" >/dev/null
}

# launch SERVICE [EXTRA ARGUMENTS]: stdout and stderr go to separate files.
# An extra --scuba-log-file replaces the one monolode gave.
launch() {
  local service="$1" all args=() envs i
  shift
  mapfile -d '' all < "$WORK/relaunch/$service.cmdline"
  mapfile -d '' envs < "$WORK/relaunch/$service.environ"
  for ((i = 0; i < ${#all[@]}; i++)); do
    if [[ "${all[i]}" == --scuba-log-file && " $* " == *" --scuba-log-file "* ]]; then
      i=$((i + 1))
    else
      args+=("${all[i]}")
    fi
  done
  rm -f "$MONOLODE_DIR/run/$service.addr" "$MONOLODE_DIR/run/$service.metrics_addr"
  env -i "${envs[@]}" "${args[@]}" "$@" \
    > "$WORK/relaunch/$service.stdout" 2> "$WORK/relaunch/$service.stderr" &
  LAUNCHED[$service]=$!
}

wait_ready() {
  local service="$1" code seen_starting=0
  for _ in $(seq 1 6000); do
    kill -0 "${LAUNCHED[$service]}" 2>/dev/null \
      || fail "$service exited while starting: $(tail -5 "$WORK/relaunch/$service.stderr")"
    if [[ -s "$MONOLODE_DIR/run/$service.metrics_addr" ]]; then
      code="$(http_code "http://$(metrics_addr "$service")/readyz")"
      if [[ "$code" == 503 ]]; then
        seen_starting=$((seen_starting + 1))
      elif [[ "$code" == 200 && -s "$MONOLODE_DIR/run/$service.addr" ]]; then
        echo "$service: started; /readyz answered 503 $seen_starting times, then 200"
        return
      fi
    fi
    sleep 0.02
  done
  fail "$service did not become ready"
}

for service in "${SERVICES[@]}"; do
  capture "$service"
done
for service in slapi git scs; do
  launch "$service" --blobstore-read-chaos-rate 1
done
for service in slapi git scs; do
  wait_ready "$service"
done
if "$MONOLODE" clone gitrepo "$WORK/failing-gitclone" > "$WORK/failing-gitclone.log" 2>&1; then
  fail "git clone succeeded without a working blobstore"
fi
echo "git clone: $(tail -1 "$WORK/failing-gitclone.log")"
if "$MONOLODE" clone repo "$WORK/failing-slclone" > "$WORK/failing-slclone.log" 2>&1; then
  fail "sl clone succeeded without a working blobstore"
fi
echo "sl clone: $(tail -1 "$WORK/failing-slclone.log" | cut -c1-200)"
if "$MONOLODE" scsc log --repo repo -B main > "$WORK/failing-scsc.log" 2>&1; then
  fail "scsc succeeded without a working blobstore"
fi
echo "scsc: $(tail -1 "$WORK/failing-scsc.log" | cut -c1-200)"
mkdir -p "$WORK/scrape/failing"
for service in slapi git scs; do
  curl -sS --fail --max-time 30 "http://$(metrics_addr "$service")/metrics" > "$WORK/scrape/failing/$service.prom"
  kill -TERM "${LAUNCHED[$service]}"
done
wait
LAUNCHED=()
python3 "$PROMCHECK" validate "$WORK"/scrape/failing/*.prom
failed() {
  local service="$1"
  shift
  echo "$service:"
  python3 "$PROMCHECK" moved "$WORK/scrape/before/$service.prom" "$WORK/scrape/failing/$service.prom" "$@" \
    | sed 's/^/  /'
}
failed slapi 'mononoke_edenapi_request_method_failure_(5xx|mid_response)_total'
failed git 'mononoke_git_request_packfile_read_error_total'
failed scs 'mononoke_scs_server_method_internal_errors_total' \
  'mononoke_scs_server_total_request_internal_failure_total'

step "Metric names used by the dashboard and the alert rules"
python3 "$PROMCHECK" names \
  --scrape "$WORK"/scrape/after/*.prom "$WORK"/scrape/failing/*.prom "$WORK"/scrape/db-locked/*.prom \
  --expected-on-error "$HERE/expected_on_error.txt" \
  --deployment-specific "$HERE/deployment_specific.txt" --without mysql \
  --used "$OBSERVABILITY"/grafana/*.json "$OBSERVABILITY"/prometheus/*.yml

step "Alert rules"
if [[ -n "$PROMTOOL" ]]; then
  bash "$HERE/rules.sh"
else
  echo "skipped: no promtool (set PROMTOOL_IMAGE)"
fi

step "Readiness during shutdown; JSON logs; request samples on stdout"

# Send SIGTERM and require /readyz to answer 503 while the process is alive.
check_drain() {
  local service="$1" addr body code seen_stopping=0 last=
  local pid="${LAUNCHED[$service]}"
  addr="$(metrics_addr "$service")"
  kill -TERM "$pid"
  local started=$SECONDS
  while kill -0 "$pid" 2>/dev/null; do
    body="$(curl -s --max-time 5 -w ' %{http_code}' "http://$addr/readyz" || true)"
    code="${body##* }"
    if [[ "$code" == 503 && "$body" == stopping* ]]; then
      seen_stopping=$((seen_stopping + 1))
      last="$(http_code "http://$addr/healthz")"
    elif [[ "$code" == 200 ]]; then
      fail "$service /readyz answered 200 after SIGTERM"
    fi
    (( SECONDS - started < 120 )) || fail "$service did not exit within 120 seconds of SIGTERM"
    sleep 0.2
  done
  wait "$pid" 2>/dev/null || true
  unset "LAUNCHED[$service]"
  (( seen_stopping > 0 )) || fail "$service exited without /readyz ever answering 503"
  echo "$service: after SIGTERM, /readyz answered 503 'stopping' $seen_stopping times (/healthz $last) until the process exited $((SECONDS - started))s later"
}

# Print the number of lines of FILE, all of which must be JSON objects.
json_lines() {
  python3 -c '
import json
import sys

count = 0
with open(sys.argv[1]) as f:
    for number, line in enumerate(f, 1):
        try:
            value = json.loads(line)
        except ValueError:
            sys.exit(f"{sys.argv[1]}:{number}: not JSON: {line[:200]!r}")
        if not isinstance(value, dict):
            sys.exit(f"{sys.argv[1]}:{number}: not an object")
        count += 1
if count == 0:
    sys.exit(f"{sys.argv[1]}: empty")
print(count)
' "$1"
}

# A credential in a query string must not reach the logs or the samples.
SECRET=e2e-secret-value
no_secret() {
  local service="$1"
  if grep -l "$SECRET" "$WORK/relaunch/$service.stdout" "$WORK/relaunch/$service.stderr"; then
    fail "$service logged a credential from a query string"
  fi
}

# SLAPI: JSON process logs on stderr, request samples on stdout.
# monolode runs it at debug level, where every request line is logged.
launch slapi --shutdown-grace-period 4 --log-format json --scuba-log-file /dev/stdout
wait_ready slapi
expect_code 200 "https://localhost:$(port slapi)/edenapi/repo/capabilities?token=$SECRET" "${tls_curl[@]}" -H "$client_info"
check_drain slapi
echo "slapi: stderr is $(json_lines "$WORK/relaunch/slapi.stderr") JSON log lines, stdout is $(json_lines "$WORK/relaunch/slapi.stdout") JSON request samples"
grep -q 'token=REDACTED' "$WORK/relaunch/slapi.stdout" || fail "slapi: the request with a token is not among the samples"
grep -q 'token=REDACTED' "$WORK/relaunch/slapi.stderr" || fail "slapi: the request with a token is not in the process log"
no_secret slapi

launch scs --shutdown-grace-period 4
wait_ready scs
check_drain scs

launch lfs --shutdown-grace-period 4 --scuba-log-file /dev/stdout
wait_ready lfs
echo "lfs batch with a token: $(http_code "http://$(cat "$MONOLODE_DIR/run/lfs.addr")/repo/objects/batch?token=$SECRET" \
  -X POST -H "$client_info" -H 'Content-Type: application/vnd.git-lfs+json' -d '{"operation": "download", "objects": []}')"
check_drain lfs
grep -q 'token=REDACTED' "$WORK/relaunch/lfs.stdout" || fail "lfs: the request with a token is not among the samples"
grep -q 'token=REDACTED' "$WORK/relaunch/lfs.stderr" || fail "lfs: the request with a token is not in the request log"
no_secret lfs

# Git: the same two streams, with a repository name made to break out of a
# line. The git server exits as soon as no request is in flight, so hold one
# open.
launch git --log-format json --scuba-log-file /dev/stdout
wait_ready git
forged='evil%22%0A%7B%22level%22%3A%22ERROR%22%7D'
echo "git request for a forged repository name: $(http_code \
  "https://localhost:$(port git)/repos/git/ro/$forged.git/info/refs?service=git-upload-pack&token=$SECRET" \
  "${tls_curl[@]}")"
curl -s -o /dev/null --max-time 30 "${tls_curl[@]}" -H 'x-fb-healthcheck-wait-time-seconds: 4' \
  "https://localhost:$(port git)/health_check" &
HELD=$!
sleep 1
check_drain git
wait "$HELD" || true
echo "git: stderr is $(json_lines "$WORK/relaunch/git.stderr") JSON log lines, stdout is $(json_lines "$WORK/relaunch/git.stdout") JSON request samples"
grep -q 'token=REDACTED' "$WORK/relaunch/git.stdout" || fail "git: the request with a token is not among the samples"
grep -q 'Encountered error' "$WORK/relaunch/git.stderr" || fail "git: the failed request is not in the process log"
no_secret git

step "All checks passed"
echo "Scrapes and logs are in $WORK"
