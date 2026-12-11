#!/bin/sh
# Render the example config bundles, then lint and render the chart for each
# environment and load balancer kind, with the values the Terraform modules
# output for it, and validate the manifests against the Kubernetes schemas
# when kubeconform is on PATH: the cluster's own kinds, a schema of this
# directory for the kind the public catalogue has an older form of, and the
# catalogue for the rest. Then make sure the chart refuses what it must.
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
            -schema-location "$here/schemas/{{.Group}}/{{.ResourceKind}}_{{.ResourceAPIVersion}}.json" \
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
check gke-private-published gke -f "$values/gke.yaml" -f "$values/gke-private.yaml" \
    -f "$values/example-terraform-gke-private-published.json"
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
for kind in ("Ingress", "BackendConfig", "FrontendConfig", "ManagedCertificate", "ServiceAttachment"):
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

# Published: a service attachment for each server's Service, for the named
# projects only, each on a NAT subnet of its own, which the Service's load
# balancer and the network policy admit; nothing else differs from the
# private mode.
python3 - "$out/gke-private.yaml" "$out/gke-private-published.yaml" << 'PYTHON'
import re, sys


def documents(path):
    found = {}
    for document in open(path).read().split("\n---"):
        kind = re.search(r"(?m)^kind: (\S+)", document)
        if kind:
            name = re.search(r"(?m)^  name: (\S+)", document).group(1)
            found[kind.group(1), name] = document
    return found


private, published = documents(sys.argv[1]), documents(sys.argv[2])
attachments = {name: d for (kind, name), d in published.items() if kind == "ServiceAttachment"}
servers = {name: d for (kind, name), d in published.items() if kind == "Service"}
if sorted(attachments) != sorted(servers) or len(attachments) != 3:
    sys.exit(f"attachments {sorted(attachments)} are not one per Service {sorted(servers)}")
if set(published) - set(private) != {("ServiceAttachment", name) for name in attachments} or set(private) - set(published):
    sys.exit("publishing adds or removes objects other than the three attachments")
subnets = set()
for name, attachment in attachments.items():
    spec = attachment.split("\nspec:\n", 1)[1]
    if spec.split("\n  resourceRef:\n")[1].split("\n  consumerAllowList:")[0] != f"    kind: Service\n    name: {name}":
        sys.exit(f"{name}: does not publish the Service of its name")
    for words in ("  connectionPreference: ACCEPT_MANUAL\n", "  proxyProtocol: false\n", "  reconcileConnections: true\n"):
        if words not in spec:
            sys.exit(f"{name}: no `{words.strip()}`")
    if "consumerRejectList" in spec or "ACCEPT_AUTOMATIC" in spec:
        sys.exit(f"{name}: accepts consumers other than by its list")
    allowed = re.findall(r'(?m)^    - project: "([^"]+)"\n      connectionLimit: (\d+)$', spec)
    if allowed != [("consumer-project-a", "4"), ("consumer-project-b", "2")]:
        sys.exit(f"{name}: allows {allowed}")
    own = re.findall(r"(?m)^    - (\S+)$", spec.split("  natSubnets:\n")[1].split("  proxyProtocol:")[0])
    if len(own) != 1 or own[0] in subnets:
        sys.exit(f"{name}: NAT subnets {own} are not one of its own")
    subnets.add(own[0])
    service = servers[name]
    if 'networking.gke.io/internal-load-balancer-allow-global-access: "true"' not in service:
        sys.exit(f"{name}: its load balancer is not open to all regions")
    ranges = re.findall(r"(?m)^    - (\d+\.\d+\.\d+\.\d+/\d+)$", service)
    if len(ranges) != 3 or ranges[:2] != ["10.10.0.0/20", "10.12.0.0/16"] or not ranges[2].startswith("10.14."):
        sys.exit(f"{name}: loadBalancerSourceRanges {ranges}")
    policy = published["NetworkPolicy", name]
    if f"cidr: {ranges[2]}" not in policy or "0.0.0.0/0" in policy:
        sys.exit(f"{name}: the network policy does not admit its NAT subnet, or admits everything")


