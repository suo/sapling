# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

  $ . "${TEST_FIXTURES}/library.sh"

An object store cannot expire blobs. With blob TTLs switched on, an ephemeral
store on it refuses a snapshot instead of accepting an expiry it would ignore:

  $ merge_just_knobs <<EOF
  > {"bools": {"scm/mononoke:ephemeral_store_blob_ttl_rollout": true}}
  > EOF
  $ INFINITEPUSH_ALLOW_WRITES=true setup_common_config blob_files
  $ sed -i 's|blob_files = { path = "\([^"]*\)" }|object_store = { url = "file://\1" }|' "$TESTTMP/mononoke-config/common/storage.toml"
  $ cd "$TESTTMP"
  $ cat >> "$HGRCPATH" <<EOF
  > [extensions]
  > snapshot =
  > commitcloud =
  > amend =
  > EOF
  $ testtool_drawdag -R repo --print-hg-hashes << EOF
  > A
  > EOF
  A=20ca2a4749a439b459125ef0f6a4f26e88ee7538
  $ mononoke
  $ wait_for_mononoke
  $ hg clone -q mono:repo client1
  $ cd client1
  $ hg checkout -q "$A"
  $ echo content > file
  $ hg add file
  $ hg snapshot create 2>&1 | grep -o 'ObjectStoreBlob>> does not support blob expiry' | sort -u
  ObjectStoreBlob>> does not support blob expiry
  $ ls "$TESTTMP/blobstore/objects" | grep -c '^eph'
  0
  [1]
