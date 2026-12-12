# Deploying Mononoke on Kubernetes

Everything needed to run the open-source Mononoke server on a public cloud:
three stateless services (`mononoke` for Sapling clients, `git_server`,
`lfs_server`) in front of a MySQL 8 server and an object store bucket. The
same images, chart and config tool serve Google Cloud and AWS; what differs
is confined to a values file and a Terraform module per cloud.

Clients are stock `git` and `sl` with ordinary on-disk checkouts. EdenFS is
out of scope: nothing here builds, ships or configures it.

Nothing here has been applied to a cloud or installed on a cluster. What was
run, and how far it reaches, is under [What is checked](#what-is-checked).

| Directory | What it holds |
|---|---|
| `knobs/` | The production JustKnobs file, the checker that proves it complete, and why each value was chosen (`KNOBS.md`). |
| `config/` | `render_config.py`: renders and validates the config bundle the servers load. |
| `image/` | The Containerfile for the server and tools images, and the tools that go into them. |
| `chart/mononoke/` | The Helm chart; `values/local.yaml`, `gke.yaml`, `gke-private.yaml`, `eks.yaml`, `small.yaml`. `chart/schemas/` has the schema of a kind `chart/check.sh` validates. |
| `terraform/gcp`, `terraform/aws` | The cluster, database, bucket, identities, DNS and certificate. |
| `clients/` | What a user configures: `git`, `git-lfs` and `sl`. |
| `local/` | Running it on one machine: the real servers from a rendered bundle (`smoke.sh`), and the chart's manifests under podman or kind. Also `kube-tunnel.py`, to reach a private deployment from outside its network. |
| `RECOVERY.md` | Backup, restore, and what to do in an incident. |

## What is checked

These need no cloud account; run them after any change here. The last needs
built binaries, and `git` and `sl` clients:

```sh
python3 -m unittest discover -s knobs && python3 -m unittest discover -s config
chart/check.sh        # every environment: helm lint, template, schema validation; refusals
terraform/check.sh    # fmt, validate, tests with mocked providers, protected resources, gcp/aws parity
local/smoke.sh BIN_DIR   # real servers, loopback: git, sl and LFS round trips, ACL, shutdown
```

The Terraform tests run against mocked providers. They show what the
modules would ask for, and that a destroy is refused; they cannot show that
a cloud accepts it. The chart is rendered and validated against the
Kubernetes schemas, never installed.

## What the servers must have

The chart and the example configs are written for servers with six
changes that were made beside this one. A server built without one of them
fails on the flag, command or config it does not know.

| Change | What the deployment uses | Where it is set |
|---|---|---|
| Object store blobstore | The blobstore config `object_store`: a `url` (`gs://`, `s3://`), and `region` or `endpoint` where needed; `num_concurrent_operations` for its requests in flight ([Sizing](#sizing)). Credentials come from the pod's cloud identity. | `storage.object_store` in the config input |
| MySQL connector and schema | The `oss_remote` metadata config with `file://` references to mounted credentials; two databases, as the bookmarks tables cannot share one with the rest; the tree's migration tool (`tools/mysql_schema`), which the tools image carries and `mononoke-migrate` runs. | `storage.metadata.mysql` in the config input; `database` and `migrations` in `values.yaml` |
| Token login | `--auth-token-file`, `--auth-oidc-config`, `--auth-behind-tls-proxy` and the other `--auth-*` flags; `--disable-mtls` on all three servers; `admin token mint`. | `auth` and `tls` in `values.yaml` |
| Metrics and health listener | `--metrics-host-port`, serving `/metrics`, `/healthz` and `/readyz` on a port of its own; `--log-format json`. | `metrics` and `common.logFormat` in `values.yaml` |
| Repo lifecycle tools | `admin bootstrap-repo`, which the chart runs after every install and upgrade; `mononoke_repo.py`, to import and verify repos. | `bootstrap` and `adminJob` in `values.yaml` |
| In-process cache | `--cache-mode=local-only` with `--cache-size-gb`. A server built without it exits at startup when given a cache. | `cacheSizeGb` of each service and of `adminJob` in `values.yaml` |

For servers that lack some of them: `metrics.enabled: false` with
`common.logFormat: ""`, `bootstrap.enabled: false`, `cacheSizeGb: 0` and
client certificates (`tls.clientCertificates: true`) are the settings that
leave them out, and `local/smoke.sh` runs whichever the binaries it is given
support. The six were checked together, with one build that has them all,
and singly, with builds that have one each.

Things about the servers that shape the chart and the config:

- Every server serves TLS itself, in every setup, so a token never crosses
  a hop in clear text. Behind a load balancer that ends the clients' TLS,
  the load balancer connects to the servers over TLS again and does not
  verify their certificate.
- Every deployment has a way to log in: tokens, OIDC, or client
  certificates. The chart refuses to render without one.
- A server with token login limits failed logins by client address: 20 in
  a minute. Where clients reach the servers directly, or through a load
  balancer that keeps their addresses, the servers apply that limit. Behind
  a load balancer that ends the clients' TLS the servers see one address,
  so the chart starts them with `--auth-behind-tls-proxy` and the load
  balancer limits requests per client instead (`load_balancer_rate_limit`
  in Terraform). With that flag the load balancer has to be the only way
  to the servers, which `networkPolicy.ingressFrom` enforces. A test
  harness or a CI system that logs in from one address, sometimes wrongly
  on purpose, reaches the servers' limit: `auth.failedLoginLimit` raises
  it, or turns it off with 0, as `values/local.yaml` does.
- The metrics listener is plain HTTP, for the kubelet and for scrapers
  inside the cluster. It is on no Service, and a NetworkPolicy admits only
  the namespace monitoring runs in.
- `lfs_server` checks a repo's ACL on two settings, one in its own config
  file and one in the repo's config. The rendered bundle sets both and
  cannot be told otherwise.
- `mononoke` and `git_server` read refs and bookmarks from the database
  on every listing (the chart starts them with
  `--disable-bookmark-cache-warming`), so a push is listed the moment it
  returns, on every replica. Stock `git` and `sl` count on that: they fetch
  straight after they push. `common.bookmarkCacheWarming: true` gives each
  server a copy of its own instead, refreshed every 5 seconds: listings
  then cost no query, and a pushed head is listed late on every replica
  (0.1 to 6.8 s were measured on one server) unless the client asks
  otherwise with a request header (`clients/README.md`).
- `git_server` redirects Git LFS clients only to host names fixed in its
  source, so each clone sets `lfs.url` (see `clients/`).
- `git_server` exits at once when told to stop while idle. The pod's
  `preStop` sleep, as long as the load balancer takes to deregister a
  backend, is what keeps requests from arriving at a server that has gone.
- The servers do not expire ephemeral blobs in an object store, and nothing
  else can tell which are still needed. The config tool refuses an
  ephemeral store, so snapshots are off.
- The HTTP version between an application load balancer and the servers is
  whatever the cloud's controller chooses (HTTP/1.1 unless told otherwise).
  `sl` asks for HTTP/2 by default (`edenapi.http-version`); whether it works
  through such a load balancer has not been tried. If it does not, use
  `load_balancer = "network"`, where clients talk to the servers directly.

## Before the first apply

Decide, or have at hand:

1. Terraform 1.11 or later (the modules keep passwords out of the state
   with write-only arguments), `helm`, `kubectl`, `podman`, and the cloud's
   CLI, logged in.
2. A place for the Terraform state that is versioned and that only the
   people who apply can read. `terraform/*/backend.hcl.example` has the
   commands to make the bucket; copy it to `backend.hcl`. The state holds no
   password, but it names everything.
3. GCP: a project with billing; the Service Usage and Cloud Resource
   Manager APIs enabled by hand (`gcloud services enable
   serviceusage.googleapis.com cloudresourcemanager.googleapis.com`), since
   Terraform needs them to enable the rest; CPU quota in the region for the
   nodes you ask for.
4. `region` and `domain`. The servers get `sl.`, `git.` and `lfs.` under
   the domain. On GCP, either the name of a Cloud DNS zone (`dns_zone`), or
   someone to create the three records by hand from the `dns_records`
   output. On AWS the records are always yours to make.
5. `control_plane_authorized_cidrs`: the addresses you run `kubectl`, `helm`
   and `terraform` from. Required: without it nothing reaches the cluster.
6. The size. `terraform/gcp/examples/small.tfvars` (about $320 a month
   before usage) is for a first evaluation; `production.tfvars` (about
   $860) is the default shape. Both files carry their arithmetic. The
   figures are estimates from list prices as remembered, not quotes: check
   them against the cloud's calculator, and set a budget alert.
   [Sizing](#sizing) has the measurements behind the chart's defaults.
7. The load balancer (`load_balancer`). `application`: one HTTPS load
   balancer with a certificate the cloud manages and a request limit.
   `network`: one passthrough load balancer per server; you bring a
   certificate that clients trust, and the servers' own limit on failed
   logins applies. `internal` (GCP): as `network`, with private addresses
   only; see
   [Private mode](#private-mode-nothing-reachable-from-the-internet).
8. Who gets access: the identities for the ACL, and how they log in.
9. A run of the restore drill in `RECOVERY.md`, before real repositories
   go in. Its database part has been run once; the rest never.

## Create the infrastructure

```sh
cd terraform/gcp                              # or terraform/aws
cp backend.hcl.example backend.hcl            # edit; create the bucket as it says
cp examples/small.tfvars mononoke.auto.tfvars # edit: project, region, domain, your addresses
terraform init -backend-config=backend.hcl
terraform apply
```

The provider versions are locked in `.terraform.lock.hcl`, which is
committed. The `gcp` module has been applied in its private mode with the
small sizes, and in no other shape; the `aws` module never. Expect to fix
things on the first run, and do it in a scratch project.

What the modules protect, each on its own variable, so that replacing the
cluster does not put the data at risk:

| | Stops a destroy or a replacement | Left behind if it happens anyway |
|---|---|---|
| Cluster | `cluster_deletion_protection` | Nothing of value: the cluster holds no repository data |
| Database | `prevent_destroy` on the instance and both databases, deletion protection in the cloud's API, and (GCP) a deletion policy on which the provider itself refuses; `database_deletion_protection` lifts all but the first | The automated backups, and a final backup (GCP, kept `database_final_backup_retention_days`) or snapshot (AWS) |
| Bucket | `prevent_destroy`, and `bucket_force_destroy` off: a bucket that holds anything cannot be deleted | Deleted or overwritten objects stay as old versions for 30 days, and (GCP) soft-deleted for `bucket_soft_delete_retention_days` |

`prevent_destroy` is in the module's source, not a variable: to destroy the
database or the bucket on purpose you edit the module. `terraform destroy`
fails at the plan, before anything is touched.

Where the clouds differ, the variable descriptions say so. In short, on AWS:
the module creates no load balancer and no DNS record, and does not install
the AWS Load Balancer Controller, which makes the load balancers from the
chart's objects (install it with the `oidc_provider_arn` and `vpc_id`
outputs); nothing scales the node group; the second database is made by the
chart's migration; and the servers cannot delete old object versions, which
the lifecycle rule does.

Then, with the outputs:

```sh
terraform output -json helm_values > tf.values.json
terraform output -json config_storage      # goes into the config input, below
terraform output dns_records               # GCP without dns_zone: create these A records
$(terraform output -raw kubeconfig_command)
```

On GCP the load balancer's certificate is issued only once the three names
resolve to the load balancer's address, which can take an hour after the
records exist.

## Build the images

The registry is the `image_repository` output, and
`image_registry_login_command` logs `podman` in to it.

```sh
# from the repository root
REPO=$(terraform -chdir=eden/mononoke/deploy/terraform/gcp output -raw image_repository)
sh -c "$(terraform -chdir=eden/mononoke/deploy/terraform/gcp output -raw image_registry_login_command)"
rev=$(git rev-parse HEAD)$(git diff --quiet HEAD || echo -dirty)
for target in server full; do
    podman build -f eden/mononoke/deploy/image/Containerfile \
        --ignorefile eden/mononoke/deploy/image/containerignore \
        --build-arg SOURCE_REVISION=$rev --build-arg APT_SNAPSHOT=20261201T000000Z \
        --target $target -t $REPO:$rev-$target .
    podman push --digestfile $target.digest $REPO:$rev-$target
done
```

`server` holds the three servers and the libraries they load, and nothing
to run beside them; `full` adds `admin`, `gitimport`, `walker`, the config,
migration and repo lifecycle tools, with Python, `git` and a MySQL client,
for the chart's Jobs. Both run as uid 10001, carry no setuid program, and
ship the licence files of what is compiled into the binaries under
`/usr/local/share/mononoke/notices`.

The build checks the knob file against the source, builds the dependencies
and then the servers with getdeps (about 25 minutes on 64 cores, and 10
once the dependency layers exist: they are reused while `build/` does not
change), and fails if cargo resolved a crate differently from the committed
`Cargo.lock`, or if the tree has no MySQL migrations to put in the image.

The distribution packages are those of the base image's digest and of
`APT_SNAPSHOT`, a date of the distribution's snapshot service. Nothing
updates them by itself: at least monthly, and when a security notice
touches a package in the image, raise both in the Containerfile, rebuild
and roll out. Deploy by digest (the `.digest` files), so that what runs is
what was built.

## Give the cluster its secrets

```sh
kubectl create namespace mononoke
out() { terraform -chdir=terraform/gcp output -raw "$1"; }

# The user that owns the schema, and the one the servers connect as.
kubectl -n mononoke create secret generic mononoke-database-admin \
    --from-literal=username="$(out database_admin_user)" \
    --from-file=password=<(sh -c "$(out database_admin_password_command)" | tr -d '\n')
kubectl -n mononoke create secret generic mononoke-database \
    --from-literal=username="$(out database_user)" \
    --from-file=password=<(sh -c "$(out database_password_command)" | tr -d '\n')

# No user yet: an empty token file.
echo '{"tokens": []}' > tokens.json
kubectl -n mononoke create secret generic mononoke-auth --from-file=tokens.json
```

Terraform generated both passwords into the cloud's secret store, where
they are plain strings that nothing rotates but you
([Rotate a secret](#rotate-a-secret)). The servers' user does not exist
yet: the first install creates it, with the right to read and write rows
and nothing else. Neither cloud's API can make such a user.

The servers' certificate depends on the load balancer:

- `application`: any certificate will do, as the load balancer does not
  verify it. A self-signed one that outlives the deployment:

  ```sh
  local/make-cert.sh mononoke-backend-tls mononoke 3650 | kubectl apply -f -
  ```

- `network`: a certificate for the three host names from a CA that clients
  trust, with its chain as `ca.crt`. The servers load it when they start:
  renew it before it ends, replace the Secret, and restart them.

  ```sh
  kubectl -n mononoke create secret generic mononoke-tls \
      --from-file=tls.crt=fullchain.pem --from-file=tls.key=privkey.pem --from-file=ca.crt=chain.pem
  # and install with --set tls.secretName=mononoke-tls
  ```

The database connection is encrypted but the server is not verified
(`database.tlsMode: required`). To verify it, put the database's CA in a
Secret, name it in `database.caSecretName`, and set `tlsMode` to `verify-ca`
(Cloud SQL, whose certificate does not name the private address; the CA is
the `database_ca_certificate` output) or `verify-identity` (RDS). With
`tlsMode` left empty the migration and the servers verify the database
against that CA, or the system's without one, and stop if they cannot.

A server keeps two connection pools per database, of at most
`database.poolMax` connections each: the database must allow pods x 2
databases x 2 x that many (`database_max_connections` in Terraform).

## Render the config

The input lists the repos, the storage and who has access;
`config/examples/` has one per environment. Take `storage` from the
`config_storage` Terraform output.

```sh
python3 config/render_config.py render my-deployment.json \
    --out bundle --helm-values bundle.values.json
python3 config/render_config.py validate bundle            # schema, cross-references, access settings
python3 config/render_config.py validate bundle --admin /path/to/admin   # the servers' own parser
```

The bundle is the Deployment, a RepoSpec per repo, the knob file, the side
files and `acls.json`. Keep the input in version control; the bundle is
derived. `knobs` in the input overrides single knobs, and `lfs_server`
fields of the LFS server's config.

Both commands hold a bundle to what a deployment enforces, and refuse one
that departs from it:

- the control API is off, and requests are not dumped to a table;
- access is granted by `acls.json` alone, with no allowlist beside it, and
  its entries name only actions the servers check;
- lands are performed by the server that receives them, and hooks run;
- the LFS ACL check is on in both of its places;
- every knob that gates an access check has its enforcing value
  (`knobs/KNOBS.md`);
- there is no ephemeral blob store;
- unless the input says `"development": true`, data is in a database and
  in an object store reached with credentials over TLS. The chart in turn
  refuses to expose a development bundle.

## Install the chart

```sh
helm upgrade --install mononoke chart/mononoke -n mononoke \
    -f chart/mononoke/values/gke.yaml \
    -f tf.values.json -f bundle.values.json \
    --set image.digest=$(cat server.digest) \
    --set toolsImage.repository=$REPO --set toolsImage.digest=$(cat full.digest) \
    --atomic --timeout 20m
helm -n mononoke test mononoke
```

For the small profile add `-f chart/mononoke/values/small.yaml` after
`gke.yaml`. The order of `-f` matters: cloud defaults, then the
environment, then the config.

What an install or upgrade does, in order:

1. Rendering fails early on mistakes that would otherwise show up after
   the rollout: an empty bundle, no image tag or digest, no way to log
   in, a flag in `extraArgs` that decides who gets in, example values, a
   Secret that does not exist, a shutdown grace period that the kubelet
   would cut short.
2. A hook creates the two databases if they are missing, applies the
   schema, and creates the servers' database user. A server does not start
   against a schema older than the one it was built with, and accepts a
   newer one.
3. The config goes into a ConfigMap named by its content. The new pods
   mount the new one; the pods being replaced keep the one they started
   with, knob file and ACLs included, until they are gone. Old ConfigMaps
   are kept, for rollbacks; delete those no ReplicaSet uses any more now
   and then (`kubectl -n mononoke get configmap -l app.kubernetes.io/component=config`).
4. Each Deployment replaces its pods one at a time, never dropping below
   its replica count. A changed bundle does this to all three servers, as
   its ConfigMap has a new name.
5. A hook runs `admin bootstrap-repo --all-repos`, which gives each new Git
   repo its `HEAD` and records Mononoke as the owner of its refs, without
   which every push is refused. It only adds what is missing.

The chart's NetworkPolicies deny everything in the namespace that is not
listed: into the servers from the load balancer (or, with passthrough load
balancers, from anywhere) and from the monitoring namespace; out of them to
DNS, the database, and port 443 of public addresses, where the object store
and identity services are. Give the chart a namespace of its own.

## Private mode: nothing reachable from the internet

For a deployment on Google Cloud that may have no address on the internet
at all. Three settings of the `gcp` module make it, and
`terraform/gcp/examples/private.tfvars` has all three. Each also works
alone.

| Setting | What it gives |
|---|---|
| `load_balancer = "internal"` | One internal passthrough load balancer per server, on a private address of the node subnet that Terraform reserves. There is no global address, managed certificate, request limit policy or public DNS record. The three host names are in a private Cloud DNS zone that only the deployment's network sees, and the servers end TLS with a certificate you supply. |
| `control_plane_access = "dns"` | The Kubernetes API has no public address. `kubectl` and `helm` reach it by the cluster's DNS name, from anywhere: Google admits a caller by its IAM identity, then Kubernetes RBAC applies. Client certificates and service account tokens are not accepted there. The API's private address admits the nodes and pods. |
| `enable_nat = false` | No NAT gateway. Nodes and pods reach Google's APIs through Private Google Access, and nothing on the internet. |

In every mode the nodes have no external address, the database has a
private address only, and the bucket refuses public access.

This mode has been applied and installed once, with the small profile on a
zonal cluster, by the steps below. `git`, `git-lfs` and `sl` were used by
name from pods of the cluster; from a virtual machine in the node subnet,
which is the path through the load balancers, where the servers saw the
machine's own address; and from a machine outside the network by the last
part's forms that need no root. What that run did not show:
`internal_client_cidrs`, and clients in another region.
`terraform/check.sh` and `chart/check.sh` check the mode without a cloud.

The sections above apply, with these differences.

### Before the first apply

- `domain` is a domain of the deployment's own, such as
  `scm.internal.example.com`. The module makes a private zone for it, with
  the three records: nothing is created by hand, and no certificate waits
  for DNS. Inside the network that zone answers for every name under the
  domain, so do not give it a domain that holds other names. `dns_zone`
  stays unset.
- There are no `control_plane_authorized_cidrs` to list. Whoever runs
  `kubectl` or `helm` needs the IAM permission `container.clusters.connect`
  in the project, beside the roles that say what they may do in the
  cluster. To see whether a role has it:

  ```sh
  gcloud iam roles describe roles/container.developer --format='value(includedPermissions)' \
      | tr ';' '\n' | grep -x container.clusters.connect
  ```

  `kubectl` gets its credentials from `gcloud` through
  `gke-gcloud-auth-plugin`, which must be installed.
- Without NAT the cluster fetches nothing from the internet. That rules
  out images from registries other than Artifact Registry; `import-git`
  from a public Git host (import from a host inside the network, or fill a
  Git repo with `git push`); and `auth.oidc` with an issuer outside Google,
  whose keys the servers could not fetch.
- `load_balancer_rate_limit` has no effect: there is no application load
  balancer to carry it. Clients keep their addresses, and the servers'
  own limit on failed logins applies.
- The size is that of `small.tfvars`; `private.tfvars` has its arithmetic
  (about $300 a month before usage, an estimate).

### Create the infrastructure

As above, from `examples/private.tfvars`. Terraform talks to Google's APIs
and never to the cluster, so it runs from anywhere. In the outputs,
`kubeconfig_command` ends in `--dns-endpoint`, `cluster_dns_endpoint` is
the name it uses, `dns_records` and `load_balancer_addresses` hold private
addresses, and `certificate` is null.

### Reach the cluster

```sh
$(terraform output -raw kubeconfig_command)
kubectl get nodes
```

The kubeconfig names the cluster's DNS endpoint. Every request carries the
caller's Google credentials, and no source address is checked, so this
works from a laptop, from CI, and through an HTTPS proxy (`HTTPS_PROXY`).

### Push the images

As in [Build the images](#build-the-images): the registry is Artifact
Registry in the project, which admits callers by IAM from wherever the
images are built. The nodes pull from it without NAT. Every image the
cluster runs has to be there; the chart's two are.

### The servers' certificate

Clients connect to the servers themselves, so the certificate must be one
they trust, for the three names. With a CA of your own:

```sh
domain=scm.internal.example.com

# The CA. It can sign only names under the domain.
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 3650 \
    -subj "/CN=Source control CA for $domain" -keyout ca.key -out ca.crt \
    -addext "basicConstraints=critical,CA:TRUE,pathlen:0" \
    -addext "keyUsage=critical,keyCertSign,cRLSign" \
    -addext "nameConstraints=critical,permitted;DNS:$domain"

# The servers' key and certificate, for the three names.
openssl req -new -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes \
    -subj "/CN=git.$domain" -keyout tls.key -out tls.csr
printf '%s\n' "subjectAltName=DNS:sl.$domain,DNS:git.$domain,DNS:lfs.$domain" \
    "basicConstraints=critical,CA:FALSE" "keyUsage=critical,digitalSignature" \
    "extendedKeyUsage=serverAuth" > tls.ext
openssl x509 -req -in tls.csr -CA ca.crt -CAkey ca.key -CAcreateserial \
    -days 397 -extfile tls.ext -out tls.crt
openssl verify -CAfile ca.crt tls.crt

kubectl -n mononoke create secret generic mononoke-tls \
    --from-file=tls.crt --from-file=tls.key --from-file=ca.crt
```

Keep `ca.key` off the cluster and off shared machines; `ca.crt` goes to
every client. The certificate lasts 397 days: sign a new one with the same
CA before it ends, replace the Secret and restart the servers
([Rotate a secret](#rotate-a-secret)). Clients need nothing new then.

What each client must be told, with the path of `ca.crt`
(`clients/README.md` has the same for users):

```sh
# git, and git-lfs, which reads git's setting
git config --global http.https://git.$domain/.sslCAInfo /path/to/ca.crt
git config --global http.https://lfs.$domain/.sslCAInfo /path/to/ca.crt
# or for one command: git -c http.sslCAInfo=/path/to/ca.crt clone ...

# sl: in the saplingrc of clients/
#   [web]
#   cacerts = /path/to/ca.crt

curl --cacert /path/to/ca.crt https://git.$domain/health_check
```

A client without the setting refuses the servers.

### Install the chart

`values/gke-private.yaml` goes after `gke.yaml`:

```sh
helm upgrade --install mononoke chart/mononoke -n mononoke \
    -f chart/mononoke/values/gke.yaml -f chart/mononoke/values/gke-private.yaml \
    -f chart/mononoke/values/small.yaml \
    -f tf.values.json -f bundle.values.json \
    --set image.digest=$(cat server.digest) \
    --set toolsImage.repository=$REPO --set toolsImage.digest=$(cat full.digest) \
    --atomic --timeout 20m
helm -n mononoke test mononoke
kubectl -n mononoke get svc     # each Service shows its reserved private address
```

In this mode the chart refuses to render an Ingress, `tls.mode
loadBalancer`, the names of a request limit or TLS policy for an
application load balancer, a Service of type LoadBalancer without the
annotation that makes its load balancer internal, and a network policy
that admits every address.

### How clients reach the servers

- From inside the network, by name: `https://git.DOMAIN/...` and the
  others resolve to the load balancers' private addresses, for virtual
  machines and for pods.
- From the node and pod ranges, and from the ranges in
  `internal_client_cidrs`: other subnets, and networks connected to this
  one by VPN, Interconnect or peering. Both the cluster's firewall rules
  and the chart's network policy admit those ranges and no others. A
  virtual machine in the node subnet needs no firewall rule of its own,
  and no address but its private one.
  Networks outside this one do not see the private zone: forward the
  domain to Cloud DNS from their resolvers, or create the three records
  there from `dns_records`.
- From a network with no route to this one, through Private Service
  Connect: [Publish to networks with no route to this one](#publish-to-networks-with-no-route-to-this-one).
- From the cluster's region. For clients in other regions of the network,
  add the annotation named in `values/gke-private.yaml`.
- Pods of the same cluster are admitted by a selector, not by an address
  range: `values/gke-private.yaml` shows how to let a namespace in.
- Each client is told about the CA, as above, and logs in with its token.

### Publish to networks with no route to this one

A network that is not connected to the deployment's reaches the servers
through Private Service Connect. The deployment publishes each server's
load balancer as a service attachment; the other network, the consumer,
creates an endpoint for it: an address of its own that leads to that
attachment and nowhere else. There are three attachments, one for each
server, and a consumer needs an endpoint for each.

This has been done once, on a deployment already installed in the private
mode (GKE 1.36): the producer's steps as written here, and the consumer's
from a second network with no route to the deployment's, one of whose
subnets overlapped the deployment's node range. `git`, `git-lfs` and `sl`
were used through the endpoints from the producer's region and from
another one. The timings and client behaviour below are from that run.
It did not show: a consumer in another project, clients that reach an
endpoint over VPN or Interconnect, unpublishing, or a cluster without
`reconcileConnections`. Those, and the limits quoted, are from Google's
documentation and from the kind's public source (`kubernetes/ingress-gce`,
`pkg/apis/serviceattachment/v1`, commit `545190dd06e0`), as read in
December 2026. `terraform/check.sh` and `chart/check.sh` check what the
module asks for and what the chart renders, and the kind's fields against
that source.

What publishing decides, and what it leaves alone:

- Which networks can open a connection to the servers: those of the
  projects named in `psc_consumer_projects`, through endpoints they create,
  as many per server as the project's limit. The attachments accept a
  consumer because its project is on the list (`ACCEPT_MANUAL`), and for no
  other reason.
- Nothing about who gets in. A client in a consumer's network logs in with
  a token like any other client, and the ACLs apply to it. It uses the same
  URLs, and the servers present the same certificate for the same names.

**The producer's steps**

1. In the Terraform variables, name the consumers:

   ```hcl
   psc_consumer_projects = {
     "consumer-project-a" = 4
     "consumer-project-b" = 4
   }
   ```

   `terraform apply` creates three subnets and changes nothing else: a NAT
   subnet for each server's attachment, the first three quarters of
   `psc_nat_cidr` (`10.14.0.0/22` unless set). The range must be free in
   the network. The range reserved for the database's peering was chosen
   by Google when the network was made: look it up before the apply
   (`gcloud compute addresses list --global --filter=purpose=VPC_PEERING`).
   Then export the values again:
   `terraform output -json helm_values > tf.values.json`.
2. On a deployment that is already installed, upgrade twice. First with
   `--set publish.enabled=false` after the values files: the load balancers
   become reachable from every region of the network (global access), which
   endpoints that are open to every region of theirs need, and admit the
   NAT subnets. Check that it took:

   ```sh
   gcloud compute forwarding-rules list --project=PROJECT \
       --filter='loadBalancingScheme=INTERNAL' --format='table(name,IPAddress,allowGlobalAccess)'
   ```

   Then upgrade again without the `--set`, which makes the attachments.
   The order matters because a load balancer's forwarding rule cannot be
   re-created once an attachment refers to it, and Google's documentation
   describes clusters that re-create it to turn global access on. The
   cluster this was run on changed the three rules in place, within 45 s
   of the upgrade's start, and replaced no pod. A first install does both
   at once.

   A values file of your own that sets `networkPolicy.ingressFrom`
   (`values/gke-private.yaml` shows one, for the pods of a namespace)
   replaces Terraform's list: add the three NAT ranges to it before
   either upgrade. Without them every published server times out for
   consumers, and nothing on the producer's side shows it: clients inside
   the network, the probes and `helm test` go on working.
3. The cluster makes the attachments from the chart's objects, so their
   URIs are known only to the cluster, and only afterwards:

   ```sh
   $(terraform output -raw service_attachments_command)
   kubectl -n mononoke describe serviceattachments.networking.gke.io    # events, while they are made
   ```

   `helm` does not wait for them. An attachment reports errors until its
   Service's load balancer exists, and is made once it does. On the
   installed deployment the three were made one after the other, and all
   had their URIs 70 s after the upgrade began.

**What to hand a consumer**

The three URIs with the server each is for, the region, the three host
names, `ca.crt`, and, as for any user, tokens and a place in the ACL.

**What the consumer creates**, in its own project and network, for each of
the three servers (run as written, in a network with no route to the
producer's):

```sh
# An address in a subnet of the consumer's network, in the producer's region.
gcloud compute addresses create scm-git --region=REGION --subnet=SUBNET
# The endpoint. --allow-psc-global-access opens it to clients in other regions.
gcloud compute forwarding-rules create scm-git --region=REGION --network=NETWORK \
    --address=scm-git --target-service-attachment=URI --allow-psc-global-access
# The server's name, for that network only, at the endpoint's address.
gcloud dns managed-zones create scm-git --visibility=private --networks=NETWORK \
    --dns-name=git.DOMAIN. --description='git.DOMAIN at its endpoint'
gcloud dns record-sets create git.DOMAIN. --zone=scm-git --type=A --ttl=300 --rrdatas=ADDRESS
```

A zone for one host name answers for that name alone. Clients there then
use `https://git.DOMAIN/...` as clients inside the deployment's network do,
with `ca.crt` and a token. An endpoint within the project's limit is
accepted as it is created, and both sides see it at once:

```sh
# The consumer: ACCEPTED, or PENDING while it waits.
gcloud compute forwarding-rules describe scm-git --region=REGION \
    --format='value(pscConnectionStatus)'
# The producer: every endpoint of an attachment, its project in its URL.
gcloud compute service-attachments describe NAME --region=REGION --project=PROJECT \
    --format='yaml(connectedEndpoints)'
```

The cluster's object lists them as well
(`status.consumerForwardingRules`), minutes late: do not go by it.

**Accepting and removing consumers**

Change `psc_consumer_projects`, apply (only outputs change), export the
values, `helm upgrade`. The cluster updates the attachments in place.

- A project added to the list: its endpoints that were waiting are
  accepted.
- A limit raised or lowered applies to endpoints not yet accepted.
  Lowering it ends no connection. An endpoint beyond the limit waits
  (`PENDING` on both sides), and is accepted within a second when an
  accepted endpoint of its project is deleted.
- A project taken off the list: with `publish.reconcileConnections: true`,
  the chart's default, its endpoints stop carrying traffic and wait, as
  before they were accepted. The cluster changes the attachments one
  after the other: the three had changed 45, 55 and 65 s after the
  `helm upgrade` began, and each endpoint stopped within seconds of its
  attachment. Its clients are not refused: their connections go silent.
  Health checks timed out, and a push in flight waited eight minutes for
  an answer that never came, though the server had taken it. With `false`
  the endpoints stay connected, and the list decides about new endpoints
  only. Google documents the field for GKE 1.36.0-gke.2459000 and later;
  on an older cluster it is not applied. What is in force:

  ```sh
  gcloud compute service-attachments list --project=PROJECT \
      --format='table(name,connectionPreference,reconcileConnections)'
  ```

- An empty list unpublishes. The attachments are deleted, and every
  endpoint that was connected to them is closed for good.

**What follows from the design**

- *The servers see the NAT subnet, not the client.* Connections through an
  attachment arrive from an address of its NAT subnet: one address for each
  endpoint, whatever the number of clients behind it. The servers do not
  read the PROXY protocol, which could carry the client's address, and the
  attachments leave it off.
- *The limit on failed logins* (`auth.failedLoginLimit`) counts by that
  address, so for all clients of one endpoint together. After 20 failed
  logins from them within a minute, a server pod answers every request
  that carries credentials from that endpoint with 429 until the minute
  that began with the first failure is over, requests with valid tokens
  included. Clients inside the deployment's network are still counted one
  by one, and each pod counts for itself. `auth.failedLoginLimit: 0` turns
  the limit off for every client, published or not; there is no setting in
  between.

  One client can therefore shut out everyone behind its endpoint. Thirty
  requests with a wrong token, sent in five seconds, had the valid tokens
  of two clients refused for the 55 s that were left of the minute; a
  third client, inside the deployment's network, noticed nothing. A
  client that tried a wrong token every two seconds had a quarter of the
  others' requests refused for as long as it went on. `git` (2.56) waits
  for the time the refusal names and then carries on; `sl` gives up
  after 15 s with the server's message. A token made as in
  [Add a user](#add-a-user) cannot be guessed at any rate of trying, so
  unless you count on the limit for something else, turn it off for
  published servers.
- *`loadBalancerSourceRanges` and the network policy* admit each server's
  NAT subnet as a whole, beside the ranges they admitted before. A range no
  longer tells one consumer's clients from another's: which project may
  connect is the attachment's list. A consumer's own address ranges never
  appear, and may overlap the deployment's: a client whose address lay in
  the deployment's node range was served like any other.
- *Request logs* record the endpoint's NAT address as the client. Which
  endpoint and project an address belongs to:

  ```sh
  gcloud compute service-attachments describe NAME --region=REGION --show-nat-ips
  ```

  No log tells one client of an endpoint from another by address; the
  identity a token logs in as does.
- *The connection limit is per project and per server*, and counts
  endpoints, not clients or their connections. An endpoint beyond it waits
  and carries nothing. Requests are not limited there.
- *Room in a NAT subnet.* Each accepted endpoint takes one address of its
  server's subnet: 252 with the default range. Terraform refuses limits
  that add up to more. A consumer that propagates its connections to
  further networks takes an address for each of those as well, up to 250
  per project unless the attachment says otherwise, which the chart's kind
  cannot.
- *Idle connections.* The NAT drops a TCP connection that carries nothing
  for 20 minutes. Whether a long push or clone ever has such a pause has
  not been tried.
- *While published, a Service's address and port stay as they are.* The
  cluster would have to re-create the forwarding rule, which the
  attachment holds. Unpublish first.
- *Deleting an attachment is final for its consumers.* `helm uninstall`, a
  rebuilt cluster and an empty consumer list all delete attachments. The
  endpoints that were connected stay closed, and a new attachment has a
  new URI: each consumer deletes its endpoints and creates them again.
  During an uninstall the Services report that their forwarding rule is
  in use until the attachments are gone; the source read here removes
  deleted attachments every two minutes.
- *Unpublish in the cluster first, then in Terraform.* A NAT subnet cannot
  be deleted while an attachment uses it.

### Test from outside the network

`kubectl port-forward` carries a connection through the Kubernetes API to
one pod. With the three names on three loopback addresses, clients on a
machine outside the network use the URLs and the certificate that clients
inside it do (Linux; the first two commands need root, once):

```sh
sudo sysctl -w net.ipv4.ip_unprivileged_port_start=443
printf '%s\n' "127.0.0.2 sl.$domain" "127.0.0.3 git.$domain" "127.0.0.4 lfs.$domain" \
    | sudo tee -a /etc/hosts

kubectl -n mononoke port-forward --address 127.0.0.2 svc/mononoke-mononoke 443:443 &
kubectl -n mononoke port-forward --address 127.0.0.3 svc/mononoke-git-server 443:443 &
kubectl -n mononoke port-forward --address 127.0.0.4 svc/mononoke-lfs-server 443:443 &

curl --cacert ca.crt https://git.$domain/health_check       # I_AM_ALIVE
git ls-remote https://git.$domain/repos/git/ro/REPO.git
sl clone --configfile saplingrc mononoke://sl.$domain/REPO
```

Port 443 matters for LFS: the LFS server hands out links to
`https://lfs.DOMAIN/`. Without root, forward to high ports and tell each
command where the name is (`curl --resolve git.$domain:8444:127.0.0.1`,
`git -c http.curloptResolve=git.$domain:8444:127.0.0.1` with git 2.37 or
later): enough for a first `git clone` and `git push`, not for LFS or `sl`.

A forward is for a first look, not for a test run:

- It is bound to the pod it found when it started. Once that pod is gone,
  after a rollout for one, every connection through it fails, and it
  exits at the next one. Start it again.
- It ends, and every connection in flight with it, when one connection
  ends badly on the pod's side. A server that answers before the client
  has finished sending does that: a refused push is enough.
- The connection arrives inside the pod, past the load balancer and the
  network policy, and all clients have the pod's own loopback address.

`local/kube-tunnel.py` instead carries each connection through a `kubectl
exec` of its own to a pod of the cluster, which connects to the servers by
name, as any client inside the network does. The pod needs python3 (the
tools image has it) and a namespace the network policy admits
(`values/gke-private.yaml` shows how):

```sh
kubectl create namespace clients
kubectl -n clients run tunnel --image=$REPO@$(cat full.digest) --command -- sleep infinity
# with the sysctl and the hosts entries above:
local/kube-tunnel.py listen -n clients --pod tunnel \
    127.0.0.2:443=sl.$domain:443 127.0.0.3:443=git.$domain:443 127.0.0.4:443=lfs.$domain:443 &
```

Without root, give the names and port 443 to a container's network
instead, and run the clients in it (podman 5 with `pasta`):

```sh
local/kube-tunnel.py listen -n clients --pod tunnel \
    8443=sl.$domain:443 8444=git.$domain:443 8445=lfs.$domain:443 &
podman run -d --name gateway --user 0 --network pasta:-T,8443-8445 --dns 127.0.0.1 \
    --add-host sl.$domain:127.0.0.2 --add-host git.$domain:127.0.0.3 --add-host lfs.$domain:127.0.0.4 \
    -v $PWD/local/kube-tunnel.py:/kube-tunnel.py:ro $REPO@$(cat full.digest) \
    python3 /kube-tunnel.py relay \
    127.0.0.2:443=127.0.0.1:8443 127.0.0.3:443=127.0.0.1:8444 127.0.0.4:443=127.0.0.1:8445
podman run --rm --network container:gateway -v $PWD/ca.crt:/ca.crt:ro IMAGE \
    git -c http.sslCAInfo=/ca.crt ls-remote https://git.$domain/repos/git/ro/REPO.git
```

`-T` lets the container reach those ports of the machine's loopback
interface. Nothing answers at `--dns 127.0.0.1`, so a lookup of any other
name fails at once; with the machine's resolvers, which the container may
not reach, each such lookup waits for seconds.

The conformance harness (`eden/mononoke/tests/conformance`) runs its
clients in containers: on the host's network by default, which sees the
hosts entries, or with `--network container:gateway`. Start from
`targets/mononoke-token.example.toml`: the URLs are the deployment's own,
`ca_file` under `[tls]` is `ca.crt`, the repositories are created
beforehand and listed under `[repos]`, and `[hooks]` is left out. One of
its scenarios, `resilience.push.connection-lost`, puts a proxy of the
harness's own between a client and the servers. That proxy runs on the
host: it needs the names and port 443 there.

The tunnel is for a handful of clients. Every exec, log stream and
port-forward for a node shares the control plane's one tunnel to that
node:

- Of a dozen connections opened at the same moment, some are not
  connected within a minute. The harness's scenarios with many clients at
  once (`resilience.concurrent-push`, `resilience.clone-during-rolling-restart`)
  fail for that reason alone.
- A stream whose far end stops taking data holds up all the others to
  that node. A server pod killed in the middle of an upload is such a far
  end: `kube-tunnel.py` gives up on it after 20 seconds, and until then
  other connections through the tunnel, and other `kubectl exec` and
  `kubectl logs` calls, can time out. Before it gave up, they went on
  timing out until the `konnectivity-agent` pod of the node was deleted
  and replaced.

Tests that kill servers, restart them or run many clients belong in a pod
of the cluster.

What the tunnel does not exercise:

- the load balancers: their forwarding rules and health checks, and the
  firewall rules the cluster makes for them. A pod of the cluster that
  connects to a load balancer's address is handed to the servers' pods
  directly; only a client on a virtual machine of the network, outside
  the cluster, goes through a load balancer;
- the servers' limit on failed logins by client address: every tunnelled
  client has the tunnel pod's address. A test that logs in wrongly on
  purpose reaches the limit for all of them: set `auth.failedLoginLimit`
  to 0 while it runs;
- speed: everything crosses the Kubernetes API, at 1 MB a second or less.

## Add a repo

A repo keeps either Git or Sapling commit identities, for good:

- `"scheme": "git"`: served to `git` clients. `sl` cannot use it, except
  as a Git remote with `sl clone --git`.
- `"scheme": "sapling"`: served to `sl` clients, and to `git` clients as
  well if it derives Git data and keeps its branches under `heads/`.

`eden/mononoke/docs/6.7-repository-lifecycle.md` is the runbook for
creating, importing, verifying, renaming and retiring repos; this is how
its commands are run here.

1. Add `{"name": ..., "id": ..., "scheme": ...}` to `repos` in the input. A
   Git repo may name its `default_branch` (`main` if it does not). Ids are
   permanent: a new repo must never be given an id that another repo had,
   even one long removed, because rows and blobs are stored by id.
2. Render, validate, and `helm upgrade` as above. The upgrade replaces the
   pods of all three servers, as the bundle changed: `lfs_server` reads
   the repos of its config once, when it starts, and serves a new repo
   only after that restart. The bootstrap hook then prepares a new Git
   repo for its first push.
3. Fill it. A Git repo takes a `git push` of the default branch. A Sapling
   repo takes `sl push --to main --create` from a clone of the empty repo.
   To import an existing Git repository, with its verification, run the
   runbook's `mononoke_repo.py import-git` as a Job. The chart puts the
   config flags first:

   ```sh
   helm template mononoke chart/mononoke -n mononoke -f ... \
       --show-only templates/admin-job.yaml --set adminJob.enabled=true \
       --set adminJob.command=mononoke_repo.py \
       --set-json 'adminJob.args=["import-git", "--repo", "NAME", "--source", "https://..."]' \
     | kubectl create -f -
   ```

   Plan for it. Imports of real repositories, without a cache, took 75
   minutes for 40,000 commits and peaked at 3.2 GiB of memory, and stored
   11 GiB of blobs for a 140 MB repository and 25 GiB for a 314 MB one.
   With latency added to the storage ([Sizing](#sizing)), 10,000 commits
   took 8.6 minutes with the Job's cache and 78 without, and 50,000
   commits with 100,000 files took 114 minutes and 6.4 GB with a cache of
   2 GiB (the Job's limit is 8 GiB, its cache 1 GiB). The Job
   keeps a copy of the source in its scratch volume
   (`adminJob.scratch`). Git repos accept paths that differ only by case, as
   Git servers do (`pushrebase.casefolding_check` is off in their preset; a
   repo's `config` in the input can turn it back on); Sapling repos refuse
   them.
4. Check it: the same Job with `["verify", "--repo", "NAME"]` must end with
   `PASSED verify`.

Removing a repo from the input stops serving it and deletes nothing: its
rows and blobs stay. The runbook has what retiring one takes.

## Add a user

A user is a token and a place in the ACL.

1. Make a token. Any long random string is one; the token file holds its
   SHA-256, never the token:

   ```sh
   token="mnk_$(openssl rand -base64 32 | tr '+/' '-_' | tr -d '=')"
   printf %s "$token" | sha256sum
   ```

   Add an entry to `tokens` in the `mononoke-auth` Secret's `tokens.json`
   and apply the Secret:

   ```json
   {"sha256": "...", "identities": ["USER:alice", "GROUP:eng"],
    "expires": "2027-06-30T00:00:00Z", "description": "alice's laptop"}
   ```

   The servers pick the change up within a minute or two, without a
   restart: the kubelet first has to bring the Secret's new content to
   each pod. A token tried before then counts as a failed login, so do not
   poll with it in a loop: after twenty failures in a minute a server turns
   the address away with 429, valid tokens included. Where an `admin` binary and the config are at hand,
   `admin token mint --user alice --group eng --expires-in-days 90` prints
   both the token and the entry.
2. Grant access. Under `acls.repos.NAME.actions` in the config input, `read`
   and `write` list identities such as `USER:alice` or `GROUP:eng`; a repo
   names its ACL with `acl` (default `default`). `write` is what pushing
   takes, to Git and to Sapling, and uploading LFS objects. The narrower
   `draft` action is covered by `write`; the tool refuses an ACL that grants
   it to anyone else, and one that names an action the servers do not
   check. Render and `helm upgrade`.
3. Send the user the token and `clients/README.md`.

To accept ID tokens from an identity provider instead of minting tokens,
describe its issuers under `auth.oidc` in the values.

## Rotate a secret

- A user's token: add the new entry to the token file, hand out the new
  token, then delete the old entry. Deleting an entry revokes its token.
- The servers' database password: raise `database_password_version` in
  Terraform and apply, which puts a new password in the secret store;
  re-create the `mononoke-database` Secret from it as above
  (`kubectl create ... --dry-run=client -o yaml | kubectl apply -f -`);
  then `helm upgrade` once with `--set migrations.rotateServerPassword=retain`,
  which gives the user the new password while the old one stays valid, and
  restart the servers
  (`kubectl -n mononoke rollout restart deployment -l app.kubernetes.io/instance=mononoke`):
  a server reads the credentials when it opens a database, and pooled
  connections keep the ones they have. The old password ends at the next
  rotation; `replace` instead of `retain` ends it at once, and with it
  every server that has not restarted yet.
- The schema owner's password: raise `database_admin_password_version` and
  apply, which sets it on the user and in the secret store; re-create the
  `mononoke-database-admin` Secret. Only the migration uses it.
- The servers' certificate in a Secret: replace the Secret, then the same
  restart. The servers load the certificate when they start.
- Certificates managed by the cloud (Google-managed, ACM) renew themselves.
- The pods' cloud identity has no long-lived key to rotate.

## Upgrade

1. Build and push the images for the new revision. The build fails if that
   revision reads a knob the knob file lacks: add it, with a reason in
   `knobs/KNOBS.md`.
2. Render the bundle again with the new revision's `render_config.py`, and
   validate it with the new `admin`.
3. `helm upgrade ... --set image.digest=NEW ... --atomic`. The hook
   migrates the schema, then each Deployment replaces its pods one at a
   time. A pod leaving service gets time to drain: 20 s for `mononoke` and
   `lfs_server`, up to 5 min of requests in flight for `git_server`. Done
   once on a cluster, with six clients pushing throughout: a minute and a
   half, no push failed, and none took more than 3 s.
4. `helm rollback` returns to the previous images and config, whose
   ConfigMap is still there. It does not undo schema changes, so a
   migration must leave the previous revision working.

## Sizing

The defaults are sized for tens of users and repositories of up to a few
GB. Most figures below come from the tree's benchmark
(`eden/mononoke/benchmarks/client_ops`), run on one machine: servers held
to 4 CPUs, MySQL with 1 ms and an S3-compatible store with 20 to 50 ms of
latency added to every round trip, one run per configuration, and the
servers with their own copy of the refs (`common.bookmarkCacheWarming`),
which the chart leaves off. Those marked *on Cloud Storage* were measured
on a deployment of this chart: the small profile, one pod of each server
on nodes of 2 vCPUs, the bucket in the cluster's region. Two pods of each
were run there to see what a pod or a node lost costs, not for load.
Nothing was measured for LFS or on S3. Estimates are marked.

**Server pods**

- *Cache* (`cacheSizeGb`). Without one every read is a round trip to the
  database or the object store: a push of 100 commits took 10.9 s without
  a cache and 3.5 s with 1 GiB, a clone of a 10,000-commit repository 33 s
  and 3.5 s. 1 GiB held the working set of every small scenario; a
  repository of 50,000 commits and 100,000 files filled 2 GiB. Estimate:
  the pack size of the repositories in daily use, plus a fifth. Each pod
  has its own cache and starts with it empty.
- *Memory.* 90 to 170 MB at rest, plus the cache, plus work in progress.
  `mononoke`: the cache and 0.5 GiB. `git_server`: the cache, 0.5 GiB, and
  what pushes in progress hold. A pushed pack is held in memory, and
  receiving one 100 MiB file peaked at 850 MB. Estimate, from that single
  measurement: seven times the largest file for each concurrent push of
  one. The chart's requests and limits are those sums with room: 3 and
  5 GiB for `mononoke`; 5 and 9 GiB for `git_server`, which holds the cache
  and about 1 GiB of large files in flight. The chart refuses a cache that
  does not fit under its memory limit.
- *CPU.* A push or a clone costs 0.1 to 1 CPU-second per 100 commits or
  1,000 files: tens of users do not fill one core. The chart requests 1
  CPU per pod and sets no limit. `runtimeThreads` bounds the worker
  threads (8: twice the CPUs a pod should use, and at least 4). Left to
  itself a server starts one for every CPU of the node, which on a large
  node doubled the CPU time and more than doubled the memory of the same
  pushes.
- *Replicas.* Two of each, for availability, not for load: six clients
  pushed no faster through two `git_server` pods than through one. The
  chart keeps the two pods of a server on different nodes
  (`common.topologySpread`) and gives each server a disruption budget of
  one pod (`podDisruptionBudget`), so a node drain, and a cluster
  autoscaler that removes a node, take one pod of a server at a time. On a
  cluster, with six clients pushing: a node drain, a rolling restart and
  the kill of each `git_server` pod in turn failed no push, and the other
  pod served while a replacement started (6 s after a kill, a minute and a
  half after the drain, which had to wait for a new node). With one
  replica the same kill failed the pushes of 5 s. A ref changed through
  one pod was read through the other at once: no stale read in 576 by
  `git` and `sl`.
- *Nodes for two replicas.* The pods of one rollout must sit on different
  nodes, and a rollout adds its new pods before it removes the old. With
  the sizes of `values/small.yaml`, two replicas of each fit two nodes of
  2 vCPU and 8 GB at rest and not during a rollout: the new pods waited
  for a third node, the rollout took four minutes where one replica takes
  one, and the autoscaler removed a node again a quarter of an hour later,
  moving a pod of two servers as it did. Give the node pool that room, or
  expect a rollout to take as long as a node takes to arrive.

**Database**

- Size: about 3 KB per commit (53 MB for two repositories of 10,000
  commits). Estimate: under 1 GB for the first years of such a team. An
  instance of 2 vCPU and 4 to 8 GB is ample at this scale: statements took
  0.07 to 0.7 ms.
- Connections: a pod opens at most four times `database.poolMax`, two
  pools for each of the two databases. That is 80 by default and 480 for
  the chart's six pods, 120 with `values/small.yaml`; a Job adds its own
  while it runs. The database must allow more (`database_max_connections`
  in Terraform: 2000 by default, 400 in the small profile). In use it was
  far less: at most 49 from two servers under 16 clients, and 66 during an
  `sl push` of 100 commits.
- Queries: with the cache, a `git push` of 100 commits is 317 round trips
  and an `sl push` of one commit 135; without it, 3 to 16 times as many.

**Object store**

- Requests: about 37 writes for each pushed commit of three files, and 7
  for each new file; none for reads of what the cache holds; about 3 reads
  per commit for a cold full clone and 1.1 per file for a cold shallow
  one; 135 per commit for an import, or 1.35 million for 10,000 commits.
- Estimate for 50 users, each with 20 pushes of 5 commits a day, and a few
  cold clones: 200,000 writes and well under a million reads a day. That
  is a few requests a second on average, with bursts of what one pod
  issues during a large push: 1,000 to 1,400 a second on Cloud Storage,
  2,000 for seconds at a time.
- On Cloud Storage, from a server in the bucket's region, a write took
  55 ms and a read 20 ms when few ran at once.
- Stored bytes are tens of times the size of the Git pack, in many small
  objects: 6.56 GB in 6.1 million objects for a pack of 179 MiB. Use the
  standard storage class: colder ones bill a minimum size and a fee for
  each object.

**What gives first as load grows**

1. *The object store's limit on requests in flight*: 100 per blobstore
   and process, or `num_concurrent_operations` under
   `storage.object_store` in the config input. A pushed commit makes about
   36 writes, and a large push queues them behind the limit; other
   requests to that pod queue behind the push. On Cloud Storage, with the
   `git_server` pod on a node of 2 vCPUs:

   | Requests in flight | 100 | 200 | 400 |
   |---|---|---|---|
   | Push of 1,000 commits | 30 to 33 s | 25 to 26 s | 24 s |
   | Push of 3,000 commits | 86 to 97 s | 77 to 83 s | 70 s |
   | First push of 1,000 files | 5.9 to 6.9 s | 3.5 to 5.0 s | 3.4 s |
   | Writes a second in the large pushes | 1,050 to 1,180 | 1,220 to 1,300 | 1,420 |
   | One write | 65 to 75 ms | 94 to 113 ms | 152 ms |
   | A request's wait for a slot | 630 to 770 ms | 360 to 460 ms | 210 ms |
   | CPUs the server used | 1.0 | 1.1, at times 1.7 | 1.2, at times 1.7 |

   At 100 the limit is what holds a large push back. Above it the gain
   shrinks: a write takes longer the more run at once, and the server
   needs a CPU for every 1,100 writes a second. The store refused a few
   writes at every setting, one in 3,500 to one in 18,000, with 429 and
   rarely 503, during large pushes and hardly ever in a stream of small
   ones; the servers send those again and no push failed. Five minutes of
   large pushes on end made the refusals neither rarer nor more frequent.
   The server's memory did not follow the limit: 310 to 325 MB after the
   three pushes at each.

   200 is a good value where pushes of thousands of commits matter. Above
   it, give the server more CPUs, or add pods, each with an empty cache.
   A small push gains nothing: its writes come one after the other, and
   the median push of one commit took 0.82 to 0.86 s at 100 and at 200.
   Watch `mononoke_objectstore_slot_wait_ms` (the queue),
   `mononoke_objectstore_put_ms` (the store) and
   `mononoke_objectstore_retries_total` (its refusals).
2. *Memory of `git_server` under concurrent large pushes.* A few people
   pushing large binaries at once reach the limit before anything else is
   busy. The pod is killed, and every push in flight on it fails.
3. *Empty caches.* After every pod start, rollout or scale-out, and for
   every repository that falls out of the cache, the first requests run at
   the speed of no cache: 11 to 46 s for the 10,000-commit repository, and
   minutes at 100,000 files (a cold `sl clone` reads 444 files a second).
   With two replicas a client meets it twice. On Cloud Storage, a full
   clone of a repository of 1,000 commits took 4.1 s from a pod started
   minutes before and 0.7 s from the pod that had taken the push (2,000
   object reads and 260 queries, against no read and 7 queries); the
   commits and trees of one of 3,000 commits took 13.6 s against 0.4 s
   (6,000 reads, 750 queries). Every new pod starts so: after a rollout,
   a drained node, or a node that the autoscaler removed.

After those: the database's connection limit, if pods are added without
lowering `poolMax`; and, with `common.bookmarkCacheWarming`, the polling of
every repo by every pod (estimate: 1,500 queries a second for 1,000
repositories on six pods).

## Observability

- Logs: the process log goes to stderr as JSON lines, and one sample per
  request to stdout, also as JSON lines. Not every line is JSON: panics are
  plain text, and `git_server` prints some request errors to stdout as plain
  text. The cluster's log agent collects both streams: Cloud Logging on GKE
  as created by `terraform/gcp`; on EKS, install a collector such as Fluent
  Bit.
- Metrics: each server serves Prometheus metrics at `/metrics` on port 9090
  of its pod. To scrape them: `metrics.podMonitor.enabled` for the
  Prometheus operator; the `prometheus.io/*` pod annotations for
  annotation-based discovery; on GKE, `values/gke.yaml` already has a
  `PodMonitoring` for Google's managed Prometheus. The tree has alert rules
  and a Grafana dashboard, which the chart installs when given them:

  ```sh
  helm upgrade ... \
      --set-file metrics.rules.content=eden/mononoke/observability/prometheus/alerts.yml \
      --set-file metrics.dashboard.content=eden/mononoke/observability/grafana/mononoke-overview.json
  ```

  The alert rules select scrape jobs named `mononoke...`, which is what the
  PodMonitor and the `PodMonitoring` produce. The rules become a
  `PrometheusRule` of the Prometheus operator, or, with `values/gke.yaml`,
  a `Rules` object that Google's managed Prometheus evaluates. Where the
  alerts go is yours to configure (on GKE, the `OperatorConfig` in
  `gmp-public`). The dashboard is a ConfigMap for a Grafana sidecar, which
  a GKE cluster does not have: import the file into your Grafana instead.
- Health: liveness is `GET /healthz` and readiness `GET /readyz` on the same
  port. `/readyz` turns 503 the moment a server is told to stop, while it
  still serves for its grace period. A server that cannot check tokens any
  more, because its token or ACL file no longer loads, answers 503 on
  `/health_check` of its serving port, which is what the cloud load
  balancers ask; `common.probes.readinessEndpoint: service` makes the
  kubelet ask the same.
- A server listens only once its repos are open: within 6 seconds in the
  measurements of [Sizing](#sizing). The startup probe allows
  10 minutes (`common.probes.startup`); raise it if yours take longer, or
  the pod restarts in a loop.
- The metrics port is open to the namespaces named in
  `networkPolicy.metricsFrom` only (`monitoring`; Google's on GKE), and to
  nobody when that is empty. The clusters from `terraform/` enforce
  NetworkPolicy; on one that does not, the policies do nothing.
