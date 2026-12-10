#!/bin/bash
# Run the real servers on this machine from a rendered config bundle, and
# take them through what a deployment must do: a Git push, clone and push
# again; a first push to an empty Sapling repo; an LFS upload and download;
# a refusal of a caller the ACL does not name; a graceful stop.
#
#   smoke.sh BIN_DIR [WORK_DIR]
#
# BIN_DIR holds mononoke, git_server, lfs_server and admin. Storage is files
# and SQLite under WORK_DIR; everything listens on loopback, with the tree's
# test certificates. Callers log in with tokens when the servers have token
# login, as the chart sets them up, and with client certificates when not.
# Uses git and sl from PATH (or $GIT and $SL), and the production knob file
# (or $KNOBS).
#
# The servers get the flags the chart gives them. Three settings follow the
# environment:
#   BEHIND_PROXY=1      as behind a load balancer that ends the clients' TLS
#                       (--auth-behind-tls-proxy); otherwise the limit on
#                       failed logins is off, as in the chart's local values.
#   CACHE_GB=N          an in-process cache of N GiB, as the chart's
#                       cacheSizeGb. Only for servers built with that cache:
#                       others abort at startup when given one.
#   BOOKMARK_WARMING=1  as the chart's common.bookmarkCacheWarming: refs are
#                       listed from the servers' own copy, and the script
#                       waits for pushes to show up, or asks with the request
#                       headers of clients/README.md.
#
# To use other storage (MySQL, an object store), name a file holding the
# `storage` section of the config input in $STORAGE, and in $PREPARE a
# command that makes the storage ready: it is run with the rendered bundle's
# directory once, before the servers start (README.md has an example).
# Binaries without `admin bootstrap-repo` need the Git repo prepared by
# other means: by this script when the metadata is in SQLite, else by the
# command named in $BOOTSTRAP, run after $PREPARE.
set -euo pipefail

bin=$(cd "$1" && pwd)
here=$(cd "$(dirname "$0")" && pwd)
deploy=$(dirname "$here")
certs=$(cd "$deploy/../tests/integration/certs" && pwd)
work=${2:-$(mktemp -d)}
git=${GIT:-git}
sl=${SL:-sl}
export no_proxy=localhost,127.0.0.1 NO_PROXY=localhost,127.0.0.1
unset http_proxy https_proxy HTTP_PROXY HTTPS_PROXY

for name in KNOBS STORAGE; do
    [ -z "${!name:-}" ] || declare "$name=$(realpath "${!name}")"
done
work=$(realpath -m "$work")
# git and sl adopt the nearest enclosing repository: work outside any.
dir=$work
while [ "$dir" != / ]; do
    for marker in .git .sl .hg; do
        if [ -e "$dir/$marker" ]; then
            echo "smoke.sh: $work is inside the repository at $dir; use a directory outside any" >&2
            exit 2
        fi
    done
    dir=$(dirname "$dir")
