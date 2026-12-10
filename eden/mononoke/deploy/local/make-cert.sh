#!/bin/sh
# Write a Secret manifest holding a self-signed certificate: for local use,
# and for servers behind a load balancer that ends the clients' TLS and does
# not verify the servers. Never for servers that clients connect to.
#
#   make-cert.sh [NAME] [NAMESPACE] [DAYS] > tls-secret.yaml
#
# The certificate is its own CA (ca.crt is the same certificate) and is
# valid for localhost and the in-cluster service names, for 30 days unless
# told otherwise.
set -eu

name=${1:-mononoke-tls}
namespace=${2:-default}
days=${3:-30}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

sans="DNS:localhost,IP:127.0.0.1"
for service in mononoke git-server lfs-server; do
    sans="$sans,DNS:mononoke-$service,DNS:mononoke-$service.$namespace.svc"
done
openssl req -x509 -newkey rsa:2048 -nodes -days "$days" \
    -keyout "$work/tls.key" -out "$work/tls.crt" \
    -subj "/CN=mononoke-local" -addext "subjectAltName=$sans" 2> /dev/null

encode() { base64 < "$1" | tr -d '\n'; }
cat <<MANIFEST
apiVersion: v1
kind: Secret
metadata:
  name: $name
  namespace: $namespace
type: kubernetes.io/tls
data:
  tls.crt: $(encode "$work/tls.crt")
  tls.key: $(encode "$work/tls.key")
  ca.crt: $(encode "$work/tls.crt")
MANIFEST
