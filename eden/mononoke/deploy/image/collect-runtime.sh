#!/bin/sh
# Assemble what the images copy from a getdeps `fixup-dyn-deps` output
# directory:
#
#   ROOTFS/server/usr/local   the three servers and the libraries they load
#   ROOTFS/full/usr/local     the tools: admin, gitimport, walker, the config
#                             and migration tools, the repo lifecycle tool
#   ROOTFS/runtime-packages.txt   distribution packages the binaries need
#   ROOTFS/ca-certificates.crt    the builder's CA certificates
#
#   collect-runtime.sh FIXUP_DIR ROOTFS
#
# Run from the repository root, inside the builder image.
set -eu

fixup=$1
rootfs=$2
here=$(dirname "$0")
deploy=$(dirname "$here")

servers="mononoke git_server lfs_server"
tools="admin gitimport walker"
server=$rootfs/server/usr/local
full=$rootfs/full/usr/local

mkdir -p "$server/bin" "$server/lib" "$server/share/mononoke" "$full/bin" "$full/share/mononoke"

for name in $servers $tools; do
    if [ ! -x "$fixup/bin/$name" ]; then
        echo "collect-runtime: the build did not produce $name" >&2
        exit 1
    fi
done
for name in $servers; do cp "$fixup/bin/$name" "$server/bin/$name"; done
for name in $tools; do cp "$fixup/bin/$name" "$full/bin/$name"; done
if [ -d "$fixup/lib" ]; then
    cp -a "$fixup/lib/." "$server/lib/"
fi

# Every shared library the binaries load must come from the copied directory
# or from a distribution package, which the server stage then installs.
: > "$rootfs/runtime-packages.unsorted"
for binary in "$server"/bin/* "$full"/bin/*; do
    name=$(basename "$binary")
    LD_LIBRARY_PATH="$server/lib" ldd "$binary" |
        while read -r lib _ path _; do
            case "$lib" in linux-vdso*) continue ;; esac
            # The dynamic loader's own line has no "=>".
            case "$path" in /*) ;; *) path=$lib ;; esac
            case "$path" in
                "$rootfs"/*) continue ;;
                /*) ;;
                *)
                    echo "collect-runtime: $name needs $lib, which was not found" >&2
                    exit 1
                    ;;
            esac
            package=$(dpkg -S "$(readlink -f "$path")" 2>/dev/null | head -n 1 | cut -d: -f1) || true
            if [ -z "$package" ]; then
                echo "collect-runtime: $name loads $path, which no package owns" >&2
                exit 1
            fi
            echo "$package" >> "$rootfs/runtime-packages.unsorted"
        done
done
sort -u "$rootfs/runtime-packages.unsorted" > "$rootfs/runtime-packages.txt"
rm "$rootfs/runtime-packages.unsorted"
cp /etc/ssl/certs/ca-certificates.crt "$rootfs/ca-certificates.crt"

# The config tool, with the schema and knob file it reads, laid out as in
# the source tree so the scripts find them.
src="$full/share/mononoke/src"
mkdir -p "$src/eden/mononoke/deploy"
cp -r "$deploy/config" "$deploy/knobs" "$src/eden/mononoke/deploy/"
for schema in repos/repos.thrift observability/observability_config.thrift \
    lfs_server/lfs_server.thrift; do
    mkdir -p "$src/configerator/structs/scm/mononoke/$(dirname "$schema")"
    cp "configerator/structs/scm/mononoke/$schema" "$src/configerator/structs/scm/mononoke/$schema"
done
find "$src" -name __pycache__ -prune -exec rm -rf {} +

# The tree's MySQL migrations and the tool that applies them, which
# mononoke-migrate runs.
if [ -d eden/mononoke/tools/mysql_schema ]; then
    cp -r eden/mononoke/tools/mysql_schema "$full/share/mononoke/mysql_schema"
    find "$full/share/mononoke/mysql_schema" -name __pycache__ -prune -exec rm -rf {} +
elif [ -n "${ALLOW_NO_SCHEMA:-}" ]; then
    echo "collect-runtime: no eden/mononoke/tools/mysql_schema: the image cannot create its MySQL schema" >&2
else
    echo "collect-runtime: this tree has no eden/mononoke/tools/mysql_schema, so the image" >&2
    echo "could not create its MySQL schema. Build from a tree that has it, or pass" >&2
    echo "--build-arg ALLOW_NO_SCHEMA=1 to build such an image on purpose." >&2
    exit 1
fi

# Imports and verifies repos; from a tree that has it.
if [ -f eden/mononoke/tools/repo_lifecycle/mononoke_repo.py ]; then
    install -m 0755 eden/mononoke/tools/repo_lifecycle/mononoke_repo.py "$full/bin/mononoke_repo.py"
else
    echo "collect-runtime: no eden/mononoke/tools/repo_lifecycle: the image has no mononoke_repo.py" >&2
fi

install -m 0755 "$here/mononoke-migrate" "$here/mononoke-config" "$full/bin/"
install -m 0755 "$here/mononoke-image-info" "$server/bin/"
echo "${SOURCE_REVISION:-unknown}" > "$server/share/mononoke/revision"
