# Running the deployment on one machine

## The real servers, without containers

`smoke.sh BIN_DIR` renders the standalone example (file blobstore, SQLite),
starts `mononoke`, `git_server` and `lfs_server` from `BIN_DIR` on loopback
with the production knob file, and drives them with `git`, `sl` and `curl`:
pushes and clones of a Git and a Sapling repo, an LFS upload and download, a
refusal of a caller outside the ACL, and a graceful stop. Callers log in
with tokens if the servers have token login, with client certificates if
not. It is the quickest proof that a rendered bundle and a set of binaries
fit together. Give it a work directory outside any repository.

The servers get the flags the chart gives them: no copy of the refs of
their own, a bounded number of worker threads, no limit on failed logins
(as `values/local.yaml`). `BEHIND_PROXY=1` starts them as the chart does
behind a load balancer that ends the clients' TLS; `CACHE_GB=1` gives them
an in-process cache, for servers built with one; `BOOKMARK_WARMING=1`
turns their own copy of the refs on, and the script then waits for pushes
to be listed and tries the request headers of `clients/README.md`.

With servers that have them, the same script checks MySQL and an object
store: `STORAGE` names a file with the `storage` section of the config
input, and `PREPARE` a command that is run with the bundle's directory
before the servers start. For MySQL, that command applies the schema with
the tools image's `mononoke-migrate`:

```sh
cat > storage.json << 'JSON'
{"blobstore": {"blob_files": {"path": "/tmp/smoke-blobs"}},
 "mutable_blobstore": {"blob_files": {"path": "/tmp/smoke-mutable"}},
 "metadata": {"mysql": {"host": "127.0.0.1", "port": 3306, "database": "mononoke",
                        "user_file": "/path/to/user", "password_file": "/path/to/password"}}}
JSON
cat > prepare.sh << 'SH'
#!/bin/sh
exec podman run --rm --network host -v /path/to:/creds:ro \
    -e MYSQL_HOST=127.0.0.1 -e MYSQL_USER_FILE=/creds/admin-user -e MYSQL_PASSWORD_FILE=/creds/admin-password \
    localhost/mononoke:dev mononoke-migrate --create-databases \
    --server-user-file /creds/user --server-password-file /creds/password \
    production=mononoke commit_graph=mononoke bonsai_hg_mapping=mononoke \
    commit_derived_data_mapping=mononoke bookmarks=mononoke_bookmarks
SH
chmod +x prepare.sh
STORAGE=storage.json PREPARE=./prepare.sh local/smoke.sh BIN_DIR /tmp/smoke
```

## The chart's manifests

For checking the chart: the three servers, a MySQL container and an object
store emulator, from `values/local.yaml`. Log in with the token
`development.token.value` of `values.yaml`.

### The image

Build the real image from `image/Containerfile` (the full one, with the
tools) and tag it `localhost/mononoke:dev`. To check the chart without that build, or without
servers that have everything the local config asks for,
`build-stub-image.sh` builds the same image with stand-ins from
`stub/server.py` in place of the binaries: they accept the flags the chart
passes and refuse others, load everything those flags name, and answer
`/health_check`. They show that the image, the chart, the mounts, the
migration and the shutdown settings fit together. They are not a source
control server.

```sh
# from the repository root
eden/mononoke/deploy/local/build-stub-image.sh
```

### On kind

```sh
cd eden/mononoke/deploy
kind create cluster --name mononoke
kind load docker-image localhost/mononoke:dev --name mononoke
local/make-cert.sh mononoke-tls default | kubectl apply -f -
python3 config/render_config.py render config/examples/local.json \
    --out /tmp/bundle --helm-values /tmp/bundle.values.json
helm upgrade --install mononoke chart/mononoke -f chart/mononoke/values/local.yaml \
    -f /tmp/bundle.values.json --wait
helm test mononoke
kubectl port-forward svc/mononoke-mononoke 8443:443
```

An image built from a tree without the MySQL migrations (`tools/mysql_schema`)
cannot create its schema. For such an image, and only to see the pieces fit,
`dev-schema/` has two stand-in tables for the migration to apply:

```sh
kubectl create configmap mononoke-dev-schema --from-file=local/dev-schema/
helm upgrade ... --set migrations.schemaConfigMap=mononoke-dev-schema
```

With the podman provider (`KIND_EXPERIMENTAL_PROVIDER=podman`), rootless kind
needs cgroup delegation and a kernel that lets podman set up a bridge
network; see the kind documentation on rootless use.

### With podman alone

Where no cluster can run, `podman-play.sh` runs the same rendered manifests
with `podman kube play`, one pod per Deployment, and makes the checks the
chart's readiness probes would make. The header of the script lists what
differs from a cluster.

```sh
local/podman-play.sh up
local/podman-play.sh down
```

## Reaching a private deployment

`kube-tunnel.py` is not for this machine's servers: it carries connections
from a machine outside a private deployment's network to its servers,
through the Kubernetes API. The operator README has its use, under "Test
from outside the network".