done
mkdir -p "$work"/{data/blobs,data/mutable_blobs,data/sqlite,logs,client}
cd "$work"
pids=()
stop() { [ ${#pids[@]} -eq 0 ] || kill "${pids[@]}" 2> /dev/null || true; wait 2> /dev/null || true; pids=(); }
trap stop EXIT
fail() { echo "FAILED: $*" >&2; exit 1; }
step() { echo "ok: $*"; }

if "$bin/git_server" --help 2>&1 | grep -q -- --auth-token-file; then login=token; else login=certificate; fi
# Three callers: one who may write, one who may only read, and one the ACL
# does not name.
if [ $login = token ]; then
    member=USER:alice reader=USER:rita
else
    member="X509_SUBJECT_NAME:CN=client0,O=Mononoke,C=US,ST=CA"
    reader="X509_SUBJECT_NAME:CN=client2,O=Mononoke,C=US,ST=CA"
fi

# The standalone example, with storage here and one user.
python3 - "$deploy/config/examples/standalone.json" "$work" "$member" "$reader" "${STORAGE:-}" \
    > "$work/input.json" << 'PYTHON'
import json, sys
spec = json.load(open(sys.argv[1]))
work, member, reader, storage = sys.argv[2:]
if storage:
    spec["storage"] = json.load(open(storage))
else:
    spec["storage"] = {
        "blobstore": {"blob_files": {"path": f"{work}/data/blobs"}},
        "mutable_blobstore": {"blob_files": {"path": f"{work}/data/mutable_blobs"}},
        "metadata": {"local": {"local_db_path": f"{work}/data/sqlite"}},
    }
# Where the SQLite file will be, if the metadata is in one.
local = spec["storage"].get("metadata", {}).get("local")
open(f"{work}/sqlite-dir", "w").write(local["local_db_path"] if local else "")
actions = {"read": [member, reader], "write": [member]}
spec["acls"] = {"repos": {"default": {"actions": actions}}}
print(json.dumps(spec, indent=2))
PYTHON
python3 "$deploy/config/render_config.py" render "$work/input.json" --out "$work/bundle" \
    ${KNOBS:+--knobs "$KNOBS"} > /dev/null
python3 "$deploy/config/render_config.py" validate "$work/bundle" --admin "$bin/admin" > /dev/null
step "the admin tool loads the rendered bundle"
if [ -n "${PREPARE:-}" ]; then
    "$PREPARE" "$work/bundle" > "$work/logs/prepare.log" 2>&1 || fail "$PREPARE; see $work/logs/prepare.log"
    step "the storage is ready ($(basename "$PREPARE"))"
fi

config=(--config "$work/bundle/config" --deployment standalone
    --local-configerator-path "$work/bundle/configerator" --just-knobs-config-path just_knobs.json
    --acl-file "$work/bundle/acls.json")
# One-off tools run without a cache, as the chart's bootstrap Job does.
tool=("${config[@]}" --cache-mode=disabled)
if [ -n "${CACHE_GB:-}" ]; then
    cache=(--cache-mode=local-only "--cache-size-gb=$CACHE_GB")
else
    cache=(--cache-mode=disabled)
fi
warming=${BOOKMARK_WARMING:-}
flags=("${config[@]}" "${cache[@]}" --runtime-threads 4
    --tls-certificate "$certs/localhost.crt" --tls-private-key "$certs/localhost.key"
    --tls-ca "$certs/root-ca.crt" --shutdown-timeout 10)
if [ $login = token ]; then
    # Tokens as an operator makes them: the token for the user, its entry for the file.
    mint() { "$bin/admin" "${tool[@]}" token mint --user "$1" --json 2> /dev/null; }
    for user in alice rita mallory; do mint $user > "$work/client/$user.json"; done
    python3 - "$work" << 'PYTHON'
import json, sys
work = sys.argv[1]
users = ("alice", "rita", "mallory")
minted = [json.load(open(f"{work}/client/{user}.json")) for user in users]
json.dump({"tokens": [m["entry"] for m in minted]}, open(f"{work}/tokens.json", "w"))
for user, m in zip(users, minted):
    open(f"{work}/client/{user}.token", "w").write(m["token"])
PYTHON
    member_token=$(cat "$work/client/alice.token") reader_token=$(cat "$work/client/rita.token")
    other_token=$(cat "$work/client/mallory.token")
    flags+=(--disable-mtls --auth-token-file "$work/tokens.json")
    if [ -n "${BEHIND_PROXY:-}" ]; then
        flags+=(--auth-behind-tls-proxy)
    else
        # Every caller here has one address, and some log in wrongly on purpose.
        flags+=(--auth-failed-login-limit 0)
    fi
    step "admin token mint makes tokens and their entries"
fi

# curl as the member, the reader, the other caller, or with no credentials.
as() {
    who=$1
    shift
    set -- -s --max-time 10 --cacert "$certs/root-ca.crt" "$@"
    if [ $login = token ]; then
        case $who in
            member) set -- -H "Authorization: Bearer $member_token" "$@" ;;
            reader) set -- -H "Authorization: Bearer $reader_token" "$@" ;;
            other) set -- -H "Authorization: Bearer $other_token" "$@" ;;
        esac
    else
        case $who in
            member) set -- --cert "$certs/client0.crt" --key "$certs/client0.key" "$@" ;;
            reader) set -- --cert "$certs/client2.crt" --key "$certs/client2.key" "$@" ;;
            other) set -- --cert "$certs/client1.crt" --key "$certs/client1.key" "$@" ;;
        esac
    fi
    curl "$@"
}

