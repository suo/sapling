#!/bin/sh
# Render the example config bundles, then lint and render the chart for each
# environment and load balancer kind, with the values the Terraform modules
# output for it, and validate the manifests against the Kubernetes schemas
# when kubeconform is on PATH. Then make sure the chart refuses what it must.
#
#   deploy/chart/check.sh [OUTPUT_DIR]
set -eu

here=$(cd "$(dirname "$0")" && pwd)
config="$here/../config"
chart="$here/mononoke"
values="$chart/values"
out=${1:-$(mktemp -d)}
kube_version=${KUBE_VERSION:-1.31.0}
mkdir -p "$out"
# The examples name example.com and an image nobody built.
example="--set allowExampleValues=true --set image.tag=example"

bundle() {
    python3 "$config/render_config.py" render "$config/examples/$1.json" \
        --out "$out/$1-bundle" --helm-values "$out/$1.bundle.json" 2> "$out/$1.render.log" ||
        { cat "$out/$1.render.log" >&2; exit 1; }
}

# check NAME BUNDLE VALUES...
check() {
    name=$1
    bundle=$2
    shift 2
    set -- -f "$out/$bundle.bundle.json" "$@"
    # shellcheck disable=SC2086
    helm lint "$chart" --strict $example "$@" > "$out/$name.lint.log" ||
        { cat "$out/$name.lint.log" >&2; exit 1; }
    # shellcheck disable=SC2086
    helm template mononoke "$chart" --namespace mononoke \
        --kube-version "$kube_version" $example "$@" > "$out/$name.yaml"
    count=$(grep -c '^kind:' "$out/$name.yaml")
    if command -v kubeconform > /dev/null; then
        kubeconform -strict -summary -kubernetes-version "$kube_version" \
            -schema-location default \
            -schema-location 'https://raw.githubusercontent.com/datreeio/CRDs-catalog/main/{{.Group}}/{{.ResourceKind}}_{{.ResourceAPIVersion}}.json' \
            "$out/$name.yaml" > "$out/$name.kubeconform.log" ||
            { cat "$out/$name.kubeconform.log" >&2; exit 1; }
        echo "$name: lint ok, $count objects, $(tail -n 1 "$out/$name.kubeconform.log")"
    else
        echo "$name: lint ok, $count objects (kubeconform not found: schemas not checked)"
    fi
}

for name in local gke eks; do bundle "$name"; done
check local local -f "$values/local.yaml"
check gke gke -f "$values/gke.yaml" -f "$values/example-terraform-gke.json"
check gke-network gke -f "$values/gke.yaml" -f "$values/example-terraform-gke-network.json"
check gke-small gke -f "$values/gke.yaml" -f "$values/small.yaml" -f "$values/example-terraform-gke.json"
check gke-private gke -f "$values/gke.yaml" -f "$values/gke-private.yaml" -f "$values/example-terraform-gke-private.json"
check gke-private-small gke -f "$values/gke.yaml" -f "$values/gke-private.yaml" -f "$values/small.yaml" \
    -f "$values/example-terraform-gke-private.json"
check eks eks -f "$values/eks.yaml" -f "$values/example-terraform-eks.json"
check eks-network eks -f "$values/eks.yaml" -f "$values/example-terraform-eks-network.json"

# A changed bundle is a ConfigMap of another name, which every server mounts
# by name: all three are rolled. lfs_server needs that to serve a new repo.
# shellcheck disable=SC2086
helm template mononoke "$chart" --namespace mononoke $example -f "$out/gke.bundle.json" \
    -f "$values/gke.yaml" -f "$values/example-terraform-gke.json" \
    --set-string configBundle.files.changed=1 > "$out/gke-changed.yaml"
python3 - "$out/gke.yaml" "$out/gke-changed.yaml" << 'PYTHON'
import re, sys


def config_maps(path):
    found = {}
    for document in open(path).read().split("\n---"):
        kind = re.search(r"(?m)^kind: (\S+)", document)
        if kind and kind.group(1) == "Deployment":
            name = re.search(r"(?m)^  name: (\S+)", document).group(1)
            found[name] = set(re.findall(r"mononoke-config-[0-9a-f]+", document))
    return found


before, after = config_maps(sys.argv[1]), config_maps(sys.argv[2])
if len(before) != 3 or before.keys() != after.keys():
    sys.exit(f"expected three servers, found {sorted(before)} and {sorted(after)}")
