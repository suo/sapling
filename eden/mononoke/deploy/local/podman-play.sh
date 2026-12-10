#!/bin/sh
# Run the chart's local manifests with `podman kube play`, for hosts where a
# Kubernetes cluster cannot run. Each Deployment of the rendered chart
# becomes one pod, with its containers as the chart specifies them.
#
# What differs from a cluster, because rootless podman has no Services, no
# probes like a kubelet's, and cannot place ConfigMap keys in subdirectories:
#   * the config bundle is mounted from the rendered directory, not from the
#     ConfigMap;
#   * pods do not see each other: the database and the object store are
#     published on loopback ports of the host, which the server pods reach
#     as their own loopback, and the config bundle names those addresses;
#   * probes are off, and this script makes the checks they would make,
#     through loopback ports of the host;
#   * NetworkPolicy does not exist;
#   * hooks do not exist: the script runs the bootstrap Job's command itself,
#     in a container of its own, once the servers are up.
#
#   podman-play.sh up [NAME]     render, start, wait and check
#   podman-play.sh down [NAME]   stop and remove
#
# NAME prefixes every pod (default: mononoke). The image must exist: build
# the full image from the Containerfile, or a stand-in with
# build-stub-image.sh. $IMAGE names it (default: localhost/mononoke:dev);
# with $TOOLS_IMAGE, $IMAGE is the server image and $TOOLS_IMAGE the full
# one, as a cluster runs them.
set -eu

action=${1:-up}
name=${2:-mononoke}
here=$(cd "$(dirname "$0")" && pwd)
deploy=$(dirname "$here")
work=${WORK_DIR:-${TMPDIR:-/tmp}/$name-podman-play}
image=${IMAGE:-localhost/mononoke:dev}
tools_image=${TOOLS_IMAGE:-$image}
components="dev-mysql dev-objects mononoke git-server lfs-server"

if [ "$action" = down ]; then
    for component in $components; do
        podman kube down --force "$work/$component.yaml" > /dev/null 2>&1 || true
    done
    # What `kube down` leaves of the Secrets and ConfigMaps it played.
    for leftover in tls seed dev-schema dev-mysql dev-mysql-admin dev-auth; do
        podman volume rm "$name-$leftover" > /dev/null 2>&1 || true
        podman secret rm "$name-$leftover" > /dev/null 2>&1 || true
    done
    echo "removed $name"
    exit 0
fi

free_port() {
    python3 -c "import socket; s = socket.socket(); s.bind(('127.0.0.1', 0)); print(s.getsockname()[1])"
}

# The config holds a database port in 16 signed bits: a free one below 32768.
free_low_port() {
    python3 -c "
import random, socket
while True:
    port = random.randint(20000, 32000)
    with socket.socket() as s:
        try:
            s.bind(('127.0.0.1', port))
        except OSError:
            continue
    print(port)
    break"
}

mkdir -p "$work"
mysql_port=$(free_low_port)
objects_port=$(free_port)
# The LFS server hands out links to itself: it has to know its address.
lfs_port=$(free_port)
# The local example, with the two services where the pods find them.
python3 - "$deploy/config/examples/local.json" "$mysql_port" "$objects_port" > "$work/input.json" << 'PYTHON'
import json
import sys

spec = json.load(open(sys.argv[1]))
mysql = spec["storage"]["metadata"]["mysql"]
mysql["host"], mysql["port"] = "127.0.0.1", int(sys.argv[2])
spec["storage"]["object_store"]["endpoint"] = f"http://127.0.0.1:{sys.argv[3]}"
print(json.dumps(spec, indent=2))
PYTHON
python3 "$deploy/config/render_config.py" render "$work/input.json" \
    --out "$work/bundle" --helm-values "$work/bundle.values.json" > /dev/null 2>&1