free_port() { python3 -c "import socket; s = socket.socket(); s.bind(('127.0.0.1', 0)); print(s.getsockname()[1])"; }
slapi_port=$(free_port) git_port=$(free_port) lfs_port=$(free_port)
# The metrics and health listener, and JSON logs, as the chart starts the
# servers when they have them.
if "$bin/git_server" --help 2>&1 | grep -q -- --metrics-host-port; then metrics=yes; else metrics=no; fi
slapi_ops=$(free_port) git_ops=$(free_port) lfs_ops=$(free_port)
ops() { [ $metrics = no ] || echo "--metrics-host-port 127.0.0.1:$1 --log-format json"; }
# mononoke and git_server read refs and bookmarks from the database, unless
# told to keep a copy.
refs() { [ -n "$warming" ] || echo --disable-bookmark-cache-warming; }
start() {
    # shellcheck disable=SC2046
    "$bin/mononoke" "${flags[@]}" --service SLAPI_SERVER $(refs) --listening-host-port "127.0.0.1:$slapi_port" \
        --shutdown-grace-period 2 $(ops "$slapi_ops") >> "$work/logs/mononoke.log" 2>&1 &
    pids+=($!)
    # shellcheck disable=SC2046
    "$bin/git_server" "${flags[@]}" --service GIT_SERVER $(refs) --listen-host 127.0.0.1 --listen-port "$git_port" \
        $(ops "$git_ops") >> "$work/logs/git_server.log" 2>&1 &
    pids+=($!)
    # shellcheck disable=SC2046
    "$bin/lfs_server" "${flags[@]}" --service LFS_SERVER --listen-host 127.0.0.1 --listen-port "$lfs_port" \
        --shutdown-grace-period 2 --dont-require-client-info $(ops "$lfs_ops") \
        --live-config scm/mononoke/lfs_server/lfs_server "https://localhost:$lfs_port/" \
        >> "$work/logs/lfs_server.log" 2>&1 &
    pids+=($!)
    for port in $slapi_port $git_port $lfs_port; do
        tries=0
        until [ "$(as member "https://localhost:$port/health_check" || true)" = "I_AM_ALIVE" ]; do
            tries=$((tries + 1))
            [ $tries -lt 120 ] || fail "nothing healthy on port $port; see $work/logs"
            sleep 1
        done
    done
}

# What the chart's bootstrap Job does once the servers run: without it the
# git server refuses pushes and advertises no HEAD.
bootstrap() {
    "$bin/admin" "${tool[@]}" bootstrap-repo --all-repos --default-branch main \
        > "$work/logs/bootstrap.log" 2>&1 || fail "admin bootstrap-repo; see $work/logs/bootstrap.log"
}
sqlite_dir=$(cat "$work/sqlite-dir")
if "$bin/admin" "${tool[@]}" bootstrap-repo --help > /dev/null 2>&1; then
    start
    bootstrap
    # A second run finds nothing to do.
    bootstrap
    # The git server reads HEAD when it opens a repo, unless the knob
    # disable_git_symbolic_refs_caching is on, as it is in the production file.
    step "admin bootstrap-repo prepares the Git repo, twice without harm"
elif [ -n "${BOOTSTRAP:-}" ]; then
    "$BOOTSTRAP" > "$work/logs/bootstrap.log" 2>&1 || fail "$BOOTSTRAP; see $work/logs/bootstrap.log"
    start
    step "these binaries have no admin bootstrap-repo: $(basename "$BOOTSTRAP") prepared the Git repo"
elif [ -n "$sqlite_dir" ]; then
    # Binaries from before `admin bootstrap-repo`: write its two rows by
    # hand. SQLite gets its tables when a server first opens the repos.
    start
    stop
    python3 - "$sqlite_dir" << 'PYTHON'
import sqlite3, sys
db = sqlite3.connect(f"{sys.argv[1]}/sqlite_dbs", timeout=30)
db.execute(
    "INSERT OR IGNORE INTO git_repositories_source_of_truth (repo_id, repo_name, source_of_truth) "
    "VALUES (1, CAST('app' AS BLOB), 'mononoke')"
)
db.execute(
    "INSERT OR IGNORE INTO git_symbolic_refs (repo_id, symref_name, ref_name, ref_type) "
    "VALUES (1, 'HEAD', 'main', 'branch')"
)
db.commit()
PYTHON
    start
    step "these binaries have no admin bootstrap-repo: its rows were written by hand"
else
    fail "these binaries have no admin bootstrap-repo: name a command that prepares the Git repo in BOOTSTRAP"
fi
step "mononoke, git_server and lfs_server are healthy with the production knob file ($login login)"
if [ $metrics = yes ]; then
    # What the chart's probes and a scraper ask.
    for port in $slapi_ops $git_ops $lfs_ops; do
        [ "$(curl -s --max-time 5 "http://127.0.0.1:$port/readyz")" = ready ] || fail "port $port: not ready"
        [ "$(curl -s --max-time 5 "http://127.0.0.1:$port/healthz")" = ok ] || fail "port $port: not healthy"
        curl -s --max-time 5 "http://127.0.0.1:$port/metrics" | grep -q '^mononoke_build_info' ||
            fail "port $port: no build information among the metrics"
    done
    head -n 1 "$work/logs/git_server.log" | python3 -c "import json, sys; json.loads(sys.stdin.readline())" ||
        fail "the log is not JSON lines"
    step "the metrics listeners answer /readyz, /healthz and /metrics; logs are JSON"
fi
if [ $login = token ]; then
    # What a kubelet or a load balancer sees, and what a stranger does.
    for port in $slapi_port $git_port $lfs_port; do
        [ "$(as nobody "https://localhost:$port/health_check")" = "I_AM_ALIVE" ] ||
            fail "port $port: no health check without credentials"
    done
    for request in "$git_port/repos/git/ro/app.git/info/refs?service=git-upload-pack" \
        "$slapi_port/edenapi/tools%2Fbuild/bookmarks2" "$lfs_port/tools%2Fbuild/objects/batch"; do
        code=$(as nobody -o /dev/null -w '%{http_code}' -X POST "https://localhost:$request")
        [ "$code" = 401 ] || fail "$request without a token got $code, not 401"
    done
    step "health checks need no credentials; a request without a token gets 401"
    # A client certificate in a request header, as a proxy would forward
    # one, is not a login.
    header_cert=$(python3 -c "import sys, urllib.parse; print(urllib.parse.quote(open(sys.argv[1]).read()))" "$certs/client0.crt")
    for request in "$slapi_port/edenapi/tools%2Fbuild/bookmarks2" \
        "$git_port/repos/git/ro/app.git/info/refs?service=git-upload-pack"; do
        for header in x-amzn-mtls-clientcert-leaf x-client-cert x-forwarded-client-cert; do
            code=$(as nobody -o /dev/null -w '%{http_code}' -X POST -H "$header: $header_cert" "https://localhost:$request")
            [ "$code" = 401 ] || fail "$request with a certificate in $header got $code, not 401"
        done
    done
    step "a client certificate in a request header is not a login${BEHIND_PROXY:+ (behind a TLS proxy)}"
fi

# Git: the repo `app`.
gitconfig() {
    scope=https://localhost:$git_port
    $git config --file "$1" "http.$scope/.sslCAInfo" "$certs/root-ca.crt"
    $git config --file "$1" user.name "Smoke Test"
    $git config --file "$1" user.email smoke@example.com
    if [ $login = token ]; then
        # As clients/README.md has it for automation: the token comes from
        # the environment and is written nowhere.
        # shellcheck disable=SC2016
        $git config --file "$1" "credential.$scope.helper" \
            '!f() { test "$1" = get && echo username=token && echo "password=$MONONOKE_TOKEN"; }; f'
    else
        $git config --file "$1" "http.$scope/.sslCert" "$certs/$2.crt"
        $git config --file "$1" "http.$scope/.sslKey" "$certs/$2.key"
    fi
}
gitconfig "$work/client/gitconfig" client0
gitconfig "$work/client/gitconfig-reader" client2
gitconfig "$work/client/gitconfig-other" client1
export GIT_CONFIG_GLOBAL=$work/client/gitconfig GIT_CONFIG_NOSYSTEM=1 GIT_TERMINAL_PROMPT=0
export MONONOKE_TOKEN=${member_token:-}
url=https://localhost:$git_port/repos/git/ro/app.git
# A push is listed the moment it returns: the servers read refs from the
# database. With BOOKMARK_WARMING they list it once their copy, refreshed
# every 5 seconds, has it.
wait_for_ref() {
    if [ -z "$warming" ]; then
        $git ls-remote "$url" 2> /dev/null | grep -q "^$1" ||
            fail "the git server does not list $1 straight after the push"
        return 0
    fi
    for _ in $(seq 1 30); do
        if $git ls-remote "$url" 2> /dev/null | grep -q "^$1"; then return 0; fi
        sleep 1
    done
    fail "the git server never listed $1"
}
$git init -q -b main "$work/client/work"
(cd "$work/client/work" && echo hello > README.md && $git add README.md && $git commit -q -m first &&
    $git push -q "$url" HEAD:refs/heads/main) || fail "git push to the empty repo"
wait_for_ref "$($git -C "$work/client/work" rev-parse HEAD)"
$git ls-remote --symref "$url" | grep -q "^ref: refs/heads/main[[:space:]]HEAD" || fail "HEAD is not advertised"
$git clone -q "$url" "$work/client/clone" 2> /dev/null
[ "$(cat "$work/client/clone/README.md")" = hello ] || fail "the clone has no checkout"
(cd "$work/client/clone" && echo more > more.txt && $git add more.txt && $git commit -q -m second &&
    $git push -q origin HEAD:main) || fail "git push from a clone"
wait_for_ref "$($git -C "$work/client/clone" rev-parse HEAD)"
(cd "$work/client/clone" && $git tag -a v1 -m "first release" && $git push -q origin v1) ||
    fail "git push of an annotated tag"
wait_for_ref "$($git -C "$work/client/clone" rev-parse v1)"
if [ -z "$warming" ]; then
    step "git: push to an empty repo, clone with HEAD on main, push again, push a tag; each listed at once"
else
    step "git: push to an empty repo, clone with HEAD on main, push again, push a tag"
    # The two request headers that get a client its own push back at once,
    # without the wait above (clients/README.md).
    commit() { (cd "$work/client/clone" && echo "$1" > "$1.txt" && $git add "$1.txt" && $git commit -q -m "$1"); }
    listed() { grep -q "^$($git -C "$work/client/clone" rev-parse HEAD)"; }
    commit third
    $git -C "$work/client/clone" -c http.extraHeader="x-git-read-after-write-consistency: 1" push -q origin HEAD:main ||
        fail "git push with the read-after-write header"
    $git ls-remote "$url" | listed || fail "a push that waited for the servers' copy is not listed at once"
    commit fourth
    $git -C "$work/client/clone" push -q origin HEAD:main || fail "git push"
    $git -c http.extraHeader="x-git-bypass-bookmark-cache: 1" ls-remote "$url" | listed ||
        fail "a listing that reads the database does not have the push"
    wait_for_ref "$($git -C "$work/client/clone" rev-parse HEAD)"
    step "git: with the servers' own copy of the refs, a push or a listing can ask to see the push at once"
fi
if MONONOKE_TOKEN=${other_token:-} GIT_CONFIG_GLOBAL=$work/client/gitconfig-other \
    $git ls-remote "$url" > /dev/null 2>&1; then
    fail "git served a caller outside the ACL"
fi
# Pushing takes write access; read access is for reading.
as_reader() { MONONOKE_TOKEN=${reader_token:-} GIT_CONFIG_GLOBAL=$work/client/gitconfig-reader "$@"; }
as_reader "$git" ls-remote "$url" > /dev/null 2>&1 || fail "git refused a caller with read access"
if (cd "$work/client/clone" &&
    as_reader "$git" push -q origin HEAD:refs/heads/by-reader v1:refs/tags/by-reader) > /dev/null 2>&1; then
    fail "git took a push from a caller with read access only"
fi
[ -z "$warming" ] || sleep 6
if $git ls-remote "$url" | grep -q by-reader; then fail "a refused push left a ref behind"; fi
step "git: a caller outside the ACL is refused, and one with read access cannot push"

# LFS: the repo `tools/build`, whose name needs escaping in the URL.
lfs=https://localhost:$lfs_port/tools%2Fbuild
head -c 4096 /dev/urandom > "$work/client/object"
oid=$(sha256sum "$work/client/object" | cut -d' ' -f1)
batch() {
    as "$1" -H "Accept: application/vnd.git-lfs+json" -H "Content-Type: application/vnd.git-lfs+json" \
        "${@:3}" -d "{\"operation\":\"$2\",\"transfers\":[\"basic\"],\"objects\":[{\"oid\":\"$oid\",\"size\":4096}]}" \
        "$lfs/objects/batch"
}
href() { python3 -c "import json, sys; print(json.load(sys.stdin)['objects'][0]['actions']['$1']['href'])"; }
as member -o /dev/null -X PUT --data-binary "@$work/client/object" "$(batch member upload | href upload)"
[ "$(as member "$(batch member download | href download)" | sha256sum | cut -d' ' -f1)" = "$oid" ] ||
    fail "the LFS object did not come back"
[ "$(batch other download -o /dev/null -w '%{http_code}')" = 403 ] || fail "LFS served a caller outside the ACL"
[ "$(batch reader download -o /dev/null -w '%{http_code}')" = 200 ] || fail "LFS refused a caller with read access"
# A new object, from the caller who may only read: the upload itself is refused.
head -c 4096 /dev/urandom > "$work/client/object"
oid=$(sha256sum "$work/client/object" | cut -d' ' -f1)
code=$(as reader -o /dev/null -w '%{http_code}' -X PUT --data-binary "@$work/client/object" \
    "$(batch reader upload | href upload)")
[ "$code" = 403 ] || fail "LFS took an upload from a caller with read access only ($code)"
step "lfs: upload, download, a refusal outside the ACL, no upload with read access only"

# Sapling: the repo `tools/build`, empty. The client configuration is
# clients/saplingrc as a user fills it in.
{
    fill="s/sl\.example\.com/localhost:$slapi_port/; s/^mononoke.prefix = .*/mononoke.prefix = localhost/"
    if [ $login = token ]; then
        sed -e "s/TOKEN/$member_token/; $fill" "$deploy/clients/saplingrc"
    else
        sed -e "/^headers = /d; $fill" "$deploy/clients/saplingrc"
    fi
    # The test certificates come from a private CA, which sl wants named.
    printf '[auth]\nmononoke.cacerts = %s\n' "$certs/root-ca.crt"
    [ $login = token ] ||
        printf 'mononoke.cert = %s\nmononoke.key = %s\n' "$certs/client0.crt" "$certs/client0.key"
    printf '[ui]\nusername = Smoke Test <smoke@example.com>\n'
    printf '[remotefilelog]\ncachepath = %s\n' "$work/client/cache"
    printf '[fsmonitor]\nmode = off\n'
} > "$work/client/saplingrc"
export HGRCPATH=
sl_url=mononoke://localhost:$slapi_port/tools/build
sapling() { $sl --configfile "$work/client/saplingrc" "$@"; }
sapling clone -q "$sl_url" "$work/client/sl" > "$work/logs/sl-clone.log" 2>&1 ||
    fail "sl clone of the empty repo; see $work/logs/sl-clone.log"
(cd "$work/client/sl" && echo one > one.txt && sapling add one.txt && sapling commit -m first &&
    sapling push --to main --create) > "$work/logs/sl-push.log" 2>&1 ||
    fail "sl push --to main --create; see $work/logs/sl-push.log"
pushed=$(cd "$work/client/sl" && sapling log -r . -T '{node}')
# At once, unless the server lists bookmarks from its own copy.
tries=1
[ -z "$warming" ] || tries=30
for _ in $(seq 1 $tries); do
    rm -rf "$work/client/sl2"
    sapling clone -q "$sl_url" "$work/client/sl2" > /dev/null 2>&1 || true
    [ "$(cd "$work/client/sl2" 2> /dev/null && sapling log -r . -T '{node}' 2> /dev/null)" != "$pushed" ] || break
    sleep 1
done
[ "$(cat "$work/client/sl2/one.txt" 2> /dev/null)" = one ] || fail "a second sl clone does not have the push"
grep -qx eden "$work/client/sl/.sl/requires" && fail "the checkout is not an ordinary one"
step "sl: clone an empty repo, push --to main --create, clone again"

# Stop: mononoke and lfs_server answer EXITING for their grace period.
kill -TERM "${pids[@]}"
sleep 0.5
[ "$(as member "https://localhost:$slapi_port/health_check")" = EXITING ] || fail "mononoke did not report EXITING"
if [ $metrics = yes ]; then
    [ "$(curl -s --max-time 5 -o /dev/null -w '%{http_code}' "http://127.0.0.1:$slapi_ops/readyz")" = 503 ] ||
        fail "mononoke stayed ready while stopping"
fi
wait
pids=()
step "the servers stop on SIGTERM; mononoke reports that it is stopping meanwhile"
if grep -l -i panic "$work"/logs/*.log; then fail "a server panicked"; fi
echo "all checks passed; logs are in $work/logs"
