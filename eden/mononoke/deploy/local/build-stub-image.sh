#!/bin/sh
# Build the full image (servers and tools) with the stand-in programs of
# local/stub in place of the real binaries, through the same Containerfile
# stages a real build uses for packaging.
#
#   build-stub-image.sh [IMAGE]      (run from the repository root)
#
# Extra arguments for the build tool go in BUILD_ARGS.
set -eu

image=${1:-localhost/mononoke:dev}
deploy=eden/mononoke/deploy
context_dir=$deploy/local/.stub-bin
trap 'rm -rf "$context_dir"' EXIT

mkdir -p "$context_dir"
for name in mononoke git_server lfs_server admin gitimport walker; do
    install -m 0755 "$deploy/local/stub/server.py" "$context_dir/$name"
done
# shellcheck disable=SC2086
${CONTAINER_TOOL:-podman} build ${BUILD_ARGS:-} \
    -f "$deploy/image/Containerfile" --ignorefile "$deploy/image/containerignore" \
    --build-arg ARTIFACTS=prebuilt --build-arg "PREBUILT_DIR=$context_dir" \
    --build-arg SOURCE_REVISION=stub --build-arg ALLOW_NO_SCHEMA=1 -t "$image" .