"$here/make-cert.sh" "$name-tls" default > "$work/tls-secret.yaml"
# An image without the tree's migration tool gets stand-in schema files.
schema=""
: > "$work/dev-schema.yaml"
if ! podman run --rm "$tools_image" test -e /usr/local/share/mononoke/mysql_schema/migrate.py; then
    schema=$name-dev-schema
    {
        printf 'apiVersion: v1\nkind: ConfigMap\nmetadata:\n  name: %s\ndata:\n' "$schema"
        for file in "$here"/dev-schema/*.sql; do
            printf '  %s: |\n' "$(basename "$file")"
            sed 's/^/    /' "$file"
        done
    } > "$work/dev-schema.yaml"
fi

helm template "$name" "$deploy/chart/mononoke" \
    -f "$deploy/chart/mononoke/values/local.yaml" -f "$work/bundle.values.json" \
    --set "fullnameOverride=$name" --set "tls.secretName=$name-tls" \
    --set "image.repository=${image%:*}" --set "image.tag=${image##*:}" \
    --set "toolsImage.repository=${tools_image%:*}" --set "toolsImage.tag=${tools_image##*:}" \
    --set "services.lfsServer.publicUrl=https://localhost:$lfs_port/" \
    --set "migrations.schemaConfigMap=$schema" \
    --set database.host=127.0.0.1 --set "database.port=$mysql_port" \
    --set common.probes.enabled=false --set networkPolicy.enabled=false > "$work/chart.yaml"

# One file per Deployment, each with the Secrets and ConfigMaps it may mount.
python3 - "$work" "$name" <<'PYTHON'
import re
import sys

work, name = sys.argv[1:]
documents = []
for path in (f"{work}/tls-secret.yaml", f"{work}/dev-schema.yaml", f"{work}/chart.yaml"):
    documents += [d for d in re.split(r"(?m)^---\s*$", open(path).read()) if d.strip()]


def kind(document):
    return re.search(r"(?m)^kind:\s*(\S+)", document).group(1)


# The config bundle's ConfigMap is replaced by a directory, below.
shared = [
    d
    for d in documents
    if kind(d) == "Secret"
    or (kind(d) == "ConfigMap" and not re.search(rf"(?m)^  name: {re.escape(name)}-config-[0-9a-f]+$", d))
]
for document in documents:
    if kind(document) != "Deployment":
        continue
    component = re.search(rf"(?m)^  name: {re.escape(name)}-(\S+)$", document).group(1)
    document = re.sub(
        r"(?ms)^( +)- name: config\n\1  configMap:.*?(?=^\1- name:)",
        lambda m: f"{m[1]}- name: config\n{m[1]}  hostPath:\n"
        f"{m[1]}    path: {work}/bundle\n{m[1]}    type: Directory\n",
        document,
    )
    with open(f"{work}/{component}.yaml", "w") as out:
        out.write("\n---\n".join(d.strip("\n") for d in shared + [document]) + "\n")

# The servers' database credentials as files, for the bootstrap command.
import os

secret = next(
    d for d in documents if kind(d) == "Secret" and re.search(rf"(?m)^  name: {re.escape(name)}-dev-mysql$", d)
)
os.makedirs(f"{work}/database", exist_ok=True)
for key in ("username", "password"):
    value = re.search(rf'(?m)^  {key}: "?([^"\n]*)"?$', secret).group(1)
    with open(f"{work}/database/{key}", "w") as out:
        out.write(value)
PYTHON

play() {
    component=$1
    shift
    podman kube play --replace "$@" "$work/$component.yaml" > "$work/$component.log" 2>&1 ||
        { cat "$work/$component.log" >&2; exit 1; }
}

# Rootless podman: no bridge network, so every pod gets its own namespace.
play dev-mysql --network pasta --publish "127.0.0.1:$mysql_port:3306"
play dev-objects --network pasta --publish "127.0.0.1:$objects_port:4443"
tries=0
until curl -s --noproxy '*' --max-time 3 -o /dev/null -f "http://127.0.0.1:$objects_port/storage/v1/b/mononoke"; do
    tries=$((tries + 1))
    [ "$tries" -lt 30 ] || { echo "dev-objects: the emulator has no bucket" >&2; exit 1; }
    sleep 1
done
echo "dev-objects: the emulator serves the bucket"

status=0
for target in mononoke:8443 git-server:8080 lfs-server:8081; do
    component=${target%%:*}
    host_port=$(free_port) ops_port=$(free_port)
    [ "$component" != lfs-server ] || host_port=$lfs_port
    # -T: the pod's loopback ports reach the same ports of the host's.
    play "$component" --network "pasta:-T,$mysql_port,-T,$objects_port" \
        --publish "127.0.0.1:$host_port:${target#*:}" --publish "127.0.0.1:$ops_port:9090"

    # What the chart's probes check, on the metrics listener; then the
    # serving port, over TLS, with no credentials.
    tries=0
    until [ "$(curl -s --noproxy '*' --max-time 5 "http://127.0.0.1:$ops_port/readyz" || true)" = ready ] &&
        [ "$(curl -s --noproxy '*' --max-time 5 "http://127.0.0.1:$ops_port/healthz" || true)" = ok ] &&
        [ "$(curl -sk --noproxy '*' --max-time 5 "https://127.0.0.1:$host_port/health_check" || true)" = "I_AM_ALIVE" ]; do
        tries=$((tries + 1))
        if [ "$tries" -ge 90 ]; then
            echo "$component: not ready after 180s; last log lines:" >&2
            podman logs --tail 5 "$name-$component-pod-$component" >&2 || true
            status=1
            break
        fi
        sleep 2
    done
    [ "$tries" -ge 90 ] || echo "$component: ready (serving on 127.0.0.1:$host_port, metrics on 127.0.0.1:$ops_port)"
done

# What the chart's bootstrap Job runs, with the same config.
if podman run --rm --name "$name-bootstrap" --read-only \
    --network "pasta:-T,$mysql_port,-T,$objects_port" \
    -v "$work/bundle:/etc/mononoke/bundle:ro" \
    -v "$work/database:/etc/mononoke/secrets/database:ro" "$tools_image" \
    admin --config /etc/mononoke/bundle/config --deployment local \
    --local-configerator-path /etc/mononoke/bundle/configerator \
    --just-knobs-config-path just_knobs.json --acl-file /etc/mononoke/bundle/acls.json \
    --cache-mode=disabled bootstrap-repo --all-repos --default-branch main > "$work/bootstrap.log" 2>&1; then
    echo "bootstrap: done ($(tail -n 1 "$work/bootstrap.log"))"
else
    echo "bootstrap: failed; see $work/bootstrap.log" >&2
    status=1
fi
podman pod ps --filter "name=$name-" --format '{{.Name}} {{.Status}}'
exit $status