for name in before:
    if len(before[name]) != 1 or len(after[name]) != 1 or before[name] == after[name]:
        sys.exit(f"{name}: a changed bundle does not change its ConfigMap: {before[name]} {after[name]}")
print("a changed bundle gives each of the 3 servers a ConfigMap of another name, which rolls them")
PYTHON

# The private mode renders nothing that would have an external address: an
# internal load balancer per server on its reserved private address, no
# Ingress and nothing of an application load balancer, and servers that end
# the clients' TLS and limit failed logins themselves.
python3 - "$out/gke-private.yaml" << 'PYTHON'
import re, sys

documents = [d for d in open(sys.argv[1]).read().split("\n---") if re.search(r"(?m)^kind:", d)]
kinds = [re.search(r"(?m)^kind: (\S+)", d).group(1) for d in documents]
for kind in ("Ingress", "BackendConfig", "FrontendConfig", "ManagedCertificate"):
    if kind in kinds:
        sys.exit(f"the private mode renders a {kind}")
services = [d for d, kind in zip(documents, kinds) if kind == "Service"]
if len(services) != 3:
    sys.exit(f"expected three Services, found {len(services)}")
for service in services:
    name = re.search(r"(?m)^  name: (\S+)", service).group(1)
    for words in (
        "type: LoadBalancer",
        "networking.gke.io/load-balancer-type: Internal",
        "externalTrafficPolicy: Local",
    ):
        if words not in service:
            sys.exit(f"{name}: no `{words}`")
    address = re.search(r'(?m)^  loadBalancerIP: "(10\.10\.0\.\d+)"$', service)
    if not address:
        sys.exit(f"{name}: no reserved private address")
    if "0.0.0.0/0" in service or "10.10.0.0/20" not in service:
        sys.exit(f"{name}: loadBalancerSourceRanges are not the network's ranges")
deployments = [d for d, kind in zip(documents, kinds) if kind == "Deployment"]
for deployment in deployments:
    name = re.search(r"(?m)^  name: (\S+)", deployment).group(1)
    if "--auth-behind-tls-proxy" in deployment or "--tls-certificate" not in deployment:
        sys.exit(f"{name}: does not end the clients' TLS itself")
policies = [d for d, kind in zip(documents, kinds) if kind == "NetworkPolicy" and "port: service" in d]
if len(policies) != 3 or any("0.0.0.0/0" in p or "cidr: 10.10.0.0/20" not in p for p in policies):
    sys.exit("the serving ports are not limited to the network's ranges")
print("gke-private: 3 internal load balancers on reserved addresses, no Ingress, TLS at the servers")
PYTHON

# The alert rules take the kind the cluster's monitoring has: Rules of
# Google's managed Prometheus on GKE, a PrometheusRule elsewhere.
alerts="$here/../../observability/prometheus/alerts.yml"
if [ -f "$alerts" ]; then
    rules_kind() {
        # shellcheck disable=SC2086
        helm template mononoke "$chart" --namespace mononoke $example "$@" \
            --set-file metrics.rules.content="$alerts" --show-only templates/monitoring.yaml |
            awk '/^kind:/ {printf "%s ", $2}'
    }
    kinds="$(rules_kind -f "$out/gke.bundle.json" -f "$values/gke.yaml" -f "$values/example-terraform-gke.json")"
    kinds="$kinds$(rules_kind -f "$out/eks.bundle.json" -f "$values/eks.yaml" -f "$values/example-terraform-eks.json")"
    [ "$kinds" = "Rules PrometheusRule " ] || { echo "alert rules render as: $kinds" >&2; exit 1; }
    echo "alert rules: Rules of managed Prometheus on GKE, a PrometheusRule on EKS"
fi