def without_publishing(document):
    document = re.sub(r'(?m)^    networking\.gke\.io/internal-load-balancer-allow-global-access: "true"\n', "", document)
    document = re.sub(r"(?m)^ *- 10\.14\.\d+\.0/24\n", "", document)
    return re.sub(r"(?m)^ *- ipBlock:\n *cidr: 10\.14\.\d+\.0/24\n", "", document)


for key, document in private.items():
    if without_publishing(published[key]) != document:
        sys.exit(f"{key}: publishing changes more than the annotation and the admitted ranges")
print("gke-private-published: 3 service attachments, accepted by project, each on its own NAT subnet; nothing else changes")
PYTHON

# The step before publishing an installed deployment: the published values
# with publish.enabled off give the Services what attachments need, and no
# attachment yet.
# shellcheck disable=SC2086
helm template mononoke "$chart" --namespace mononoke $example -f "$out/gke.bundle.json" \
    -f "$values/gke.yaml" -f "$values/gke-private.yaml" -f "$values/example-terraform-gke-private-published.json" \
    --set publish.enabled=false > "$out/gke-private-before-publishing.yaml"
if grep -q '^kind: ServiceAttachment' "$out/gke-private-before-publishing.yaml" ||
    [ "$(grep -c 'internal-load-balancer-allow-global-access: "true"' "$out/gke-private-before-publishing.yaml")" != 3 ]; then
    echo "publish.enabled=false on the published values: attachments, or Services not open to all regions" >&2
    exit 1
fi
echo "gke-private-published with publish.enabled=false: the 3 Services are ready for attachments, and there are none"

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
published="-f $out/gke.bundle.json -f $values/gke.yaml -f $values/gke-private.yaml -f $values/example-terraform-gke-private-published.json"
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

    # Publishing, and what it must come with.
    consumers='publish.consumers=[{"project":"consumer-project-a","connectionLimit":4}]'
    refuse "publish needs internalOnly" $network $example --set publish.enabled=true --set-json "$consumers"
    refuse "publish needs internalOnly" $gke $example --set publish.enabled=true --set-json "$consumers"
    refuse "publish needs internalOnly" $published $example --set internalOnly.enabled=false
    refuse "it must be ACCEPT_MANUAL" $published $example --set publish.connectionPreference=ACCEPT_AUTOMATIC
    refuse "publish.consumers is empty" $published $example --set-json 'publish.consumers=[]'
    refuse "publish.consumers is empty" $private $example --set publish.enabled=true
    refuse "names consumer-project-a twice" $published $example --set-json \
        'publish.consumers=[{"project":"consumer-project-a","connectionLimit":4},{"project":"consumer-project-a","connectionLimit":2}]'
    refuse "publish.natSubnets.gitServer is empty" $published $example --set-json 'publish.natSubnets.gitServer=[]'
    refuse "a NAT subnet serves one service attachment" $published $example \
        --set-json 'publish.natSubnets.gitServer=["mononoke-psc-mononoke"]'
    refuse "publish needs a Service of type LoadBalancer" $published $example \
        --set services.lfsServer.service.type=ClusterIP
    refuse "internalOnly needs the annotation" $published $example \
        --set 'services.gitServer.service.annotations.networking\.gke\.io/load-balancer-type=External'
    refuse "publish needs the annotation" $published $example \
        --set 'services.gitServer.service.annotations.networking\.gke\.io/internal-load-balancer-allow-global-access=false'
    refuse "specifications of the schema" $published $example --set-json \
        'publish.consumers=[{"project":"consumer-project-a","connectionLimit":0}]'
    refuse "specifications of the schema" $published $example --set-json 'publish.consumers=[{"project":"consumer-project-a"}]'
    refuse "specifications of the schema" $published $example --set publish.connectionPreference=ACCEPT_ALL
    refuse "specifications of the schema" $published $example --set publish.proxyProtocol=true
}
echo "$refused unsafe or broken inputs refused"
echo "manifests are in $out"