# What the chart must refuse, each with the words its message must have.
gke="-f $out/gke.bundle.json -f $values/gke.yaml -f $values/example-terraform-gke.json"
network="-f $out/gke.bundle.json -f $values/gke.yaml -f $values/example-terraform-gke-network.json"
private="-f $out/gke.bundle.json -f $values/gke.yaml -f $values/gke-private.yaml -f $values/example-terraform-gke-private.json"
refused=0
refuse() {
    words=$1
    shift
    if message=$(helm template mononoke "$chart" --namespace mononoke "$@" 2>&1 > /dev/null); then
        echo "not refused: $*" >&2
        exit 1
    fi
    echo "$message" | grep -q -- "$words" || {
        echo "refused, but not for \"$words\": $*" >&2
        echo "$message" | tail -n 2 >&2
        exit 1
    }
    refused=$((refused + 1))
}
# shellcheck disable=SC2086
{
    refuse "a value of the chart's examples" $gke --set image.tag=example
    refuse "image.tag or image.digest" $gke --set allowExampleValues=true
    refuse "configBundle is empty" -f "$values/gke.yaml" -f "$values/example-terraform-gke.json" $example
    refuse "no login is configured" $gke $example --set auth.tokenSecretName=
    refuse "needs tls.mode server" $gke $example --set tls.clientCertificates=true
    refuse "tls.secretName is required" $gke $example --set tls.secretName=
    for flag in --skip-authorization --skip-authorization=true --trust-client-cert-header \
        --auth-allow-all-authenticated --auth-behind-tls-proxy --disable-mtls --acl-file=/x --tls-ca=/x; do
        refuse "decides who gets in" $gke $example --set-json "common.extraArgs=[\"$flag\"]"
        refuse "decides who gets in" $gke $example --set-json "services.gitServer.extraArgs=[\"$flag\"]"
    done
    refuse "publicly known token" $gke $example --set development.token.enabled=true
    refuse "publicly known token" $network $example --set development.token.enabled=true
    refuse "rendered for development" $network $example --set configBundle.development=true
    refuse "hold their data in the pod" $gke $example --set development.objectStore.enabled=true
    refuse "limit failed logins by client address" $network $example --set services.gitServer.service.externalTrafficPolicy=Cluster
    refuse "networkPolicy.egress.database is required" $gke $example --set-json 'networkPolicy.egress.database=[]'
    refuse "git_server_shutdown_grace_period_secs" $gke $example --set services.gitServer.shutdownGracePeriodSeconds=60
    refuse "publicUrl is required" $gke $example --set services.lfsServer.publicUrl=
    refuse "database.secretName is required" $gke $example --set database.secretName=
    refuse "config/deployments/other.json" $gke $example --set configBundle.deployment=other
    refuse "its tables would not be created" $gke $example --set migrations.groups.bookmarks=null
    refuse "does not fit under resources.limits.memory" $gke $example --set services.gitServer.cacheSizeGb=9
    refuse "does not fit under resources.limits.memory" $gke $example --set adminJob.enabled=true --set adminJob.cacheSizeGb=8
    refuse "use migrations.mode initContainer" -f "$out/local.bundle.json" -f "$values/local.yaml" --set migrations.mode=hook
    refuse "specifications of the schema" $gke $example --set tls.mode=bogus
    refuse "specifications of the schema" $gke $example --set pending.authArgs=x
    refuse "specifications of the schema" $gke $example --set migrations.serverPrivileges="ALL; DROP"
    refuse "Does not match pattern" $gke $example --set bootstrap.defaultBranch='main; rm'

    # The private mode, with what belongs to a load balancer it does not have.
    refuse "internalOnly: an Ingress" $private $example --set ingress.enabled=true
    refuse "internalOnly: tls.mode loadBalancer" $private $example --set tls.mode=loadBalancer
    refuse "configure an application load balancer" $private $example --set extraValues.securityPolicy=mononoke
    refuse "configure an application load balancer" $private $example --set extraValues.sslPolicy=mononoke
    refuse "internalOnly needs the annotation" $private $example \
        --set 'services.gitServer.service.annotations.networking\.gke\.io/load-balancer-type=External'
    refuse "internalOnly needs the annotation" $private $example \
        --set 'services.lfsServer.service.annotations.networking\.gke\.io/load-balancer-type=null'
    refuse "internalOnly.serviceAnnotations is empty" $private $example --set internalOnly.serviceAnnotations=null
    refuse "admits every address" $private $example --set-json 'networkPolicy.ingressFrom=[{"ipBlock":{"cidr":"0.0.0.0/0"}}]'
    refuse "limit failed logins by client address" $private $example --set services.gitServer.service.externalTrafficPolicy=Cluster
    refuse "publicly known token" $private $example --set development.token.enabled=true
    # The private values file with what Terraform outputs for the other
    # kinds of load balancer.
    refuse "internalOnly" -f "$out/gke.bundle.json" -f "$values/gke.yaml" -f "$values/gke-private.yaml" \
        -f "$values/example-terraform-gke.json" $example
    refuse "internalOnly" -f "$out/gke.bundle.json" -f "$values/gke.yaml" -f "$values/gke-private.yaml" \
        -f "$values/example-terraform-gke-network.json" $example
}
echo "$refused unsafe or broken inputs refused"
echo "manifests are in $out"
